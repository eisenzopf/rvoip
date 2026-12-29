//! Integration tests for `Orchestrator::bridge_connections` /
//! `unbridge_connections` (the cross-transport frame-pump path).
//!
//! Uses an inline `MockAdapter` + `MockMediaStream` so the test is
//! self-contained — no SIP / QUIC / WebSocket setup needed.

use std::future::{poll_fn, Future};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::task::Poll;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use chrono::Utc;
use rvoip_core::adapter::{
    AdapterEvent, AdapterKind, ConnectionAdapter, ConnectionHandle, EndReason as AdapterEndReason,
    OriginateRequest, RejectReason, SignatureHeaders, TransferTarget,
};
use rvoip_core::capability::{CapabilityDescriptor, CodecInfo, NegotiatedCodecs};
use rvoip_core::commands::{
    AiAttachOptions, AttachmentRef, ListenerSink, ListenerTarget, RecordingTarget,
};
use rvoip_core::connection::{Connection, ConnectionState, Direction, Transport, TransportHandle};
use rvoip_core::events::Event;
use rvoip_core::identity::IdentityAssurance;
use rvoip_core::ids::{BridgeId, ConnectionId, MessageId, ParticipantId, SessionId, StreamId};
use rvoip_core::message::Message;
use rvoip_core::orchestrator::DEFAULT_BRIDGED_DATA_MESSAGE_QUEUE_CAPACITY;
#[cfg(feature = "test-hooks")]
use rvoip_core::orchestrator::{ReplacementPreparationBoundary, ReplacementPreparationTestGate};
use rvoip_core::stream::{
    BridgedDataMessageDecision, DataMessageBridgePolicy, GatedFrameAdmission, GatedFrameInput,
    KeyframeRequest, MediaFeedbackStats, MediaFrame, MediaLanePlacement, MediaReceiverReservation,
    MediaStream, QualitySnapshot, StreamKind,
};
use rvoip_core::{
    Config, DataMessage, DataReliability, DirectionalMediaBridgePlan, Orchestrator, RvoipError,
};
use rvoip_harness::{
    AsrConfig, AsrProvider, AsrResult, AsrStream, DialogAction, DialogContext, DialogProvider,
    DialogSession, InProcessAiAdapter, InProcessAiConfig, ListenOnlyDialog, NoOpTtsProvider,
    TtsAudioFormat, TtsPlayback, TtsProvider, TtsRequest, VecRecordingSink,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::{mpsc, Barrier, Notify};

// The default-feature shard intentionally has no native codec dependency.
// Keep its transport/graph behavior tests on the always-available G.711
// backend; the all-features codec gate separately exercises Opus and AMR.
const DEFAULT_TEST_CODEC: &str = "PCMU";

// =====================================================================
// MockMediaStream
// =====================================================================

struct MockMediaStream {
    id: StreamId,
    codec: CodecInfo,
    /// The "outside" hands us frames via `external_in_tx`; we deliver
    /// them through `frames_in()`.
    external_in_tx: mpsc::Sender<MediaFrame>,
    in_rx: Arc<StdMutex<Option<mpsc::Receiver<MediaFrame>>>>,
    source_acquisitions: Arc<AtomicUsize>,
    /// `frames_out()` returns clones of this sender; what the
    /// "outside" reads via `external_out_rx`.
    out_tx: mpsc::Sender<MediaFrame>,
    external_out_rx: StdMutex<Option<mpsc::Receiver<MediaFrame>>>,
    writable: AtomicBool,
    /// The media lane the stream publishes, if any.
    media_lane: StdMutex<Option<MediaLanePlacement>>,
    /// A gated input over `out_tx` that records where each frame was
    /// written from, if offered.
    landing_probe: StdMutex<Option<Arc<LandingProbe>>>,
    /// The leg's own quality reading, once "measured".
    quality: StdMutex<Option<QualitySnapshot>>,
    /// The leg's own RTCP feedback and SSRC identity, once "measured".
    feedback: StdMutex<Option<MediaFeedbackStats>>,
    /// Keyframe requests this leg's peer sends about media the leg sends.
    peer_keyframe_requests: tokio::sync::broadcast::Sender<KeyframeRequest>,
    /// Keyframe requests issued on this leg (towards its sender).
    keyframes_requested: StdMutex<Vec<KeyframeRequest>>,
    /// A generation-aware transport queue, if offered.
    peer_queue: StdMutex<Option<mpsc::Sender<rvoip_core::peer_media::PeerMediaFrame>>>,
}

impl MockMediaStream {
    fn new(codec_name: &str) -> Arc<Self> {
        Self::with_output_capacity(codec_name, 64)
    }

    fn with_output_capacity(codec_name: &str, output_capacity: usize) -> Arc<Self> {
        let clock_rate_hz = match codec_name.to_ascii_lowercase().as_str() {
            "opus" => 48_000,
            "amr-wb" => 16_000,
            _ => 8_000,
        };
        Self::with_codec(
            CodecInfo {
                name: codec_name.to_string(),
                clock_rate_hz,
                channels: 1,
                fmtp: None,
                payload_type: None,
            },
            output_capacity,
        )
    }

    /// A stream whose transport reported a complete codec identity, payload
    /// type included, the way the SIP adapter reports a negotiated answer.
    fn with_codec(codec: CodecInfo, output_capacity: usize) -> Arc<Self> {
        let (external_in_tx, in_rx) = mpsc::channel::<MediaFrame>(64);
        let (out_tx, external_out_rx) = mpsc::channel::<MediaFrame>(output_capacity);
        Arc::new(Self {
            id: StreamId::new(),
            codec,
            external_in_tx,
            in_rx: Arc::new(StdMutex::new(Some(in_rx))),
            source_acquisitions: Arc::new(AtomicUsize::new(0)),
            out_tx,
            external_out_rx: StdMutex::new(Some(external_out_rx)),
            writable: AtomicBool::new(true),
            media_lane: StdMutex::new(None),
            landing_probe: StdMutex::new(None),
            quality: StdMutex::new(None),
            feedback: StdMutex::new(None),
            peer_keyframe_requests: tokio::sync::broadcast::channel(16).0,
            keyframes_requested: StdMutex::new(Vec::new()),
            peer_queue: StdMutex::new(None),
        })
    }

    /// The leg's peer asks for a keyframe of the media this leg sends.
    fn peer_requests_keyframe(&self, request: KeyframeRequest) {
        let _ = self.peer_keyframe_requests.send(request);
    }

    fn keyframes_requested(&self) -> Vec<KeyframeRequest> {
        self.keyframes_requested.lock().unwrap().clone()
    }

    fn set_measurements(&self, quality: QualitySnapshot, feedback: MediaFeedbackStats) {
        *self.quality.lock().unwrap() = Some(quality);
        *self.feedback.lock().unwrap() = Some(feedback);
    }

    fn set_media_lane(&self, placement: Option<MediaLanePlacement>) {
        *self.media_lane.lock().unwrap() = placement;
    }

    /// Offer a gated input over the stream's outbound channel that records
    /// where each frame was written from. Frames still reach
    /// `take_external_out`.
    fn offer_landing_probe(&self) -> Arc<LandingProbe> {
        let probe = Arc::new(LandingProbe {
            channel: self.out_tx.clone(),
            landings: StdMutex::new(Vec::new()),
        });
        *self.landing_probe.lock().unwrap() = Some(Arc::clone(&probe));
        probe
    }

    /// Offer a generation-aware transport queue, so a route into this stream
    /// carries a delivery fence the test can hold open.
    fn offer_peer_queue(&self) -> mpsc::Receiver<rvoip_core::peer_media::PeerMediaFrame> {
        let (sender, receiver) = mpsc::channel(64);
        *self.peer_queue.lock().unwrap() = Some(sender);
        receiver
    }

    /// Push a frame from "outside" — the bridge sees it via `frames_in()`.
    async fn inject(&self, frame: MediaFrame) {
        let _ = self.external_in_tx.send(frame).await;
    }

    /// Take the external-side receiver for the outbound stream.
    fn take_external_out(&self) -> mpsc::Receiver<MediaFrame> {
        self.external_out_rx
            .lock()
            .unwrap()
            .take()
            .expect("first take")
    }

    fn set_writable(&self, writable: bool) {
        self.writable.store(writable, Ordering::Release);
    }

    fn source_acquisitions(&self) -> usize {
        self.source_acquisitions.load(Ordering::Acquire)
    }

    fn try_take_source(&self) -> rvoip_core::error::Result<mpsc::Receiver<MediaFrame>> {
        let receiver = self
            .in_rx
            .lock()
            .unwrap()
            .take()
            .ok_or(RvoipError::InvalidState(
                "mock media source receiver was already acquired",
            ))?;
        self.source_acquisitions.fetch_add(1, Ordering::AcqRel);
        Ok(receiver)
    }
}

#[async_trait]
impl MediaStream for MockMediaStream {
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
        self.try_take_source()
            .unwrap_or_else(|_| mpsc::channel(1).1)
    }
    fn try_frames_in(&self) -> rvoip_core::error::Result<mpsc::Receiver<MediaFrame>> {
        self.try_take_source()
    }
    fn reserve_frames_in(&self) -> rvoip_core::error::Result<MediaReceiverReservation> {
        let receiver = self
            .in_rx
            .lock()
            .unwrap()
            .take()
            .ok_or(RvoipError::InvalidState(
                "mock media source receiver was already acquired",
            ))?;
        let slot = Arc::clone(&self.in_rx);
        let acquisitions = Arc::clone(&self.source_acquisitions);
        Ok(MediaReceiverReservation::new(receiver, move |receiver| {
            let mut slot = slot.lock().unwrap();
            debug_assert!(slot.is_none(), "reserved mock receiver slot was replaced");
            if slot.is_none() {
                *slot = Some(receiver);
            }
        })
        .with_commit_hook(move || {
            acquisitions.fetch_add(1, Ordering::AcqRel);
        }))
    }
    fn frames_out(&self) -> mpsc::Sender<MediaFrame> {
        self.out_tx.clone()
    }
    fn try_frames_out(&self) -> rvoip_core::error::Result<mpsc::Sender<MediaFrame>> {
        if self.writable.load(Ordering::Acquire) {
            Ok(self.out_tx.clone())
        } else {
            Err(RvoipError::InvalidState(
                "mock media stream is not activated",
            ))
        }
    }
    fn try_peer_frames_out(
        &self,
    ) -> rvoip_core::error::Result<mpsc::Sender<rvoip_core::peer_media::PeerMediaFrame>> {
        self.peer_queue
            .lock()
            .unwrap()
            .clone()
            .ok_or(RvoipError::NotImplemented(
                "MediaStream::try_peer_frames_out",
            ))
    }
    fn try_gated_frames_out(&self) -> Option<Arc<dyn GatedFrameInput>> {
        self.landing_probe
            .lock()
            .unwrap()
            .clone()
            .map(|probe| probe as Arc<dyn GatedFrameInput>)
    }
    fn media_lane(&self) -> Option<MediaLanePlacement> {
        self.media_lane.lock().unwrap().clone()
    }
    fn quality_snapshot(&self) -> QualitySnapshot {
        self.quality.lock().unwrap().clone().unwrap_or_default()
    }
    fn has_quality_measurement(&self) -> bool {
        self.quality.lock().unwrap().is_some()
    }
    fn feedback_stats(&self) -> Option<MediaFeedbackStats> {
        self.feedback.lock().unwrap().clone()
    }
    fn request_keyframe(&self, request: KeyframeRequest) -> rvoip_core::error::Result<()> {
        self.keyframes_requested.lock().unwrap().push(request);
        Ok(())
    }
    fn subscribe_keyframe_requests(
        &self,
    ) -> Option<tokio::sync::broadcast::Receiver<KeyframeRequest>> {
        Some(self.peer_keyframe_requests.subscribe())
    }
    async fn close(self: Arc<Self>) -> rvoip_core::error::Result<()> {
        Ok(())
    }
}

// =====================================================================
// Media lane test support
// =====================================================================

const TEST_LANE_THREAD: &str = "rvoip-test-media-lane";

/// A current-thread runtime on its own named thread, standing in for a SIP
/// leg's media lane.
struct TestLane {
    handle: tokio::runtime::Handle,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl TestLane {
    fn start() -> Self {
        let (handle_tx, handle_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let thread = std::thread::Builder::new()
            .name(TEST_LANE_THREAD.to_string())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("lane runtime");
                handle_tx
                    .send(runtime.handle().clone())
                    .expect("lane handle");
                runtime.block_on(async move {
                    let _ = stop_rx.await;
                });
            })
            .expect("lane thread");
        let handle = handle_rx.recv().expect("lane started");
        Self {
            handle,
            stop: Some(stop_tx),
            thread: Some(thread),
        }
    }

    /// A placement on this lane hosting the given graphs.
    fn placement(&self, reader_graphs: bool, writer_graphs: bool) -> MediaLanePlacement {
        MediaLanePlacement::new(self.handle.clone())
            .with_reader_graphs(reader_graphs)
            .with_writer_graphs(writer_graphs)
    }
}

impl Drop for TestLane {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Where a frame was written into a stream from.
#[derive(Clone, Debug)]
struct Landing {
    runtime: tokio::runtime::Id,
    thread: Option<String>,
}

/// An always-open gated input that records where each frame was committed
/// from (see [`MockMediaStream::offer_landing_probe`]).
struct LandingProbe {
    channel: mpsc::Sender<MediaFrame>,
    landings: StdMutex<Vec<Landing>>,
}

impl LandingProbe {
    fn landings(&self) -> Vec<Landing> {
        self.landings.lock().unwrap().clone()
    }

    /// Whether every recorded frame was written from `lane`, or from no lane
    /// at all.
    fn all_on(&self, lane: Option<&TestLane>) -> bool {
        let landings = self.landings();
        !landings.is_empty()
            && landings.iter().all(|landing| match lane {
                Some(lane) => {
                    landing.runtime == lane.handle.id()
                        && landing.thread.as_deref() == Some(TEST_LANE_THREAD)
                }
                None => landing.thread.as_deref() != Some(TEST_LANE_THREAD),
            })
    }
}

impl GatedFrameInput for LandingProbe {
    fn channel(&self) -> &mpsc::Sender<MediaFrame> {
        &self.channel
    }

    fn admission(&self) -> GatedFrameAdmission {
        if self.channel.is_closed() {
            GatedFrameAdmission::Closed
        } else {
            GatedFrameAdmission::Open
        }
    }

    fn left_open(&self) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(std::future::pending())
    }

    fn commit(&self, permit: mpsc::Permit<'_, MediaFrame>, frame: MediaFrame) -> bool {
        self.landings.lock().unwrap().push(Landing {
            runtime: tokio::runtime::Handle::current().id(),
            thread: std::thread::current().name().map(str::to_owned),
        });
        permit.send(frame);
        true
    }
}

// =====================================================================
// MockAdapter
// =====================================================================

struct MockAdapter {
    transport: Transport,
    /// One stream per ConnectionId (audio).
    streams: dashmap::DashMap<ConnectionId, Arc<MockMediaStream>>,
    events_tx: mpsc::Sender<AdapterEvent>,
    events_rx: StdMutex<Option<mpsc::Receiver<AdapterEvent>>>,
    stream_gates: dashmap::DashMap<ConnectionId, Arc<StreamLookupGate>>,
    empty_stream_lookups: dashmap::DashSet<ConnectionId>,
    data_send_gates: dashmap::DashMap<ConnectionId, Arc<DataSendGate>>,
    sent_data_messages: StdMutex<Vec<(ConnectionId, DataMessage)>>,
    renegotiated_audio: StdMutex<Option<CodecInfo>>,
    /// Connections the orchestrator asked this adapter to end.
    ended: StdMutex<Vec<ConnectionId>>,
}

struct StreamLookupGate {
    armed: AtomicBool,
    entered: Notify,
    release: Notify,
}

struct DataSendGate {
    entered: Notify,
    release: Notify,
    released: AtomicBool,
}

impl DataSendGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: Notify::new(),
            release: Notify::new(),
            released: AtomicBool::new(false),
        })
    }

    async fn wait(&self) {
        self.entered.notify_waiters();
        while !self.released.load(Ordering::Acquire) {
            self.release.notified().await;
        }
    }

    fn release(&self) {
        self.released.store(true, Ordering::Release);
        self.release.notify_waiters();
    }
}

impl StreamLookupGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            armed: AtomicBool::new(true),
            entered: Notify::new(),
            release: Notify::new(),
        })
    }
}

impl MockAdapter {
    fn new(transport: Transport) -> Arc<Self> {
        let (events_tx, events_rx) = mpsc::channel(64);
        Arc::new(Self {
            transport,
            streams: dashmap::DashMap::new(),
            events_tx,
            events_rx: StdMutex::new(Some(events_rx)),
            stream_gates: dashmap::DashMap::new(),
            empty_stream_lookups: dashmap::DashSet::new(),
            data_send_gates: dashmap::DashMap::new(),
            sent_data_messages: StdMutex::new(Vec::new()),
            renegotiated_audio: StdMutex::new(None),
            ended: StdMutex::new(Vec::new()),
        })
    }

    fn ended(&self) -> Vec<ConnectionId> {
        self.ended.lock().unwrap().clone()
    }

    fn register_connection(&self, id: ConnectionId, stream: Arc<MockMediaStream>) {
        self.streams.insert(id, stream);
    }

    fn gate_next_stream_lookup(&self, id: ConnectionId) -> Arc<StreamLookupGate> {
        let gate = StreamLookupGate::new();
        self.stream_gates.insert(id, Arc::clone(&gate));
        gate
    }

    #[cfg(feature = "test-hooks")]
    fn return_no_stream_once(&self, id: ConnectionId) {
        self.empty_stream_lookups.insert(id);
    }

    async fn announce(&self, id: ConnectionId, session_id: SessionId) {
        let conn = Connection {
            id: id.clone(),
            session_id,
            participant_id: ParticipantId::new(),
            transport: self.transport,
            direction: Direction::Inbound,
            state: ConnectionState::Connecting,
            capabilities: CapabilityDescriptor::default(),
            negotiated_codecs: NegotiatedCodecs::default(),
            streams: Vec::new(),
            messaging_enabled: false,
            transport_handle: TransportHandle(Arc::new(())),
            opened_at: Utc::now(),
            closed_at: None,
        };
        let _ = self
            .events_tx
            .send(AdapterEvent::InboundConnection { connection: conn })
            .await;
    }

    async fn announce_end(&self, id: ConnectionId) {
        self.events_tx
            .send(AdapterEvent::Ended {
                connection_id: id,
                reason: AdapterEndReason::Normal,
            })
            .await
            .expect("announce mock connection end");
    }

    fn sent_data_messages(&self) -> Vec<(ConnectionId, DataMessage)> {
        self.sent_data_messages.lock().unwrap().clone()
    }

    fn gate_data_send(&self, id: ConnectionId) -> Arc<DataSendGate> {
        let gate = DataSendGate::new();
        self.data_send_gates.insert(id, Arc::clone(&gate));
        gate
    }

    fn set_renegotiated_audio(&self, codec: CodecInfo) {
        *self.renegotiated_audio.lock().unwrap() = Some(codec);
    }
}

#[async_trait]
impl ConnectionAdapter for MockAdapter {
    fn transport(&self) -> Transport {
        self.transport
    }
    fn kind(&self) -> AdapterKind {
        AdapterKind::Substrate
    }

    async fn originate(&self, _r: OriginateRequest) -> rvoip_core::error::Result<ConnectionHandle> {
        Err(RvoipError::NotImplemented("mock"))
    }
    async fn accept(&self, _c: ConnectionId) -> rvoip_core::error::Result<()> {
        Ok(())
    }
    async fn reject(&self, _c: ConnectionId, _r: RejectReason) -> rvoip_core::error::Result<()> {
        Ok(())
    }
    async fn end(&self, c: ConnectionId, _r: AdapterEndReason) -> rvoip_core::error::Result<()> {
        self.ended.lock().unwrap().push(c);
        Ok(())
    }
    async fn hold(&self, _c: ConnectionId) -> rvoip_core::error::Result<()> {
        Ok(())
    }
    async fn resume(&self, _c: ConnectionId) -> rvoip_core::error::Result<()> {
        Ok(())
    }
    async fn transfer(
        &self,
        _c: ConnectionId,
        _t: TransferTarget,
    ) -> rvoip_core::error::Result<()> {
        Ok(())
    }
    async fn streams(
        &self,
        c: ConnectionId,
    ) -> rvoip_core::error::Result<Vec<Arc<dyn MediaStream>>> {
        let gate = self
            .stream_gates
            .get(&c)
            .map(|entry| Arc::clone(entry.value()));
        if let Some(gate) = gate {
            if gate.armed.swap(false, Ordering::SeqCst) {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
        }
        if self.empty_stream_lookups.remove(&c).is_some() {
            return Ok(Vec::new());
        }
        match self.streams.get(&c) {
            Some(s) => Ok(vec![s.clone() as Arc<dyn MediaStream>]),
            None => Ok(Vec::new()),
        }
    }
    async fn send_message(&self, _c: ConnectionId, _m: Message) -> rvoip_core::error::Result<()> {
        Ok(())
    }
    async fn send_data_message(
        &self,
        connection_id: ConnectionId,
        message: DataMessage,
    ) -> rvoip_core::error::Result<()> {
        let gate = self
            .data_send_gates
            .get(&connection_id)
            .map(|gate| Arc::clone(gate.value()));
        if let Some(gate) = gate {
            gate.wait().await;
        }
        self.sent_data_messages
            .lock()
            .unwrap()
            .push((connection_id, message));
        Ok(())
    }
    async fn send_dtmf(
        &self,
        _c: ConnectionId,
        _digits: &str,
        _ms: u32,
    ) -> rvoip_core::error::Result<()> {
        Ok(())
    }
    async fn renegotiate_media(
        &self,
        _c: ConnectionId,
        _caps: CapabilityDescriptor,
    ) -> rvoip_core::error::Result<rvoip_core::capability::NegotiatedCodecs> {
        Ok(NegotiatedCodecs {
            audio: self.renegotiated_audio.lock().unwrap().clone(),
            video: None,
        })
    }
    fn subscribe_events(&self) -> mpsc::Receiver<AdapterEvent> {
        self.events_rx
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| mpsc::channel(1).1)
    }
    fn capabilities(&self) -> CapabilityDescriptor {
        CapabilityDescriptor::default()
    }
    async fn verify_request_signature(
        &self,
        _c: ConnectionId,
        _sig: SignatureHeaders,
    ) -> rvoip_core::error::Result<IdentityAssurance> {
        Err(RvoipError::NotImplemented("mock"))
    }
}

// =====================================================================
// Helpers
// =====================================================================

fn mk_frame(stream_id: StreamId, byte: u8) -> MediaFrame {
    MediaFrame {
        stream_id,
        kind: StreamKind::Audio,
        payload: Bytes::from(vec![byte]),
        timestamp_rtp: 0,
        captured_at: Utc::now(),
        payload_type: None,
    }
}

struct CountingAsrProvider {
    pushes: Arc<AtomicUsize>,
}

struct CountingAsrStream {
    pushes: Arc<AtomicUsize>,
}

struct OneResultAsrProvider;

struct OneResultAsrStream {
    delivered: AtomicBool,
}

struct SayDialog;

struct CountingTtsProvider {
    cancellations: Arc<AtomicUsize>,
}

struct CountingTtsPlayback {
    cancellations: Arc<AtomicUsize>,
    frame_delivered: AtomicBool,
    codec: CodecInfo,
}

#[async_trait]
impl AsrProvider for CountingAsrProvider {
    async fn open_stream(
        &self,
        _conn: ConnectionId,
        _config: AsrConfig,
    ) -> rvoip_core::error::Result<Box<dyn AsrStream>> {
        Ok(Box::new(CountingAsrStream {
            pushes: Arc::clone(&self.pushes),
        }))
    }
}

#[async_trait]
impl AsrStream for CountingAsrStream {
    async fn push(&self, _frame: MediaFrame) -> rvoip_core::error::Result<()> {
        self.pushes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    async fn next(&self) -> Option<AsrResult> {
        std::future::pending().await
    }

    async fn close(&self) -> rvoip_core::error::Result<()> {
        Ok(())
    }
}

#[async_trait]
impl AsrProvider for OneResultAsrProvider {
    async fn open_stream(
        &self,
        _conn: ConnectionId,
        _config: AsrConfig,
    ) -> rvoip_core::error::Result<Box<dyn AsrStream>> {
        Ok(Box::new(OneResultAsrStream {
            delivered: AtomicBool::new(false),
        }))
    }
}

#[async_trait]
impl AsrStream for OneResultAsrStream {
    async fn push(&self, _frame: MediaFrame) -> rvoip_core::error::Result<()> {
        Ok(())
    }

    async fn next(&self) -> Option<AsrResult> {
        if !self.delivered.swap(true, Ordering::AcqRel) {
            return Some(AsrResult {
                stream_id: StreamId::new(),
                speaker: None,
                text: "speak".to_string(),
                confidence: 1.0,
                is_final: true,
            });
        }
        std::future::pending().await
    }

    async fn close(&self) -> rvoip_core::error::Result<()> {
        Ok(())
    }
}

#[async_trait]
impl DialogProvider for SayDialog {
    async fn open(
        &self,
        _context: DialogContext,
    ) -> rvoip_core::error::Result<Box<dyn DialogSession>> {
        Ok(Box::new(SayDialog))
    }
}

#[async_trait]
impl DialogSession for SayDialog {
    async fn turn(&mut self, _transcript: &AsrResult) -> rvoip_core::error::Result<DialogAction> {
        Ok(DialogAction::Say {
            text: "response".to_string(),
            voice: None,
        })
    }
}

#[async_trait]
impl TtsProvider for CountingTtsProvider {
    async fn synthesize(
        &self,
        request: TtsRequest,
    ) -> rvoip_core::error::Result<Box<dyn TtsPlayback>> {
        Ok(Box::new(CountingTtsPlayback {
            cancellations: Arc::clone(&self.cancellations),
            frame_delivered: AtomicBool::new(false),
            codec: request.destination_codec.unwrap_or_default(),
        }))
    }
}

#[async_trait]
impl TtsPlayback for CountingTtsPlayback {
    fn audio_format(&self) -> TtsAudioFormat {
        TtsAudioFormat::Encoded {
            codec: self.codec.clone(),
        }
    }
    async fn next_frame(&self) -> Option<MediaFrame> {
        if !self.frame_delivered.swap(true, Ordering::AcqRel) {
            return Some(mk_frame(StreamId::new(), 7));
        }
        std::future::pending().await
    }

    async fn cancel(&self) -> rvoip_core::error::Result<()> {
        self.cancellations.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

async fn wait_for_cancellations(cancellations: &AtomicUsize, expected: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while cancellations.load(Ordering::Acquire) != expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("TTS cancellation count did not converge");
}

async fn wait_for_sink_count(graph: &rvoip_core::media_graph::MediaGraphHandle, expected: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if graph.snapshot().await.sinks.len() == expected {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("media graph sink count did not converge");
}

fn active_bridge_count(orchestrator: &Orchestrator) -> usize {
    match orchestrator.capacity_report() {
        Event::CapacityReport { active_bridges, .. } => active_bridges as usize,
        _ => unreachable!("capacity_report returns a capacity event"),
    }
}

async fn wait_for_active_bridge_count(orchestrator: &Orchestrator, expected: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while active_bridge_count(orchestrator) != expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("active bridge count did not converge");
}

async fn wait_for_connection_retirement(orchestrator: &Orchestrator, connection_id: &ConnectionId) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while orchestrator.connection_transport(connection_id).is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("connection retirement did not converge");
}

/// Spin up an Orchestrator with one MockAdapter (Quic transport) holding
/// two connections + their streams. Returns the orchestrator + the two
/// streams + their connection ids so tests can inject/observe frames.
async fn setup_two_connection_orchestrator_with_adapter(
    codec_a: &str,
    codec_b: &str,
) -> (
    Arc<Orchestrator>,
    Arc<MockMediaStream>,
    Arc<MockMediaStream>,
    ConnectionId,
    ConnectionId,
    Arc<MockAdapter>,
) {
    let adapter = MockAdapter::new(Transport::Quic);
    let conn_a = ConnectionId::new();
    let conn_b = ConnectionId::new();
    let stream_a = MockMediaStream::new(codec_a);
    let stream_b = MockMediaStream::new(codec_b);
    adapter.register_connection(conn_a.clone(), Arc::clone(&stream_a));
    adapter.register_connection(conn_b.clone(), Arc::clone(&stream_b));

    let orchestrator = Orchestrator::new(Config::default());
    orchestrator
        .register(adapter.clone() as Arc<dyn ConnectionAdapter>)
        .expect("register");

    // The orchestrator's adapter-event-pump loop runs in a spawned
    // task; it needs to observe `InboundConnection` events so the
    // connection registry is populated. Drive that by announcing two
    // inbound connections via the adapter's event channel.
    let session = SessionId::new();
    adapter.announce(conn_a.clone(), session.clone()).await;
    adapter.announce(conn_b.clone(), session).await;
    // Give the pump a beat to consume both events.
    tokio::time::sleep(Duration::from_millis(50)).await;

    (orchestrator, stream_a, stream_b, conn_a, conn_b, adapter)
}

async fn setup_two_connection_orchestrator(
    codec_a: &str,
    codec_b: &str,
) -> (
    Arc<Orchestrator>,
    Arc<MockMediaStream>,
    Arc<MockMediaStream>,
    ConnectionId,
    ConnectionId,
) {
    let (orchestrator, stream_a, stream_b, conn_a, conn_b, _adapter) =
        setup_two_connection_orchestrator_with_adapter(codec_a, codec_b).await;
    (orchestrator, stream_a, stream_b, conn_a, conn_b)
}

async fn setup_amazon_connect_bridge_orchestrator() -> (
    Arc<Orchestrator>,
    Arc<MockMediaStream>,
    Arc<MockMediaStream>,
    ConnectionId,
    ConnectionId,
) {
    let sip_adapter = MockAdapter::new(Transport::Sip);
    let connect_adapter = MockAdapter::new(Transport::AmazonConnect);
    let sip_connection = ConnectionId::new();
    let connect_connection = ConnectionId::new();
    let sip_stream = MockMediaStream::new(DEFAULT_TEST_CODEC);
    let connect_stream = MockMediaStream::with_output_capacity(DEFAULT_TEST_CODEC, 1);
    sip_adapter.register_connection(sip_connection.clone(), Arc::clone(&sip_stream));
    connect_adapter.register_connection(connect_connection.clone(), Arc::clone(&connect_stream));

    let orchestrator = Orchestrator::new(Config::default());
    orchestrator
        .register(sip_adapter.clone() as Arc<dyn ConnectionAdapter>)
        .expect("register SIP adapter");
    orchestrator
        .register(connect_adapter.clone() as Arc<dyn ConnectionAdapter>)
        .expect("register Amazon Connect adapter");

    let session = SessionId::new();
    sip_adapter
        .announce(sip_connection.clone(), session.clone())
        .await;
    connect_adapter
        .announce(connect_connection.clone(), session)
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    (
        orchestrator,
        sip_stream,
        connect_stream,
        sip_connection,
        connect_connection,
    )
}

/// Build one Session whose ingress, current service destination, and
/// replacement service destination are owned by three different adapters.
/// This mirrors the SIP -> WebRTC -> in-process-AI handoff that exercises
/// destination replacement in production without requiring live transports.
async fn setup_cross_transport_replacement_orchestrator() -> (
    Arc<Orchestrator>,
    Arc<MockMediaStream>,
    Arc<MockMediaStream>,
    Arc<MockMediaStream>,
    ConnectionId,
    ConnectionId,
    ConnectionId,
) {
    let sip_adapter = MockAdapter::new(Transport::Sip);
    let webrtc_adapter = MockAdapter::new(Transport::WebRtc);
    let ai_adapter = MockAdapter::new(Transport::InProcessAi);
    let ingress = ConnectionId::new();
    let current_destination = ConnectionId::new();
    let replacement_destination = ConnectionId::new();
    let ingress_stream = MockMediaStream::new(DEFAULT_TEST_CODEC);
    let current_stream = MockMediaStream::new(DEFAULT_TEST_CODEC);
    let replacement_stream = MockMediaStream::new(DEFAULT_TEST_CODEC);
    sip_adapter.register_connection(ingress.clone(), Arc::clone(&ingress_stream));
    webrtc_adapter.register_connection(current_destination.clone(), Arc::clone(&current_stream));
    ai_adapter.register_connection(
        replacement_destination.clone(),
        Arc::clone(&replacement_stream),
    );

    let orchestrator = Orchestrator::new(Config::default());
    orchestrator
        .register(sip_adapter.clone() as Arc<dyn ConnectionAdapter>)
        .expect("register SIP adapter");
    orchestrator
        .register(webrtc_adapter.clone() as Arc<dyn ConnectionAdapter>)
        .expect("register WebRTC adapter");
    orchestrator
        .register(ai_adapter.clone() as Arc<dyn ConnectionAdapter>)
        .expect("register in-process AI adapter");

    let session = SessionId::new();
    sip_adapter.announce(ingress.clone(), session.clone()).await;
    webrtc_adapter
        .announce(current_destination.clone(), session.clone())
        .await;
    ai_adapter
        .announce(replacement_destination.clone(), session)
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    (
        orchestrator,
        ingress_stream,
        current_stream,
        replacement_stream,
        ingress,
        current_destination,
        replacement_destination,
    )
}

struct ReplacementFaultFixture {
    orchestrator: Arc<Orchestrator>,
    ingress_adapter: Arc<MockAdapter>,
    current_adapter: Arc<MockAdapter>,
    replacement_adapter: Arc<MockAdapter>,
    ingress_stream: Arc<MockMediaStream>,
    current_stream: Arc<MockMediaStream>,
    replacement_stream: Arc<MockMediaStream>,
    ingress: ConnectionId,
    current_destination: ConnectionId,
    replacement_destination: ConnectionId,
}

impl ReplacementFaultFixture {
    fn adapter_for(&self, target: ReplacementEndpoint) -> &Arc<MockAdapter> {
        match target {
            ReplacementEndpoint::Source => &self.ingress_adapter,
            ReplacementEndpoint::OldDestination => &self.current_adapter,
            ReplacementEndpoint::PendingDestination => &self.replacement_adapter,
        }
    }

    fn connection_for(&self, target: ReplacementEndpoint) -> &ConnectionId {
        match target {
            ReplacementEndpoint::Source => &self.ingress,
            ReplacementEndpoint::OldDestination => &self.current_destination,
            ReplacementEndpoint::PendingDestination => &self.replacement_destination,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum ReplacementEndpoint {
    Source,
    OldDestination,
    PendingDestination,
}

#[derive(Clone, Copy, Debug)]
enum ReplacementAwaitBoundary {
    SourceStreamLookup,
    PendingStreamLookup,
    #[cfg(feature = "test-hooks")]
    StreamAvailabilityRetryDelay,
    #[cfg(feature = "test-hooks")]
    SourceMediaGraphInitLock,
    #[cfg(feature = "test-hooks")]
    PendingMediaGraphInitLock,
    #[cfg(feature = "test-hooks")]
    SourceToPendingRouteActivation,
    #[cfg(feature = "test-hooks")]
    PendingToSourceRouteActivation,
}

enum ReplacementAwaitGate {
    Stream(Arc<StreamLookupGate>),
    #[cfg(feature = "test-hooks")]
    Core(Arc<ReplacementPreparationTestGate>),
}

impl ReplacementAwaitGate {
    async fn wait_until_blocked(&self) {
        match self {
            Self::Stream(gate) => {
                tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
                    .await
                    .expect("replacement did not reach stream lookup gate");
            }
            #[cfg(feature = "test-hooks")]
            Self::Core(gate) => gate
                .wait_until_blocked()
                .await
                .expect("replacement did not reach core preparation gate"),
        }
    }

    fn release(&self) {
        match self {
            Self::Stream(gate) => gate.release.notify_one(),
            #[cfg(feature = "test-hooks")]
            Self::Core(gate) => gate.release(),
        }
    }
}

async fn setup_replacement_fault_fixture() -> ReplacementFaultFixture {
    let ingress_adapter = MockAdapter::new(Transport::Sip);
    let current_adapter = MockAdapter::new(Transport::WebRtc);
    let replacement_adapter = MockAdapter::new(Transport::InProcessAi);
    let ingress = ConnectionId::new();
    let current_destination = ConnectionId::new();
    let replacement_destination = ConnectionId::new();
    let ingress_stream = MockMediaStream::new(DEFAULT_TEST_CODEC);
    let current_stream = MockMediaStream::new(DEFAULT_TEST_CODEC);
    let replacement_stream = MockMediaStream::new(DEFAULT_TEST_CODEC);
    ingress_adapter.register_connection(ingress.clone(), Arc::clone(&ingress_stream));
    current_adapter.register_connection(current_destination.clone(), Arc::clone(&current_stream));
    replacement_adapter.register_connection(
        replacement_destination.clone(),
        Arc::clone(&replacement_stream),
    );

    let orchestrator = Orchestrator::new(Config::default());
    orchestrator
        .register(ingress_adapter.clone() as Arc<dyn ConnectionAdapter>)
        .expect("register fault-fixture source adapter");
    orchestrator
        .register(current_adapter.clone() as Arc<dyn ConnectionAdapter>)
        .expect("register fault-fixture old adapter");
    orchestrator
        .register(replacement_adapter.clone() as Arc<dyn ConnectionAdapter>)
        .expect("register fault-fixture pending adapter");
    let mut events = orchestrator.subscribe_events();

    let session = SessionId::new();
    ingress_adapter
        .announce(ingress.clone(), session.clone())
        .await;
    current_adapter
        .announce(current_destination.clone(), session.clone())
        .await;
    replacement_adapter
        .announce(replacement_destination.clone(), session)
        .await;
    tokio::time::timeout(Duration::from_secs(2), async {
        let mut ingress_published = false;
        let mut current_published = false;
        let mut replacement_published = false;
        while !(ingress_published && current_published && replacement_published) {
            if let Event::ConnectionInbound { connection_id, .. } =
                events.recv().await.expect("core event bus closed")
            {
                ingress_published |= connection_id == ingress;
                current_published |= connection_id == current_destination;
                replacement_published |= connection_id == replacement_destination;
            }
        }
    })
    .await
    .expect("replacement fault fixture was not admitted");

    ReplacementFaultFixture {
        orchestrator,
        ingress_adapter,
        current_adapter,
        replacement_adapter,
        ingress_stream,
        current_stream,
        replacement_stream,
        ingress,
        current_destination,
        replacement_destination,
    }
}

async fn wait_for_data_message_count(adapter: &MockAdapter, expected: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while adapter.sent_data_messages().len() < expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("bridged data message count did not converge");
}

#[derive(Default)]
struct SelectiveDataPolicy {
    seen: StdMutex<Vec<(ConnectionId, ConnectionId, String)>>,
}

impl SelectiveDataPolicy {
    fn seen(&self) -> Vec<(ConnectionId, ConnectionId, String)> {
        self.seen.lock().unwrap().clone()
    }
}

impl DataMessageBridgePolicy for SelectiveDataPolicy {
    fn decide(
        &self,
        source: &ConnectionId,
        target: &ConnectionId,
        mut message: DataMessage,
    ) -> BridgedDataMessageDecision {
        self.seen
            .lock()
            .unwrap()
            .push((source.clone(), target.clone(), message.label.clone()));
        match message.label.as_str() {
            "policy.drop" => BridgedDataMessageDecision::Drop,
            "policy.transform" => {
                message.label = "policy.transformed".to_string();
                message.content_type = "application/octet-stream".to_string();
                BridgedDataMessageDecision::Forward(message)
            }
            "policy.invalid-transform" => {
                message.label.clear();
                BridgedDataMessageDecision::Forward(message)
            }
            "policy.panic" => panic!("deterministic test policy panic"),
            _ => BridgedDataMessageDecision::Forward(message),
        }
    }
}

async fn wait_for_policy_count(policy: &SelectiveDataPolicy, expected: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while policy.seen().len() < expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("bridge data policy count did not converge");
}

fn assert_send<T: Send>(_: T) {}

#[test]
fn public_bridge_futures_remain_send_for_multithreaded_call_actors() {
    let orchestrator = Orchestrator::new(Config::default());
    let left = ConnectionId::new();
    let right = ConnectionId::new();
    let policy: Arc<dyn DataMessageBridgePolicy> = Arc::new(SelectiveDataPolicy::default());
    assert_send(orchestrator.bridge_connections_with_data_policy(
        left.clone(),
        right.clone(),
        policy,
    ));
    assert_send(orchestrator.bridge_connections_directional(
        left.clone(),
        right.clone(),
        DirectionalMediaBridgePlan::new(true, false).unwrap(),
    ));
    assert_send(orchestrator.bridge_connections(left, right));
}

// =====================================================================
// Tests
// =====================================================================

#[tokio::test]
async fn bridge_passes_frames_through_when_codecs_match() {
    let _ = tracing_subscriber::fmt::try_init();
    let (orch, stream_a, stream_b, conn_a, conn_b) =
        setup_two_connection_orchestrator(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC).await;

    let mut b_out = stream_b.take_external_out();
    let _bridge_id = orch
        .bridge_connections(conn_a.clone(), conn_b.clone())
        .await
        .expect("bridge");

    // Inject 5 frames into A; they should arrive on B unchanged.
    for i in 0u8..5 {
        stream_a.inject(mk_frame(stream_a.id(), i)).await;
    }

    let mut received = Vec::new();
    while received.len() < 5 {
        let frame = tokio::time::timeout(Duration::from_secs(2), b_out.recv())
            .await
            .expect("timeout")
            .expect("closed");
        received.push(frame.payload[0]);
    }
    assert_eq!(received, (0u8..5).collect::<Vec<_>>());
}

/// 20 ms of G.711 µ-law caller audio, distinct per frame.
fn caller_pcmu(stream_id: StreamId, value: u8) -> MediaFrame {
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

/// Bridge a SIP-like caller leg to an in-process echo AI, run caller audio
/// through a hold and a resume, end the AI, and return what the caller heard
/// back (payload and RTP timestamp, in order).
async fn run_caller_to_echo_ai_bridge(gated_input: bool) -> Vec<(Vec<u8>, u32)> {
    run_caller_to_echo_ai_bridge_on(gated_input, None, Config::default()).await
}

/// [`run_caller_to_echo_ai_bridge`] with the caller leg publishing `lane`
/// (hosting reader and writer graphs) and the orchestrator built from
/// `config`. With a lane, the caller's audio reaches the AI from the lane and
/// the AI's audio reaches the caller from the lane.
async fn run_caller_to_echo_ai_bridge_on(
    gated_input: bool,
    lane: Option<&TestLane>,
    config: Config,
) -> Vec<(Vec<u8>, u32)> {
    let sip_adapter = MockAdapter::new(Transport::Sip);
    let ingress = ConnectionId::new();
    let caller = MockMediaStream::new(DEFAULT_TEST_CODEC);
    caller.set_media_lane(lane.map(|lane| lane.placement(true, true)));
    // Only a laned caller offers the probe, so the unplaced bridge keeps the
    // caller's plain outbound channel.
    let caller_probe = lane.map(|_| caller.offer_landing_probe());
    sip_adapter.register_connection(ingress.clone(), Arc::clone(&caller));
    let ai_adapter =
        InProcessAiAdapter::echo(InProcessAiConfig::default().with_gated_input(gated_input))
            .expect("echo AI adapter");
    let orchestrator = Orchestrator::new(config);
    orchestrator
        .register(sip_adapter.clone() as Arc<dyn ConnectionAdapter>)
        .expect("register SIP adapter");
    orchestrator
        .register(Arc::clone(&ai_adapter) as Arc<dyn ConnectionAdapter>)
        .expect("register in-process AI adapter");
    let conversation = orchestrator
        .open_conversation(
            rvoip_core::TenantId::new(),
            rvoip_core::conversation::ConversationPolicy::default(),
            std::collections::HashMap::new(),
        )
        .await
        .expect("open conversation");
    let session = orchestrator
        .start_session(
            conversation,
            rvoip_core::session::SessionMedium::Voice,
            vec![],
        )
        .await
        .expect("start voice session");
    sip_adapter.announce(ingress.clone(), session.clone()).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let prepared = orchestrator
        .prepare_outbound_connection(
            OriginateRequest::new(
                session,
                ParticipantId::new(),
                "echo-assistant",
                Direction::Outbound,
                ai_adapter.capabilities(),
            )
            .with_transport(Transport::InProcessAi),
        )
        .await
        .expect("prepare AI connection");
    let ai = prepared.connection_id().clone();
    prepared.commit().await.expect("commit AI connection");
    let ai_stream = ai_adapter
        .streams(ai.clone())
        .await
        .expect("AI streams")
        .into_iter()
        .next()
        .expect("AI audio stream");
    assert_eq!(ai_stream.try_gated_frames_out().is_some(), gated_input);

    let mut heard = caller.take_external_out();
    orchestrator
        .bridge_connections(ingress.clone(), ai.clone())
        .await
        .expect("bridge caller to AI");
    let graph = orchestrator
        .media_graph_for_connection(ingress.clone())
        .await
        .expect("caller graph");
    let mut echoed = Vec::new();
    async fn echo_of(heard: &mut mpsc::Receiver<MediaFrame>) -> (Vec<u8>, u32) {
        let frame = tokio::time::timeout(Duration::from_secs(2), heard.recv())
            .await
            .expect("echo deadline")
            .expect("caller output open");
        (frame.payload.to_vec(), frame.timestamp_rtp)
    }

    for value in 0..8u8 {
        caller.inject(caller_pcmu(caller.id(), value)).await;
        echoed.push(echo_of(&mut heard).await);
    }

    // Held: the route still takes caller audio, and the AI gate discards it.
    ai_adapter.hold(ai.clone()).await.expect("hold AI");
    for value in 8..12u8 {
        caller.inject(caller_pcmu(caller.id(), value)).await;
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let snapshot = graph.snapshot().await;
            if snapshot.sinks[0].offered_frames >= 12 && snapshot.sinks[0].queue_depth == 0 {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("held audio offered to the AI route");
    assert!(
        tokio::time::timeout(Duration::from_millis(100), heard.recv())
            .await
            .is_err(),
        "a held AI echoed caller audio"
    );

    ai_adapter.resume(ai.clone()).await.expect("resume AI");
    for value in 12..16u8 {
        caller.inject(caller_pcmu(caller.id(), value)).await;
        echoed.push(echo_of(&mut heard).await);
    }
    // The AI's audio graph (no lane of its own) wrote into the caller from
    // the caller's lane.
    if let Some(probe) = &caller_probe {
        assert_eq!(probe.landings().len(), echoed.len());
        assert!(
            probe.all_on(lane),
            "AI audio was written into the caller from {:?}",
            probe.landings()
        );
    }

    orchestrator
        .end_connection(ai, AdapterEndReason::Normal)
        .await
        .expect("end AI");
    tokio::time::timeout(Duration::from_secs(2), async {
        while ai_adapter.resource_snapshot() != Default::default() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("AI route released every resource");
    echoed
}

/// An in-process AI bridged to a caller hears the same caller audio, in the
/// same order and with the same hold/resume behaviour, whether its stream
/// offers the gated input (no input pump per frame) or not, and both tear
/// down cleanly.
#[tokio::test]
async fn in_process_ai_gated_input_matches_its_input_pump_through_a_bridge() {
    let pumped = run_caller_to_echo_ai_bridge(false).await;
    let gated = run_caller_to_echo_ai_bridge(true).await;
    assert_eq!(pumped.len(), 12);
    assert_eq!(gated, pumped);
}

/// An AI bridge whose caller leg publishes a media lane runs both of its
/// graphs there (caller audio to the AI, and AI audio to the caller), and the
/// caller hears exactly what it hears with no lane, through the same hold,
/// resume and end, with or without the AI's gated input.
#[tokio::test]
async fn in_process_ai_bridge_on_the_callers_media_lane_matches_the_unplaced_bridge() {
    let lane = TestLane::start();
    let reference = run_caller_to_echo_ai_bridge(false).await;
    assert_eq!(reference.len(), 12);
    for gated_input in [false, true] {
        let placed =
            run_caller_to_echo_ai_bridge_on(gated_input, Some(&lane), Config::default()).await;
        assert_eq!(placed, reference, "gated_input={gated_input}");
    }
}

/// With lane-inline delivery, the same AI bridge on the caller's lane hands
/// caller audio to the AI and AI audio to the caller from the graphs' actors
/// on the lane, and the caller still hears exactly what it hears with no
/// lane, through the same hold, resume and end.
#[tokio::test]
async fn in_process_ai_bridge_inline_on_the_callers_lane_matches_the_unplaced_bridge() {
    let lane = TestLane::start();
    let reference = run_caller_to_echo_ai_bridge(false).await;
    assert_eq!(reference.len(), 12);
    for gated_input in [false, true] {
        let inline = run_caller_to_echo_ai_bridge_on(
            gated_input,
            Some(&lane),
            Config::default().with_lane_inline_graph_delivery(true),
        )
        .await;
        assert_eq!(inline, reference, "gated_input={gated_input}");
    }
}

/// Each graph of a bridge runs where its streams' published lanes put it:
/// on the source's lane when the source hosts reader graphs, on the
/// target's lane when only the target has one and hosts writer graphs, and
/// on the caller's runtime otherwise. What crosses is the same everywhere.
#[tokio::test]
async fn bridge_graphs_run_on_the_media_lane_their_streams_publish() {
    let lane = TestLane::start();
    let mut reference = None;
    // (published by A, a_to_b on the lane, b_to_a on the lane)
    for (published, a_to_b_on_lane, b_to_a_on_lane) in [
        (None, false, false),
        (Some((true, true)), true, true),
        (Some((true, false)), true, false),
        (Some((false, true)), false, true),
        (Some((false, false)), false, false),
    ] {
        let (orch, stream_a, stream_b, conn_a, conn_b) =
            setup_two_connection_orchestrator(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC).await;
        stream_a.set_media_lane(published.map(|(reader, writer)| lane.placement(reader, writer)));
        let into_a = stream_a.offer_landing_probe();
        let into_b = stream_b.offer_landing_probe();
        let mut a_out = stream_a.take_external_out();
        let mut b_out = stream_b.take_external_out();
        let bridge = orch
            .bridge_connections(conn_a.clone(), conn_b.clone())
            .await
            .expect("bridge");
        let mut crossed = Vec::new();
        for value in 0..6u8 {
            stream_a.inject(caller_pcmu(stream_a.id(), value)).await;
            let frame = tokio::time::timeout(Duration::from_secs(2), b_out.recv())
                .await
                .expect("A to B")
                .expect("B open");
            crossed.push((frame.payload.to_vec(), frame.timestamp_rtp));
        }
        for value in 10..16u8 {
            stream_b.inject(caller_pcmu(stream_b.id(), value)).await;
            let frame = tokio::time::timeout(Duration::from_secs(2), a_out.recv())
                .await
                .expect("B to A")
                .expect("A open");
            crossed.push((frame.payload.to_vec(), frame.timestamp_rtp));
        }
        assert!(
            into_b.all_on(a_to_b_on_lane.then_some(&lane)),
            "published={published:?}: A-to-B frames written from {:?}",
            into_b.landings()
        );
        assert!(
            into_a.all_on(b_to_a_on_lane.then_some(&lane)),
            "published={published:?}: B-to-A frames written from {:?}",
            into_a.landings()
        );
        match &reference {
            None => reference = Some(crossed),
            Some(reference) => assert_eq!(&crossed, reference, "published={published:?}"),
        }
        orch.unbridge_connections(bridge).await.expect("unbridge");
        wait_for_active_bridge_count(&orch, 0).await;
    }
}

#[tokio::test]
async fn bridge_destination_replacement_cuts_media_over_and_fences_stale_generation() {
    let (
        orch,
        ingress_stream,
        current_stream,
        replacement_stream,
        ingress,
        current_destination,
        replacement_destination,
    ) = setup_cross_transport_replacement_orchestrator().await;
    let mut ingress_out = ingress_stream.take_external_out();
    let mut current_out = current_stream.take_external_out();
    let mut replacement_out = replacement_stream.take_external_out();
    let original_bridge = orch
        .bridge_connections(ingress.clone(), current_destination.clone())
        .await
        .expect("initial SIP-to-WebRTC bridge");

    ingress_stream
        .inject(mk_frame(ingress_stream.id(), 1))
        .await;
    let before_cutover = tokio::time::timeout(Duration::from_secs(2), current_out.recv())
        .await
        .expect("current destination did not receive pre-cutover media")
        .expect("current destination output closed");
    assert_eq!(before_cutover.payload[0], 1);

    let replacement = orch
        .replace_bridge_destination(
            original_bridge.clone(),
            ingress.clone(),
            current_destination.clone(),
            replacement_destination.clone(),
        )
        .await
        .expect("replace WebRTC destination with in-process AI");
    assert_ne!(replacement.bridge_id, original_bridge);
    assert_eq!(replacement.previous_bridge_id, original_bridge);
    assert_eq!(replacement.ingress, ingress);
    assert_eq!(replacement.previous_destination, current_destination);
    assert_eq!(replacement.destination, replacement_destination);

    ingress_stream
        .inject(mk_frame(ingress_stream.id(), 2))
        .await;
    let after_cutover = tokio::time::timeout(Duration::from_secs(2), replacement_out.recv())
        .await
        .expect("replacement destination did not receive post-cutover media")
        .expect("replacement destination output closed");
    assert_eq!(after_cutover.payload[0], 2);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), current_out.recv())
            .await
            .is_err(),
        "retired destination continued receiving ingress media"
    );

    replacement_stream
        .inject(mk_frame(replacement_stream.id(), 3))
        .await;
    let reverse = tokio::time::timeout(Duration::from_secs(2), ingress_out.recv())
        .await
        .expect("ingress did not receive replacement return media")
        .expect("ingress output closed");
    assert_eq!(reverse.payload[0], 3);

    assert!(matches!(
        orch.replace_bridge_destination(
            original_bridge.clone(),
            ingress.clone(),
            current_destination,
            replacement_destination.clone(),
        )
        .await,
        Err(RvoipError::BridgeNotFound(id)) if id == original_bridge
    ));

    ingress_stream
        .inject(mk_frame(ingress_stream.id(), 4))
        .await;
    let after_stale_attempt = tokio::time::timeout(Duration::from_secs(2), replacement_out.recv())
        .await
        .expect("stale replacement disturbed the committed bridge")
        .expect("replacement destination output closed");
    assert_eq!(after_stale_attempt.payload[0], 4);

    orch.unbridge_connections(replacement.bridge_id)
        .await
        .expect("remove replacement bridge");
}

#[tokio::test(flavor = "current_thread")]
async fn committed_bridge_replacement_returns_before_retired_cleanup_can_be_cancelled() {
    let (
        orch,
        ingress_stream,
        _current_stream,
        replacement_stream,
        ingress,
        current_destination,
        replacement_destination,
    ) = setup_cross_transport_replacement_orchestrator().await;
    let mut replacement_out = replacement_stream.take_external_out();
    let original_bridge = orch
        .bridge_connections(ingress.clone(), current_destination.clone())
        .await
        .expect("initial bridge");
    // Subscribe after the initial generation so the first relevant event is
    // produced by replacement itself.
    let mut events = orch.subscribe_events();
    let replacement = orch.replace_bridge_destination(
        original_bridge.clone(),
        ingress.clone(),
        current_destination,
        replacement_destination,
    );
    tokio::pin!(replacement);

    let receipt = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            tokio::select! {
                biased;
                result = &mut replacement => break result.expect("replacement"),
                event = events.recv() => {
                    if matches!(
                        event.expect("core event bus"),
                        Event::ConnectionsUnbridged { bridge_id, .. }
                            if bridge_id == original_bridge
                    ) {
                        panic!(
                            "a committed replacement yielded before returning its generation receipt"
                        );
                    }
                }
            }
        }
    })
    .await
    .expect("replacement did not return its commit receipt");

    ingress_stream
        .inject(mk_frame(ingress_stream.id(), 9))
        .await;
    let forwarded = tokio::time::timeout(Duration::from_secs(2), replacement_out.recv())
        .await
        .expect("replacement did not receive media")
        .expect("replacement output closed");
    assert_eq!(forwarded.payload[0], 9);

    orch.unbridge_connections(receipt.bridge_id)
        .await
        .expect("remove replacement bridge");
    orch.drain_connection_lifecycle_tasks().await;
}

#[tokio::test(flavor = "current_thread")]
async fn bridge_replacement_fences_blocked_data_for_the_retired_destination() {
    let adapter = MockAdapter::new(Transport::Quic);
    let ingress = ConnectionId::new();
    let retired_destination = ConnectionId::new();
    let replacement_destination = ConnectionId::new();
    for connection_id in [
        ingress.clone(),
        retired_destination.clone(),
        replacement_destination.clone(),
    ] {
        adapter.register_connection(connection_id, MockMediaStream::new(DEFAULT_TEST_CODEC));
    }

    let orch = Orchestrator::new(Config::default());
    orch.register(adapter.clone() as Arc<dyn ConnectionAdapter>)
        .expect("register adapter");
    let session = SessionId::new();
    adapter.announce(ingress.clone(), session.clone()).await;
    adapter
        .announce(retired_destination.clone(), session.clone())
        .await;
    adapter
        .announce(replacement_destination.clone(), session)
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let original_bridge = orch
        .bridge_connections(ingress.clone(), retired_destination.clone())
        .await
        .expect("initial bridge");
    let blocked_send = adapter.gate_data_send(retired_destination.clone());
    let entered = blocked_send.entered.notified();
    tokio::pin!(entered);
    entered.as_mut().enable();
    let stale = DataMessage::reliable("stale", "text/plain", "old generation");
    adapter
        .events_tx
        .send(AdapterEvent::DataMessage {
            connection_id: ingress.clone(),
            message: stale,
        })
        .await
        .expect("queue data for retired destination");
    tokio::time::timeout(Duration::from_secs(2), &mut entered)
        .await
        .expect("old data worker did not enter blocked send");

    let replacement = orch
        .replace_bridge_destination(
            original_bridge,
            ingress.clone(),
            retired_destination.clone(),
            replacement_destination.clone(),
        )
        .await
        .expect("replace destination");

    // Releasing the adapter-side send after the replacement receipt must not
    // allow work retained by the old generation to reach its former peer.
    blocked_send.release();
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    assert!(
        adapter.sent_data_messages().is_empty(),
        "retired bridge data crossed the replacement boundary"
    );

    let fresh = DataMessage::reliable("fresh", "text/plain", "new generation");
    adapter
        .events_tx
        .send(AdapterEvent::DataMessage {
            connection_id: ingress,
            message: fresh.clone(),
        })
        .await
        .expect("queue data for replacement destination");
    wait_for_data_message_count(&adapter, 1).await;
    assert_eq!(
        adapter.sent_data_messages(),
        vec![(replacement_destination, fresh)]
    );

    orch.unbridge_connections(replacement.bridge_id)
        .await
        .expect("remove replacement bridge");
    orch.drain_connection_lifecycle_tasks().await;
}

#[tokio::test]
async fn failed_bridge_destination_replacement_rolls_back_and_can_retry() {
    let (
        orch,
        ingress_stream,
        current_stream,
        replacement_stream,
        ingress,
        current_destination,
        replacement_destination,
    ) = setup_cross_transport_replacement_orchestrator().await;
    let mut current_out = current_stream.take_external_out();
    replacement_stream.set_writable(false);
    let original_bridge = orch
        .bridge_connections(ingress.clone(), current_destination.clone())
        .await
        .expect("initial bridge");

    assert!(matches!(
        orch.replace_bridge_destination(
            original_bridge.clone(),
            ingress.clone(),
            current_destination.clone(),
            replacement_destination.clone(),
        )
        .await,
        Err(RvoipError::InvalidState(
            "mock media stream is not activated"
        ))
    ));

    ingress_stream
        .inject(mk_frame(ingress_stream.id(), 5))
        .await;
    let retained = tokio::time::timeout(Duration::from_secs(2), current_out.recv())
        .await
        .expect("failed replacement disturbed the original bridge")
        .expect("current destination output closed");
    assert_eq!(retained.payload[0], 5);

    replacement_stream.set_writable(true);
    let replacement = orch
        .replace_bridge_destination(
            original_bridge,
            ingress,
            current_destination,
            replacement_destination,
        )
        .await
        .expect("failed preflight must release replacement reservation");
    orch.unbridge_connections(replacement.bridge_id)
        .await
        .expect("remove retried replacement bridge");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacement_endpoint_termination_matrix_compensates_precommit_awaits() {
    #[cfg(not(feature = "test-hooks"))]
    let boundaries = vec![
        ReplacementAwaitBoundary::SourceStreamLookup,
        ReplacementAwaitBoundary::PendingStreamLookup,
    ];
    #[cfg(feature = "test-hooks")]
    let boundaries = vec![
        ReplacementAwaitBoundary::SourceStreamLookup,
        ReplacementAwaitBoundary::PendingStreamLookup,
        ReplacementAwaitBoundary::StreamAvailabilityRetryDelay,
        ReplacementAwaitBoundary::SourceMediaGraphInitLock,
        ReplacementAwaitBoundary::PendingMediaGraphInitLock,
        ReplacementAwaitBoundary::SourceToPendingRouteActivation,
        ReplacementAwaitBoundary::PendingToSourceRouteActivation,
    ];
    let mut cases = 0_usize;
    for boundary in boundaries {
        for endpoint in [
            ReplacementEndpoint::Source,
            ReplacementEndpoint::OldDestination,
            ReplacementEndpoint::PendingDestination,
        ] {
            let fixture = setup_replacement_fault_fixture().await;
            let _ingress_output = fixture.ingress_stream.take_external_out();
            let mut current_output = fixture.current_stream.take_external_out();
            let _replacement_output = fixture.replacement_stream.take_external_out();
            let original_bridge = fixture
                .orchestrator
                .bridge_connections(fixture.ingress.clone(), fixture.current_destination.clone())
                .await
                .unwrap_or_else(|error| match error {
                    RvoipError::AdmissionRejected(reason) => {
                        panic!("initial bridge for termination matrix was rejected: {reason}")
                    }
                    error => panic!("initial bridge for termination matrix: {error:?}"),
                });
            let ingress_graph = fixture
                .orchestrator
                .media_graph_for_connection(fixture.ingress.clone())
                .await
                .expect("source graph");
            let current_graph = fixture
                .orchestrator
                .media_graph_for_connection(fixture.current_destination.clone())
                .await
                .expect("old destination graph");
            let gate = match boundary {
                ReplacementAwaitBoundary::SourceStreamLookup => ReplacementAwaitGate::Stream(
                    fixture
                        .ingress_adapter
                        .gate_next_stream_lookup(fixture.ingress.clone()),
                ),
                ReplacementAwaitBoundary::PendingStreamLookup => ReplacementAwaitGate::Stream(
                    fixture
                        .replacement_adapter
                        .gate_next_stream_lookup(fixture.replacement_destination.clone()),
                ),
                #[cfg(feature = "test-hooks")]
                ReplacementAwaitBoundary::StreamAvailabilityRetryDelay => {
                    fixture
                        .replacement_adapter
                        .return_no_stream_once(fixture.replacement_destination.clone());
                    ReplacementAwaitGate::Core(
                        fixture
                            .orchestrator
                            .install_replacement_preparation_test_gate(
                                ReplacementPreparationBoundary::StreamAvailabilityRetryDelay,
                                Duration::from_secs(5),
                            )
                            .expect("install stream-availability retry gate"),
                    )
                }
                #[cfg(feature = "test-hooks")]
                ReplacementAwaitBoundary::SourceMediaGraphInitLock => ReplacementAwaitGate::Core(
                    fixture
                        .orchestrator
                        .install_replacement_preparation_test_gate(
                            ReplacementPreparationBoundary::SourceMediaGraphInitLock,
                            Duration::from_secs(5),
                        )
                        .expect("install source graph-init gate"),
                ),
                #[cfg(feature = "test-hooks")]
                ReplacementAwaitBoundary::PendingMediaGraphInitLock => ReplacementAwaitGate::Core(
                    fixture
                        .orchestrator
                        .install_replacement_preparation_test_gate(
                            ReplacementPreparationBoundary::PendingMediaGraphInitLock,
                            Duration::from_secs(5),
                        )
                        .expect("install pending graph-init gate"),
                ),
                #[cfg(feature = "test-hooks")]
                ReplacementAwaitBoundary::SourceToPendingRouteActivation => {
                    ReplacementAwaitGate::Core(
                        fixture
                            .orchestrator
                            .install_replacement_preparation_test_gate(
                                ReplacementPreparationBoundary::SourceToPendingRouteActivation,
                                Duration::from_secs(5),
                            )
                            .expect("install source-to-pending route gate"),
                    )
                }
                #[cfg(feature = "test-hooks")]
                ReplacementAwaitBoundary::PendingToSourceRouteActivation => {
                    ReplacementAwaitGate::Core(
                        fixture
                            .orchestrator
                            .install_replacement_preparation_test_gate(
                                ReplacementPreparationBoundary::PendingToSourceRouteActivation,
                                Duration::from_secs(5),
                            )
                            .expect("install pending-to-source route gate"),
                    )
                }
            };
            let replacement = {
                let orchestrator = Arc::clone(&fixture.orchestrator);
                let ingress = fixture.ingress.clone();
                let old = fixture.current_destination.clone();
                let pending = fixture.replacement_destination.clone();
                let bridge = original_bridge.clone();
                tokio::spawn(async move {
                    orchestrator
                        .replace_bridge_destination(bridge, ingress, old, pending)
                        .await
                })
            };
            gate.wait_until_blocked().await;

            let ended_connection = fixture.connection_for(endpoint).clone();
            fixture
                .adapter_for(endpoint)
                .announce_end(ended_connection.clone())
                .await;
            wait_for_connection_retirement(&fixture.orchestrator, &ended_connection).await;
            gate.release();

            let result = tokio::time::timeout(Duration::from_secs(2), replacement)
                .await
                .unwrap_or_else(|_| {
                    panic!("replacement hung after {endpoint:?} ended at {boundary:?}")
                })
                .expect("replacement task panicked");
            assert!(
                result.is_err(),
                "replacement committed after {endpoint:?} ended at {boundary:?}"
            );

            match endpoint {
                ReplacementEndpoint::PendingDestination => {
                    wait_for_active_bridge_count(&fixture.orchestrator, 1).await;
                    fixture
                        .ingress_stream
                        .inject(mk_frame(fixture.ingress_stream.id(), 91))
                        .await;
                    let retained =
                        tokio::time::timeout(Duration::from_secs(2), current_output.recv())
                            .await
                            .expect("old destination did not retain media after pending loss")
                            .expect("old destination output closed");
                    assert_eq!(retained.payload[0], 91);
                    wait_for_sink_count(&ingress_graph, 1).await;
                    wait_for_sink_count(&current_graph, 1).await;
                    fixture
                        .orchestrator
                        .unbridge_connections(original_bridge)
                        .await
                        .expect("remove retained original bridge");
                }
                ReplacementEndpoint::Source | ReplacementEndpoint::OldDestination => {
                    wait_for_active_bridge_count(&fixture.orchestrator, 0).await;
                    wait_for_sink_count(&ingress_graph, 0).await;
                    wait_for_sink_count(&current_graph, 0).await;
                    let (surviving_source, surviving_destination) = match endpoint {
                        ReplacementEndpoint::Source => (
                            fixture.current_destination.clone(),
                            fixture.replacement_destination.clone(),
                        ),
                        ReplacementEndpoint::OldDestination => (
                            fixture.ingress.clone(),
                            fixture.replacement_destination.clone(),
                        ),
                        ReplacementEndpoint::PendingDestination => unreachable!(),
                    };
                    let retry = fixture
                        .orchestrator
                        .bridge_connections(surviving_source, surviving_destination)
                        .await
                        .unwrap_or_else(|error| {
                            panic!(
                                "replacement reservation leaked after {endpoint:?} ended at \
                                 {boundary:?}: {error:?}"
                            )
                        });
                    fixture
                        .orchestrator
                        .unbridge_connections(retry)
                        .await
                        .expect("remove reservation-compensation probe bridge");
                    wait_for_active_bridge_count(&fixture.orchestrator, 0).await;
                }
            }
            fixture
                .orchestrator
                .drain_connection_lifecycle_tasks()
                .await;
            assert_eq!(fixture.orchestrator.connection_lifecycle_task_count(), 0);
            cases += 1;
        }
    }
    #[cfg(feature = "test-hooks")]
    assert_eq!(cases, 21);
    #[cfg(not(feature = "test-hooks"))]
    assert_eq!(cases, 6);
    eprintln!(
        "{{\"kind\":\"replacement_endpoint_termination_precommit_await_matrix\",\"cases\":{cases},\"boundaries\":{},\"actors\":3}}",
        cases / 3
    );
}

#[tokio::test]
async fn replacement_second_direction_failure_removes_activated_candidate_route() {
    let fixture = setup_replacement_fault_fixture().await;
    let _ingress_output = fixture.ingress_stream.take_external_out();
    let mut current_output = fixture.current_stream.take_external_out();
    let _replacement_output = fixture.replacement_stream.take_external_out();
    let original_bridge = fixture
        .orchestrator
        .bridge_connections(fixture.ingress.clone(), fixture.current_destination.clone())
        .await
        .expect("initial bridge for media compensation");
    let ingress_graph = fixture
        .orchestrator
        .media_graph_for_connection(fixture.ingress.clone())
        .await
        .expect("source graph");
    let replacement_graph = fixture
        .orchestrator
        .media_graph_for_connection(fixture.replacement_destination.clone())
        .await
        .expect("replacement source graph");

    let mut saturation_routes = Vec::new();
    let mut saturation_receivers = Vec::new();
    loop {
        let (target, receiver) = mpsc::channel(1);
        match replacement_graph.add_sink(fixture.replacement_stream.codec(), target) {
            Ok(route) => {
                saturation_routes.push(route);
                saturation_receivers.push(receiver);
                wait_for_sink_count(&replacement_graph, saturation_routes.len()).await;
            }
            Err(RvoipError::AdmissionRejected("media graph maximum sink count reached")) => break,
            Err(error) => panic!("unexpected media graph saturation error: {error}"),
        }
    }
    let saturated_sink_count = saturation_routes.len();
    assert!(saturated_sink_count > 0);
    wait_for_sink_count(&replacement_graph, saturated_sink_count).await;

    assert!(matches!(
        fixture
            .orchestrator
            .replace_bridge_destination(
                original_bridge.clone(),
                fixture.ingress.clone(),
                fixture.current_destination.clone(),
                fixture.replacement_destination.clone(),
            )
            .await,
        Err(RvoipError::AdmissionRejected(
            "media graph maximum sink count reached"
        ))
    ));
    wait_for_sink_count(&ingress_graph, 1).await;
    wait_for_sink_count(&replacement_graph, saturated_sink_count).await;
    wait_for_active_bridge_count(&fixture.orchestrator, 1).await;

    fixture
        .ingress_stream
        .inject(mk_frame(fixture.ingress_stream.id(), 92))
        .await;
    let retained = tokio::time::timeout(Duration::from_secs(2), current_output.recv())
        .await
        .expect("old destination did not retain media after route compensation")
        .expect("old destination output closed");
    assert_eq!(retained.payload[0], 92);

    for route in saturation_routes {
        replacement_graph
            .remove_sink_and_wait(route)
            .await
            .expect("remove saturation route");
    }
    drop(saturation_receivers);
    fixture
        .orchestrator
        .unbridge_connections(original_bridge)
        .await
        .expect("remove original bridge after compensation test");
    wait_for_sink_count(&ingress_graph, 0).await;
    wait_for_sink_count(&replacement_graph, 0).await;
}

#[tokio::test]
async fn promoted_bridge_survives_exact_old_destination_retirement() {
    let fixture = setup_replacement_fault_fixture().await;
    let _ingress_output = fixture.ingress_stream.take_external_out();
    let _current_output = fixture.current_stream.take_external_out();
    let mut replacement_output = fixture.replacement_stream.take_external_out();
    let original_bridge = fixture
        .orchestrator
        .bridge_connections(fixture.ingress.clone(), fixture.current_destination.clone())
        .await
        .expect("initial bridge for exact retirement");
    let replacement = fixture
        .orchestrator
        .replace_bridge_destination(
            original_bridge,
            fixture.ingress.clone(),
            fixture.current_destination.clone(),
            fixture.replacement_destination.clone(),
        )
        .await
        .expect("promote replacement destination");

    fixture
        .current_adapter
        .announce_end(fixture.current_destination.clone())
        .await;
    wait_for_connection_retirement(&fixture.orchestrator, &fixture.current_destination).await;
    wait_for_active_bridge_count(&fixture.orchestrator, 1).await;
    assert!(fixture
        .orchestrator
        .connection_transport(&fixture.ingress)
        .is_ok());
    assert!(fixture
        .orchestrator
        .connection_transport(&fixture.replacement_destination)
        .is_ok());

    fixture
        .ingress_stream
        .inject(mk_frame(fixture.ingress_stream.id(), 93))
        .await;
    let forwarded = tokio::time::timeout(Duration::from_secs(2), replacement_output.recv())
        .await
        .expect("replacement stopped after exact old retirement")
        .expect("replacement output closed");
    assert_eq!(forwarded.payload[0], 93);

    fixture
        .replacement_adapter
        .announce_end(fixture.replacement_destination.clone())
        .await;
    wait_for_connection_retirement(&fixture.orchestrator, &fixture.replacement_destination).await;
    wait_for_active_bridge_count(&fixture.orchestrator, 0).await;
    assert!(fixture
        .orchestrator
        .connection_transport(&fixture.ingress)
        .is_ok());
    assert!(matches!(
        fixture
            .orchestrator
            .unbridge_connections(replacement.bridge_id)
            .await,
        Err(RvoipError::BridgeNotFound(_))
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn seeded_replacement_glare_keeps_one_generation_and_converges() {
    const BASE_SEED: u64 = 0x5eed_c0de_d15c_a11e;
    const ROUNDS: usize = 64;

    let adapter = MockAdapter::new(Transport::Quic);
    let ingress = ConnectionId::new();
    let ingress_stream = MockMediaStream::new(DEFAULT_TEST_CODEC);
    adapter.register_connection(ingress.clone(), Arc::clone(&ingress_stream));
    let destinations = (0..3).map(|_| ConnectionId::new()).collect::<Vec<_>>();
    let destination_streams = (0..3)
        .map(|_| MockMediaStream::new(DEFAULT_TEST_CODEC))
        .collect::<Vec<_>>();
    for (connection_id, stream) in destinations.iter().zip(&destination_streams) {
        adapter.register_connection(connection_id.clone(), Arc::clone(stream));
    }

    let orchestrator = Orchestrator::new(Config::default());
    orchestrator
        .register(adapter.clone() as Arc<dyn ConnectionAdapter>)
        .expect("register glare adapter");
    let session = SessionId::new();
    adapter.announce(ingress.clone(), session.clone()).await;
    for connection_id in &destinations {
        adapter
            .announce(connection_id.clone(), session.clone())
            .await;
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while std::iter::once(&ingress)
            .chain(destinations.iter())
            .any(|connection_id| orchestrator.connection_transport(connection_id).is_err())
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("glare fixture was not admitted");

    let mut ingress_output = ingress_stream.take_external_out();
    let mut destination_outputs = destination_streams
        .iter()
        .map(|stream| stream.take_external_out())
        .collect::<Vec<_>>();
    let ingress_graph = orchestrator
        .media_graph_for_connection(ingress.clone())
        .await
        .expect("glare ingress graph");
    let mut destination_graphs = Vec::new();
    for connection_id in &destinations {
        destination_graphs.push(
            orchestrator
                .media_graph_for_connection(connection_id.clone())
                .await
                .expect("glare destination graph"),
        );
    }

    let mut current = 0_usize;
    let mut bridge_id = orchestrator
        .bridge_connections(ingress.clone(), destinations[current].clone())
        .await
        .expect("initial glare bridge");
    let sampling = Arc::new(AtomicBool::new(true));
    let max_total_sinks = Arc::new(AtomicUsize::new(2));
    let max_lifecycle_tasks = Arc::new(AtomicUsize::new(
        orchestrator.connection_lifecycle_task_count(),
    ));
    let sampler = {
        let sampling = Arc::clone(&sampling);
        let max_total_sinks = Arc::clone(&max_total_sinks);
        let max_lifecycle_tasks = Arc::clone(&max_lifecycle_tasks);
        let orchestrator = Arc::clone(&orchestrator);
        let ingress_graph = ingress_graph.clone();
        let destination_graphs = destination_graphs.clone();
        tokio::spawn(async move {
            while sampling.load(Ordering::Acquire) {
                let total_sinks = ingress_graph.latest_snapshot().sinks.len()
                    + destination_graphs
                        .iter()
                        .map(|graph| graph.latest_snapshot().sinks.len())
                        .sum::<usize>();
                max_total_sinks.fetch_max(total_sinks, Ordering::AcqRel);
                max_lifecycle_tasks.fetch_max(
                    orchestrator.connection_lifecycle_task_count(),
                    Ordering::AcqRel,
                );
                tokio::task::yield_now().await;
            }
        })
    };

    for round in 0..ROUNDS {
        let seed = BASE_SEED
            .wrapping_add(round as u64)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let candidates = (0..destinations.len())
            .filter(|index| *index != current)
            .collect::<Vec<_>>();
        let barrier = Arc::new(Barrier::new(3));
        let mut attempts = tokio::task::JoinSet::new();
        for (lane, candidate) in candidates.iter().copied().enumerate() {
            let orchestrator = Arc::clone(&orchestrator);
            let barrier = Arc::clone(&barrier);
            let bridge_id = bridge_id.clone();
            let ingress = ingress.clone();
            let old = destinations[current].clone();
            let pending = destinations[candidate].clone();
            let yields = ((seed.rotate_left((lane * 17) as u32) >> 60) & 0x7) as usize;
            attempts.spawn(async move {
                barrier.wait().await;
                for _ in 0..yields {
                    tokio::task::yield_now().await;
                }
                (
                    candidate,
                    orchestrator
                        .replace_bridge_destination(bridge_id, ingress, old, pending)
                        .await,
                )
            });
        }
        barrier.wait().await;

        let mut winner = None;
        let mut rejected = 0;
        while let Some(result) = attempts.join_next().await {
            let (candidate, result) = result.expect("replacement contender task");
            match result {
                Ok(receipt) => {
                    assert!(winner.replace((candidate, receipt)).is_none());
                }
                Err(RvoipError::BridgeNotFound(id)) if id == bridge_id => rejected += 1,
                Err(RvoipError::InvalidState(reason)) => {
                    panic!("seed {seed:#x} produced unexpected invalid state: {reason}")
                }
                Err(RvoipError::AdmissionRejected(reason)) => {
                    panic!("seed {seed:#x} produced unexpected admission rejection: {reason}")
                }
                Err(error) => panic!("seed {seed:#x} produced unexpected glare error: {error}"),
            }
        }
        assert_eq!(rejected, 1, "seed {seed:#x} did not fence one contender");
        let (next, receipt) = winner
            .unwrap_or_else(|| panic!("seed {seed:#x} did not commit exactly one replacement"));
        current = next;
        bridge_id = receipt.bridge_id;
        wait_for_active_bridge_count(&orchestrator, 1).await;
        wait_for_sink_count(&ingress_graph, 1).await;
        for (index, graph) in destination_graphs.iter().enumerate() {
            wait_for_sink_count(graph, usize::from(index == current)).await;
        }

        while ingress_output.try_recv().is_ok() {}
        for output in &mut destination_outputs {
            while output.try_recv().is_ok() {}
        }
        let marker = (round as u8).wrapping_add(1);
        ingress_stream
            .inject(mk_frame(ingress_stream.id(), marker))
            .await;
        let forwarded =
            tokio::time::timeout(Duration::from_secs(2), destination_outputs[current].recv())
                .await
                .unwrap_or_else(|_| panic!("seed {seed:#x} did not forward to its winner"))
                .expect("winning destination output closed");
        assert_eq!(forwarded.payload[0], marker);
        for (index, output) in destination_outputs.iter_mut().enumerate() {
            if index != current {
                assert!(
                    output.try_recv().is_err(),
                    "seed {seed:#x} mixed media into retired destination {index}"
                );
            }
        }
        destination_streams[current]
            .inject(mk_frame(destination_streams[current].id(), marker))
            .await;
        let reverse = tokio::time::timeout(Duration::from_secs(2), ingress_output.recv())
            .await
            .unwrap_or_else(|_| panic!("seed {seed:#x} lost reverse media"))
            .expect("ingress output closed");
        assert_eq!(reverse.payload[0], marker);
    }

    orchestrator
        .unbridge_connections(bridge_id)
        .await
        .expect("remove final glare bridge");
    wait_for_sink_count(&ingress_graph, 0).await;
    for graph in &destination_graphs {
        wait_for_sink_count(graph, 0).await;
    }
    sampling.store(false, Ordering::Release);
    sampler.await.expect("resource sampler task");
    orchestrator.drain_connection_lifecycle_tasks().await;
    assert_eq!(orchestrator.connection_lifecycle_task_count(), 0);
    assert_eq!(active_bridge_count(&orchestrator), 0);
    eprintln!(
        "{{\"kind\":\"seeded_core_bridge_replacement_glare\",\"baseSeed\":\"{BASE_SEED:#x}\",\"rounds\":{ROUNDS},\"resourceHighWater\":{{\"mediaGraphSinks\":{},\"lifecycleTasks\":{}}},\"final\":{{\"activeBridges\":0,\"mediaGraphSinks\":0,\"lifecycleTasks\":0}}}}",
        max_total_sinks.load(Ordering::Acquire),
        max_lifecycle_tasks.load(Ordering::Acquire),
    );
}

/// One leg's simulated RTP identity: it sends as `local`, hears `remote`.
fn leg_feedback(local: u32, remote: u32, nack_sent: u64, pli_received: u64) -> MediaFeedbackStats {
    let mut stats = MediaFeedbackStats::default();
    stats.local_ssrcs = vec![local];
    stats.remote_ssrcs = vec![remote];
    stats.nack_sent = nack_sent;
    stats.pli_received = pli_received;
    stats
}

fn leg_quality(jitter_ms: f32, rtt_ms: f32) -> QualitySnapshot {
    QualitySnapshot {
        jitter_ms,
        packet_loss_pct: 0.5,
        mos: Some(4.2),
        rtt_ms: Some(rtt_ms),
        remote_packet_loss_pct: None,
        remote_jitter_ms: None,
    }
}

/// Bridge a PCMU leg to a leg on `codec_b` and check
/// that quality and feedback are reported per leg: each Connection reads its
/// own SSRCs and counters, nothing from the other leg leaks across, and the
/// transcoded frames carry none of the ingress leg's RTP identity.
async fn per_leg_feedback_across_transcoding_bridge(codec_b: &str) {
    const A_LOCAL: u32 = 0x0a0a_0001;
    const A_REMOTE: u32 = 0x0a0a_0002;
    const B_LOCAL: u32 = 0x0b0b_0001;
    const B_REMOTE: u32 = 0x0b0b_0002;
    let (orch, stream_a, stream_b, conn_a, conn_b) =
        setup_two_connection_orchestrator("PCMU", codec_b).await;

    assert!(
        orch.connection_quality(&conn_a).await.is_none(),
        "an unmeasured leg reads as unknown, not flawless"
    );
    assert!(orch.connection_feedback_stats(&conn_a).await.is_none());
    assert!(orch
        .connection_feedback_stats(&ConnectionId::new())
        .await
        .is_none());

    stream_a.set_measurements(
        leg_quality(3.0, 40.0),
        leg_feedback(A_LOCAL, A_REMOTE, 2, 0),
    );
    stream_b.set_measurements(
        leg_quality(9.0, 120.0),
        leg_feedback(B_LOCAL, B_REMOTE, 0, 5),
    );

    let mut b_out = stream_b.take_external_out();
    let bridge = orch
        .bridge_connections(conn_a.clone(), conn_b.clone())
        .await
        .expect("transcoding bridge");
    for value in 0u8..3 {
        stream_a.inject(caller_pcmu(stream_a.id(), value)).await;
    }
    let egress = tokio::time::timeout(Duration::from_secs(2), b_out.recv())
        .await
        .expect("transcoded frame timed out")
        .expect("egress closed");
    assert_ne!(
        egress.payload_type,
        Some(0),
        "the ingress leg's PCMU payload type must not reach the {codec_b} leg"
    );

    let quality_a = orch
        .connection_quality(&conn_a)
        .await
        .expect("leg A quality");
    let quality_b = orch
        .connection_quality(&conn_b)
        .await
        .expect("leg B quality");
    assert_eq!((quality_a.jitter_ms, quality_a.rtt_ms), (3.0, Some(40.0)));
    assert_eq!((quality_b.jitter_ms, quality_b.rtt_ms), (9.0, Some(120.0)));

    let a = orch
        .connection_feedback_stats(&conn_a)
        .await
        .expect("leg A feedback");
    let b = orch
        .connection_feedback_stats(&conn_b)
        .await
        .expect("leg B feedback");
    assert_eq!(a, leg_feedback(A_LOCAL, A_REMOTE, 2, 0));
    assert_eq!(b, leg_feedback(B_LOCAL, B_REMOTE, 0, 5));
    for ssrc in a.local_ssrcs.iter().chain(&a.remote_ssrcs) {
        assert!(
            !b.local_ssrcs.contains(ssrc) && !b.remote_ssrcs.contains(ssrc),
            "ingress SSRC {ssrc:#x} leaked into the egress leg"
        );
    }

    orch.unbridge_connections(bridge)
        .await
        .expect("remove transcoding bridge");
}

#[tokio::test]
async fn feedback_and_quality_stay_per_leg_across_a_g711_transcoding_bridge() {
    per_leg_feedback_across_transcoding_bridge("PCMA").await;
}

#[cfg(feature = "opus")]
#[tokio::test]
async fn feedback_and_quality_stay_per_leg_across_a_pcmu_opus_bridge() {
    per_leg_feedback_across_transcoding_bridge("opus").await;
}

async fn wait_for_keyframe_requests(
    stream: &MockMediaStream,
    count: usize,
) -> Vec<KeyframeRequest> {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let requests = stream.keyframes_requested();
            if requests.len() >= count {
                return requests;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("expected {count} keyframe requests"))
}

/// A keyframe request from the egress leg's peer is not answered by the
/// bridge: it becomes one new, rate-limited request on the ingress leg, and
/// only while the bridge is up.
#[tokio::test]
async fn transcoding_bridge_forwards_keyframe_requests_rate_limited() {
    let (orch, stream_a, stream_b, conn_a, conn_b) =
        setup_two_connection_orchestrator("PCMU", "PCMA").await;
    let bridge = orch
        .bridge_connections(conn_a, conn_b)
        .await
        .expect("transcoding bridge");

    // A burst from B's peer about media B sends (which A's sender produces)
    // collapses into one request on A; nothing is asked of B itself.
    stream_b.peer_requests_keyframe(KeyframeRequest::Pli);
    stream_b.peer_requests_keyframe(KeyframeRequest::Pli);
    stream_b.peer_requests_keyframe(KeyframeRequest::Fir);
    assert_eq!(
        wait_for_keyframe_requests(&stream_a, 1).await,
        vec![KeyframeRequest::Pli]
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(stream_a.keyframes_requested().len(), 1, "burst suppressed");
    assert!(
        stream_b.keyframes_requested().is_empty(),
        "never answered on the requesting leg"
    );

    // After the interval a new request goes through, in the other direction too.
    tokio::time::sleep(rvoip_core::bridge::keyframe_relay::DEFAULT_KEYFRAME_REQUEST_INTERVAL).await;
    stream_b.peer_requests_keyframe(KeyframeRequest::Fir);
    stream_a.peer_requests_keyframe(KeyframeRequest::Pli);
    assert_eq!(
        wait_for_keyframe_requests(&stream_a, 2).await,
        vec![KeyframeRequest::Pli, KeyframeRequest::Fir]
    );
    assert_eq!(
        wait_for_keyframe_requests(&stream_b, 1).await,
        vec![KeyframeRequest::Pli]
    );

    orch.unbridge_connections(bridge).await.expect("unbridge");
    tokio::time::sleep(rvoip_core::bridge::keyframe_relay::DEFAULT_KEYFRAME_REQUEST_INTERVAL).await;
    stream_b.peer_requests_keyframe(KeyframeRequest::Pli);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        stream_a.keyframes_requested().len(),
        2,
        "no forwarding after unbridge"
    );
}

/// A one-way bridge forwards only for the direction that carries media.
#[tokio::test]
async fn one_way_bridge_forwards_keyframe_requests_only_for_its_direction() {
    let (orch, stream_a, stream_b, conn_a, conn_b) =
        setup_two_connection_orchestrator("PCMU", "PCMA").await;
    let _bridge = orch
        .bridge_connections_directional(
            conn_a,
            conn_b,
            DirectionalMediaBridgePlan::new(true, false).expect("A-to-B plan"),
        )
        .await
        .expect("one-way bridge");
    // A sends nothing it received from B, so A's peer asking is not B's concern.
    stream_a.peer_requests_keyframe(KeyframeRequest::Pli);
    stream_b.peer_requests_keyframe(KeyframeRequest::Pli);
    assert_eq!(
        wait_for_keyframe_requests(&stream_a, 1).await,
        vec![KeyframeRequest::Pli]
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(stream_b.keyframes_requested().is_empty());
}

#[cfg(feature = "opus")]
#[tokio::test]
async fn native_codec_bundle_bridges_opus_frames() {
    let (orch, stream_a, stream_b, conn_a, conn_b) =
        setup_two_connection_orchestrator("opus", "opus").await;
    let mut output = stream_b.take_external_out();
    let bridge = orch
        .bridge_connections(conn_a, conn_b)
        .await
        .expect("Opus bridge with native codec feature");

    stream_a.inject(mk_frame(stream_a.id(), 42)).await;
    let frame = tokio::time::timeout(Duration::from_secs(2), output.recv())
        .await
        .expect("Opus bridge timed out")
        .expect("Opus bridge output closed");
    assert_eq!(frame.payload[0], 42);

    orch.unbridge_connections(bridge)
        .await
        .expect("remove Opus bridge");
}

#[tokio::test]
async fn data_messages_preserve_all_fields_and_route_to_only_the_exact_connection() {
    let (orch, _stream_a, _stream_b, conn_a, conn_b, adapter) =
        setup_two_connection_orchestrator_with_adapter(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC)
            .await;
    let mut events = orch.subscribe_events();
    let text = DataMessage {
        label: "customer.control/text-v7".to_string(),
        content_type: "text/plain".to_string(),
        bytes: Bytes::from_static("hello, data channel".as_bytes()),
        reliability: DataReliability::MaxLifetime {
            ordered: false,
            milliseconds: 1_500,
        },
        message_id: MessageId::from_string("message-text-exact-target"),
    };
    let binary = DataMessage {
        label: "opaque.binary/custom".to_string(),
        content_type: "application/octet-stream".to_string(),
        bytes: Bytes::from_static(&[0, 0xff, 1, 2, 0x80, 42]),
        reliability: DataReliability::MaxRetransmits {
            ordered: true,
            count: 7,
        },
        message_id: MessageId::from_string("message-binary-exact-target"),
    };

    adapter
        .events_tx
        .send(AdapterEvent::DataMessage {
            connection_id: conn_a.clone(),
            message: text.clone(),
        })
        .await
        .expect("inbound text data message");
    adapter
        .events_tx
        .send(AdapterEvent::DataMessage {
            connection_id: conn_b.clone(),
            message: binary.clone(),
        })
        .await
        .expect("inbound binary data message");

    let mut received = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), async {
        while received.len() < 2 {
            match events.recv().await {
                Ok(Event::DataMessageReceived {
                    connection_id,
                    message,
                    ..
                }) => received.push((connection_id, message)),
                Ok(_) => {}
                Err(error) => panic!("event bus closed: {error}"),
            }
        }
    })
    .await
    .expect("inbound data messages were not normalized");
    assert!(received.contains(&(conn_a.clone(), text.clone())));
    assert!(received.contains(&(conn_b.clone(), binary.clone())));

    orch.send_data_message_to_connection(conn_b.clone(), text.clone())
        .await
        .expect("outbound text message");
    orch.send_data_message(conn_a.clone(), binary.clone())
        .await
        .expect("outbound binary message through compatibility wrapper");
    assert_eq!(
        adapter.sent_data_messages(),
        vec![(conn_b, text), (conn_a, binary)],
        "the Orchestrator must neither rewrite data metadata nor fan it to a peer connection"
    );

    let unknown = ConnectionId::new();
    assert!(matches!(
        orch.send_data_message(
            unknown.clone(),
            DataMessage::reliable("unknown-target", "text/plain", "ignored"),
        )
        .await,
        Err(RvoipError::ConnectionNotFound(id)) if id == unknown
    ));
    assert_eq!(adapter.sent_data_messages().len(), 2);
}

#[tokio::test]
async fn legacy_bridge_passes_arbitrary_data_labels_in_both_exact_directions() {
    let (orch, stream_a, stream_b, conn_a, conn_b, adapter) =
        setup_two_connection_orchestrator_with_adapter(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC)
            .await;
    let bridge = orch
        .bridge_connections(conn_a.clone(), conn_b.clone())
        .await
        .expect("legacy bridge");
    let from_a = DataMessage {
        label: "arbitrary.customer/text-v9".to_string(),
        content_type: "text/plain".to_string(),
        bytes: Bytes::from_static(b"left-to-right"),
        reliability: DataReliability::ReliableUnordered,
        message_id: MessageId::from_string("legacy-a-to-b"),
    };
    let from_b = DataMessage {
        label: "opaque.vendor/binary".to_string(),
        content_type: "application/octet-stream".to_string(),
        bytes: Bytes::from_static(&[0, 0xff, 7]),
        reliability: DataReliability::MaxRetransmits {
            ordered: false,
            count: 3,
        },
        message_id: MessageId::from_string("legacy-b-to-a"),
    };

    adapter
        .events_tx
        .send(AdapterEvent::DataMessage {
            connection_id: conn_a.clone(),
            message: from_a.clone(),
        })
        .await
        .expect("A inbound data");
    adapter
        .events_tx
        .send(AdapterEvent::DataMessage {
            connection_id: conn_b.clone(),
            message: from_b.clone(),
        })
        .await
        .expect("B inbound data");
    wait_for_data_message_count(&adapter, 2).await;

    let sent = adapter.sent_data_messages();
    assert!(sent.contains(&(conn_b, from_a)));
    assert!(sent.contains(&(conn_a, from_b)));
    assert_eq!(stream_a.source_acquisitions(), 1);
    assert_eq!(stream_b.source_acquisitions(), 1);
    orch.unbridge_connections(bridge)
        .await
        .expect("remove legacy bridge");
}

#[tokio::test]
async fn bridge_policy_gets_exact_direction_and_can_drop_transform_or_fail_validation() {
    let (orch, _stream_a, _stream_b, conn_a, conn_b, adapter) =
        setup_two_connection_orchestrator_with_adapter(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC)
            .await;
    let policy = Arc::new(SelectiveDataPolicy::default());
    let bridge = orch
        .bridge_connections_with_data_policy(conn_a.clone(), conn_b.clone(), policy.clone())
        .await
        .expect("policy bridge");
    let drop_message = DataMessage::reliable("policy.drop", "text/plain", "drop me");
    let transform_message = DataMessage::reliable(
        "policy.transform",
        "text/plain",
        Bytes::from_static(&[0, 1, 2]),
    );
    let invalid_message =
        DataMessage::reliable("policy.invalid-transform", "text/plain", "invalid");
    for (connection_id, message) in [
        (conn_a.clone(), drop_message),
        (conn_b.clone(), transform_message.clone()),
        (conn_a.clone(), invalid_message),
    ] {
        adapter
            .events_tx
            .send(AdapterEvent::DataMessage {
                connection_id,
                message,
            })
            .await
            .expect("inbound policy data");
    }
    wait_for_policy_count(&policy, 3).await;
    wait_for_data_message_count(&adapter, 1).await;
    tokio::time::sleep(Duration::from_millis(25)).await;

    let mut transformed = transform_message;
    transformed.label = "policy.transformed".to_string();
    transformed.content_type = "application/octet-stream".to_string();
    assert_eq!(
        adapter.sent_data_messages(),
        vec![(conn_a.clone(), transformed)]
    );
    let seen = policy.seen();
    assert!(seen.contains(&(conn_a.clone(), conn_b.clone(), "policy.drop".to_string())));
    assert!(seen.contains(&(
        conn_b.clone(),
        conn_a.clone(),
        "policy.transform".to_string()
    )));
    assert!(seen.contains(&(conn_a, conn_b, "policy.invalid-transform".to_string())));
    orch.unbridge_connections(bridge)
        .await
        .expect("remove policy bridge");
}

#[tokio::test]
async fn slow_data_direction_is_bounded_does_not_stall_peer_and_unbridge_aborts_workers() {
    let (orch, stream_a, stream_b, conn_a, conn_b, adapter) =
        setup_two_connection_orchestrator_with_adapter(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC)
            .await;
    let gate = adapter.gate_data_send(conn_b.clone());
    let bridge = orch
        .bridge_connections(conn_a.clone(), conn_b.clone())
        .await
        .expect("bridge");

    let entered = gate.entered.notified();
    tokio::pin!(entered);
    adapter
        .events_tx
        .send(AdapterEvent::DataMessage {
            connection_id: conn_a.clone(),
            message: DataMessage::reliable("blocked", "text/plain", "first"),
        })
        .await
        .expect("first blocked message");
    tokio::time::timeout(Duration::from_secs(2), &mut entered)
        .await
        .expect("target data send did not enter gate");

    let offered = DEFAULT_BRIDGED_DATA_MESSAGE_QUEUE_CAPACITY * 4;
    tokio::time::timeout(Duration::from_secs(2), async {
        for index in 0..offered {
            adapter
                .events_tx
                .send(AdapterEvent::DataMessage {
                    connection_id: conn_a.clone(),
                    message: DataMessage {
                        label: "blocked".to_string(),
                        content_type: "application/octet-stream".to_string(),
                        bytes: Bytes::from(vec![index as u8]),
                        reliability: DataReliability::ReliableOrdered,
                        message_id: MessageId::from_string(format!("blocked-{index}")),
                    },
                })
                .await
                .expect("bounded offer");
        }
    })
    .await
    .expect("a blocked target must not backpressure adapter-event ingest");

    let reverse = DataMessage::reliable("reverse", "text/plain", "still live");
    adapter
        .events_tx
        .send(AdapterEvent::DataMessage {
            connection_id: conn_b.clone(),
            message: reverse.clone(),
        })
        .await
        .expect("reverse message");
    wait_for_data_message_count(&adapter, 1).await;
    assert_eq!(adapter.sent_data_messages(), vec![(conn_a, reverse)]);
    assert_eq!(stream_a.source_acquisitions(), 1);
    assert_eq!(stream_b.source_acquisitions(), 1);

    tokio::time::timeout(Duration::from_secs(2), orch.unbridge_connections(bridge))
        .await
        .expect("unbridge must abort and join blocked directional workers")
        .expect("unbridge");
    gate.release();
}

#[tokio::test]
async fn policy_panic_tears_down_only_its_bridge_without_unwinding_or_reacquiring_media() {
    let (orch, stream_a, stream_b, conn_a, conn_b, adapter) =
        setup_two_connection_orchestrator_with_adapter(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC)
            .await;
    let mut events = orch.subscribe_events();
    let policy = Arc::new(SelectiveDataPolicy::default());
    let first = orch
        .bridge_connections_with_data_policy(conn_a.clone(), conn_b.clone(), policy)
        .await
        .expect("policy bridge");
    adapter
        .events_tx
        .send(AdapterEvent::DataMessage {
            connection_id: conn_a.clone(),
            message: DataMessage::reliable("policy.panic", "text/plain", "secret body"),
        })
        .await
        .expect("panic trigger");

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if matches!(
                events.recv().await,
                Ok(Event::ConnectionsUnbridged { bridge_id, .. }) if bridge_id == first
            ) {
                return;
            }
        }
    })
    .await
    .expect("policy panic did not converge bridge teardown");

    let replacement = orch
        .bridge_connections(conn_a, conn_b)
        .await
        .expect("panic teardown must release exact bridge ownership");
    assert_eq!(stream_a.source_acquisitions(), 1);
    assert_eq!(stream_b.source_acquisitions(), 1);
    orch.unbridge_connections(replacement)
        .await
        .expect("remove replacement bridge");
}

#[tokio::test]
async fn bridge_propagates_typed_unwritable_sink_before_consuming_sources() {
    let (orch, stream_a, stream_b, conn_a, conn_b) =
        setup_two_connection_orchestrator(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC).await;
    stream_b.set_writable(false);

    let error = orch
        .bridge_connections(conn_a.clone(), conn_b.clone())
        .await
        .expect_err("dormant sink must reject bridge setup");
    assert!(matches!(
        error,
        RvoipError::InvalidState("mock media stream is not activated")
    ));
    assert!(
        stream_a.in_rx.lock().unwrap().is_some(),
        "source A receiver must remain available after preflight rejection"
    );
    assert!(
        stream_b.in_rx.lock().unwrap().is_some(),
        "source B receiver must remain available after preflight rejection"
    );

    stream_b.set_writable(true);
    let bridge = orch
        .bridge_connections(conn_a, conn_b)
        .await
        .expect("failed preflight must release bridge admission");
    orch.unbridge_connections(bridge)
        .await
        .expect("remove replacement bridge");
}

#[tokio::test]
async fn directional_bridge_consumes_only_enabled_sources_and_routes_each_half_independently() {
    let (orch, stream_a, stream_b, conn_a, conn_b) =
        setup_two_connection_orchestrator(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC).await;
    let mut a_out = stream_a.take_external_out();
    let mut b_out = stream_b.take_external_out();
    let bridge = orch
        .bridge_connections_directional(
            conn_a,
            conn_b,
            DirectionalMediaBridgePlan::new(true, false).unwrap(),
        )
        .await
        .expect("A-to-B bridge");

    assert_eq!(stream_a.source_acquisitions(), 1);
    assert_eq!(
        stream_b.source_acquisitions(),
        0,
        "disabled B source must remain available"
    );
    assert!(stream_b.in_rx.lock().unwrap().is_some());

    stream_a.inject(mk_frame(stream_a.id(), 41)).await;
    let delivered = tokio::time::timeout(Duration::from_secs(2), b_out.recv())
        .await
        .expect("A-to-B delivery timed out")
        .expect("B output closed");
    assert_eq!(delivered.payload[0], 41);

    stream_b.inject(mk_frame(stream_b.id(), 42)).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), a_out.recv())
            .await
            .is_err(),
        "disabled B-to-A direction delivered media"
    );
    orch.unbridge_connections(bridge)
        .await
        .expect("unbridge A-to-B");

    let (orch, stream_a, stream_b, conn_a, conn_b) =
        setup_two_connection_orchestrator(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC).await;
    let mut a_out = stream_a.take_external_out();
    let mut b_out = stream_b.take_external_out();
    let bridge = orch
        .bridge_connections_directional(
            conn_a,
            conn_b,
            DirectionalMediaBridgePlan::new(false, true).unwrap(),
        )
        .await
        .expect("B-to-A bridge");

    assert_eq!(stream_a.source_acquisitions(), 0);
    assert_eq!(stream_b.source_acquisitions(), 1);
    assert!(stream_a.in_rx.lock().unwrap().is_some());

    stream_b.inject(mk_frame(stream_b.id(), 43)).await;
    let delivered = tokio::time::timeout(Duration::from_secs(2), a_out.recv())
        .await
        .expect("B-to-A delivery timed out")
        .expect("A output closed");
    assert_eq!(delivered.payload[0], 43);

    stream_a.inject(mk_frame(stream_a.id(), 44)).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), b_out.recv())
            .await
            .is_err(),
        "disabled A-to-B direction delivered media"
    );
    orch.unbridge_connections(bridge)
        .await
        .expect("unbridge B-to-A");
}

#[tokio::test]
async fn amazon_connect_cross_transport_bridge_survives_startup_backpressure() {
    const STARTUP_FRAMES: usize = 75;
    let (orchestrator, sip_stream, connect_stream, sip_connection, connect_connection) =
        setup_amazon_connect_bridge_orchestrator().await;
    let mut connect_output = connect_stream.take_external_out();
    let bridge = orchestrator
        .bridge_connections_directional(
            sip_connection.clone(),
            connect_connection,
            DirectionalMediaBridgePlan::new(true, false).unwrap(),
        )
        .await
        .expect("SIP-to-Connect directional bridge");
    let graph = orchestrator
        .media_graph_for_connection(sip_connection)
        .await
        .expect("SIP source graph");

    for value in 0..STARTUP_FRAMES {
        sip_stream
            .inject(mk_frame(sip_stream.id(), value as u8))
            .await;
    }
    let snapshot = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let snapshot = graph.snapshot().await;
            if snapshot.source_frames >= STARTUP_FRAMES as u64 {
                return snapshot;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("graph consumes startup burst");
    assert_eq!(snapshot.evictions, 0);
    assert_eq!(snapshot.sinks.len(), 1);
    assert!(snapshot.dropped_frames > 0);

    connect_output.recv().await.expect("release startup stall");
    sip_stream.inject(mk_frame(sip_stream.id(), 255)).await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(frame) = connect_output.recv().await {
            if frame.payload[0] == 255 {
                return;
            }
        }
        panic!("Connect output closed after startup stall");
    })
    .await
    .expect("post-stall media reaches Connect");

    orchestrator
        .unbridge_connections(bridge)
        .await
        .expect("remove Connect bridge");
}

#[tokio::test]
async fn directional_bridge_validates_required_sink_before_any_source_acquisition() {
    assert!(matches!(
        DirectionalMediaBridgePlan::new(false, false),
        Err(RvoipError::AdmissionRejected(
            "media bridge must enable at least one direction"
        ))
    ));

    let (orch, stream_a, stream_b, conn_a, conn_b) =
        setup_two_connection_orchestrator(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC).await;
    // A is not a target in an A-to-B plan, so its dormant output must not
    // reject the plan. B is required and must fail before A is consumed.
    stream_a.set_writable(false);
    stream_b.set_writable(false);
    let plan = DirectionalMediaBridgePlan::new(true, false).unwrap();
    assert!(matches!(
        orch.bridge_connections_directional(conn_a.clone(), conn_b.clone(), plan)
            .await,
        Err(RvoipError::InvalidState(
            "mock media stream is not activated"
        ))
    ));
    assert_eq!(stream_a.source_acquisitions(), 0);
    assert_eq!(stream_b.source_acquisitions(), 0);
    assert!(stream_a.in_rx.lock().unwrap().is_some());
    assert!(stream_b.in_rx.lock().unwrap().is_some());

    stream_b.set_writable(true);
    let bridge = orch
        .bridge_connections_directional(conn_a, conn_b, plan)
        .await
        .expect("disabled A target must not be preflighted");
    assert_eq!(stream_a.source_acquisitions(), 1);
    assert_eq!(stream_b.source_acquisitions(), 0);
    orch.unbridge_connections(bridge)
        .await
        .expect("remove directional bridge");
}

#[tokio::test]
async fn one_way_bridge_renegotiation_updates_the_enabled_graph_route() {
    let (orch, _stream_a, _stream_b, conn_a, conn_b, adapter) =
        setup_two_connection_orchestrator_with_adapter("PCMU", "PCMA").await;
    orch.bridge_connections_directional(
        conn_a.clone(),
        conn_b,
        DirectionalMediaBridgePlan::new(true, false).expect("one-way plan"),
    )
    .await
    .expect("directional bridge");
    let graph = orch
        .media_graph_for_connection(conn_a.clone())
        .await
        .expect("source graph");
    adapter.set_renegotiated_audio(CodecInfo {
        name: "PCMA".into(),
        clock_rate_hz: 8_000,
        channels: 1,
        fmtp: None,
        payload_type: None,
    });

    orch.renegotiate_media(conn_a, CapabilityDescriptor::default())
        .await
        .expect("one-way graph swap");
    let snapshot = graph.snapshot().await;
    assert_eq!(snapshot.source_payload_type, 8);
    assert_eq!(snapshot.sinks.len(), 1);
    assert_eq!(snapshot.sinks[0].target_payload_type, 8);
}

#[tokio::test]
async fn bridge_renegotiation_uses_the_transports_negotiated_dynamic_payload_type() {
    let (orch, _stream_a, _stream_b, conn_a, conn_b, adapter) =
        setup_two_connection_orchestrator_with_adapter("PCMU", "PCMU").await;
    orch.bridge_connections_directional(
        conn_a.clone(),
        conn_b,
        DirectionalMediaBridgePlan::new(true, false).expect("one-way plan"),
    )
    .await
    .expect("directional bridge");
    let graph = orch
        .media_graph_for_connection(conn_a.clone())
        .await
        .expect("source graph");
    adapter.set_renegotiated_audio(CodecInfo {
        name: "PCMA".into(),
        clock_rate_hz: 8_000,
        channels: 1,
        fmtp: None,
        payload_type: Some(96),
    });

    orch.renegotiate_media(conn_a, CapabilityDescriptor::default())
        .await
        .expect("dynamic payload graph swap");
    let snapshot = graph.snapshot().await;
    assert_eq!(
        snapshot.source_payload_type, 96,
        "the negotiated dynamic PT must win over PCMA's static payload type 8"
    );
    assert_eq!(snapshot.sinks[0].target_payload_type, 0);
}

#[tokio::test]
async fn one_way_bridge_renegotiation_rejects_an_unsupported_codec() {
    let (orch, _stream_a, _stream_b, conn_a, conn_b, adapter) =
        setup_two_connection_orchestrator_with_adapter("PCMU", "PCMA").await;
    orch.bridge_connections_directional(
        conn_a.clone(),
        conn_b,
        DirectionalMediaBridgePlan::new(true, false).expect("one-way plan"),
    )
    .await
    .expect("directional bridge");
    adapter.set_renegotiated_audio(CodecInfo {
        name: "unsupported-test-codec".into(),
        clock_rate_hz: 16_000,
        channels: 1,
        fmtp: None,
        payload_type: None,
    });

    assert!(matches!(
        orch.renegotiate_media(conn_a, CapabilityDescriptor::default())
            .await,
        Err(RvoipError::UnsupportedCodec(codec)) if codec == "unsupported-test-codec"
    ));
}

#[tokio::test]
async fn bridge_rejects_an_already_closed_target_before_consuming_sources() {
    let (orch, stream_a, stream_b, conn_a, conn_b) =
        setup_two_connection_orchestrator(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC).await;
    drop(stream_b.take_external_out());

    assert!(matches!(
        orch.bridge_connections(conn_a, conn_b).await,
        Err(RvoipError::InvalidState(
            "bridge media target is already closed"
        ))
    ));
    assert!(stream_a.in_rx.lock().unwrap().is_some());
    assert!(stream_b.in_rx.lock().unwrap().is_some());
    assert_eq!(stream_a.source_acquisitions(), 0);
    assert_eq!(stream_b.source_acquisitions(), 0);
}

#[tokio::test]
async fn unavailable_second_source_rolls_back_first_receiver_reservation() {
    let (orch, stream_a, stream_b, conn_a, conn_b) =
        setup_two_connection_orchestrator(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC).await;
    let (first_stream, unavailable_stream) = if conn_a < conn_b {
        (&stream_a, &stream_b)
    } else {
        (&stream_b, &stream_a)
    };
    let _unavailable_receiver = unavailable_stream
        .try_frames_in()
        .expect("pre-acquire the stable-order second receiver");

    assert!(matches!(
        orch.bridge_connections(conn_a, conn_b).await,
        Err(RvoipError::InvalidState(
            "mock media source receiver was already acquired"
        ))
    ));
    assert_eq!(
        first_stream.source_acquisitions(),
        0,
        "a rolled-back reservation is not a destructive acquisition"
    );
    assert!(
        first_stream.in_rx.lock().unwrap().is_some(),
        "the first receiver must be restored when the second reservation fails"
    );

    first_stream.inject(mk_frame(first_stream.id(), 73)).await;
    let mut restored = first_stream
        .try_frames_in()
        .expect("restored receiver remains usable");
    let frame = tokio::time::timeout(Duration::from_secs(2), restored.recv())
        .await
        .expect("restored receiver timed out")
        .expect("restored receiver closed");
    assert_eq!(frame.payload[0], 73);
}

#[tokio::test]
async fn ai_cancels_synthesized_playback_when_media_output_is_not_writable() {
    let (orch, stream, _other, conn, _other_conn) =
        setup_two_connection_orchestrator(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC).await;
    stream.set_writable(false);
    let cancellations = Arc::new(AtomicUsize::new(0));
    orch.register_asr_provider("cancel-output", Arc::new(OneResultAsrProvider));
    orch.register_tts_provider(
        "cancel-output",
        Arc::new(CountingTtsProvider {
            cancellations: Arc::clone(&cancellations),
        }),
    );
    orch.register_dialog_provider("cancel-output", Arc::new(SayDialog));

    let attachment = orch
        .attach_ai(conn, AiAttachOptions::new("cancel-output"))
        .await
        .expect("AI attachment");
    wait_for_cancellations(&cancellations, 1).await;
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(cancellations.load(Ordering::Acquire), 1);
    orch.detach(AttachmentRef::Ai(attachment))
        .await
        .expect("detach AI");
}

#[tokio::test]
async fn ai_cancels_synthesized_playback_when_media_output_closes() {
    let (orch, stream, _other, conn, _other_conn) =
        setup_two_connection_orchestrator(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC).await;
    drop(stream.take_external_out());
    let cancellations = Arc::new(AtomicUsize::new(0));
    orch.register_asr_provider("cancel-closed", Arc::new(OneResultAsrProvider));
    orch.register_tts_provider(
        "cancel-closed",
        Arc::new(CountingTtsProvider {
            cancellations: Arc::clone(&cancellations),
        }),
    );
    orch.register_dialog_provider("cancel-closed", Arc::new(SayDialog));

    let attachment = orch
        .attach_ai(conn, AiAttachOptions::new("cancel-closed"))
        .await
        .expect("AI attachment");
    wait_for_cancellations(&cancellations, 1).await;
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(cancellations.load(Ordering::Acquire), 1);
    orch.detach(AttachmentRef::Ai(attachment))
        .await
        .expect("detach AI");
}

#[tokio::test]
async fn ai_detach_cancels_in_flight_synthesized_playback() {
    let (orch, stream, _other, conn, _other_conn) =
        setup_two_connection_orchestrator(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC).await;
    let mut output = stream.take_external_out();
    let cancellations = Arc::new(AtomicUsize::new(0));
    orch.register_asr_provider("cancel-detach", Arc::new(OneResultAsrProvider));
    orch.register_tts_provider(
        "cancel-detach",
        Arc::new(CountingTtsProvider {
            cancellations: Arc::clone(&cancellations),
        }),
    );
    orch.register_dialog_provider("cancel-detach", Arc::new(SayDialog));

    let attachment = orch
        .attach_ai(conn, AiAttachOptions::new("cancel-detach"))
        .await
        .expect("AI attachment");
    tokio::time::timeout(Duration::from_secs(2), output.recv())
        .await
        .expect("playback frame deadline")
        .expect("playback output closed");
    orch.detach(AttachmentRef::Ai(attachment))
        .await
        .expect("detach AI");
    wait_for_cancellations(&cancellations, 1).await;
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(cancellations.load(Ordering::Acquire), 1);
}

#[tokio::test]
async fn bridge_self_returns_error() {
    let (orch, _a, _b, conn_a, _) =
        setup_two_connection_orchestrator(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC).await;
    let err = orch
        .bridge_connections(conn_a.clone(), conn_a.clone())
        .await
        .unwrap_err();
    matches!(err, RvoipError::AdmissionRejected(_));
}

#[tokio::test]
async fn bridge_connection_not_found_returns_error() {
    let (orch, _a, _b, conn_a, _) =
        setup_two_connection_orchestrator(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC).await;
    let unknown = ConnectionId::new();
    let err = orch
        .bridge_connections(conn_a, unknown.clone())
        .await
        .unwrap_err();
    matches!(err, RvoipError::ConnectionNotFound(_));
}

#[tokio::test]
async fn bridge_already_bridged_returns_error() {
    let (orch, _a, _b, conn_a, conn_b) =
        setup_two_connection_orchestrator(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC).await;
    orch.bridge_connections(conn_a.clone(), conn_b.clone())
        .await
        .expect("first bridge");
    let err = orch
        .bridge_connections(conn_a.clone(), conn_b.clone())
        .await
        .unwrap_err();
    matches!(err, RvoipError::AdmissionRejected(_));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_bridge_attempts_reserve_both_connections_atomically() {
    let (orch, _a, _b, conn_a, conn_b) =
        setup_two_connection_orchestrator(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC).await;
    let barrier = Arc::new(Barrier::new(33));
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..32 {
        let orch = Arc::clone(&orch);
        let conn_a = conn_a.clone();
        let conn_b = conn_b.clone();
        let barrier = Arc::clone(&barrier);
        tasks.spawn(async move {
            barrier.wait().await;
            orch.bridge_connections(conn_a, conn_b).await
        });
    }
    barrier.wait().await;

    let mut successes = Vec::new();
    let mut rejected = 0;
    while let Some(result) = tasks.join_next().await {
        match result.expect("bridge task") {
            Ok(bridge_id) => successes.push(bridge_id),
            Err(RvoipError::AdmissionRejected("connection already bridged")) => rejected += 1,
            Err(error) => panic!("unexpected bridge result: {error}"),
        }
    }
    assert_eq!(successes.len(), 1);
    assert_eq!(rejected, 31);

    let a_graph = orch
        .media_graph_for_connection(conn_a)
        .await
        .expect("A graph");
    let b_graph = orch
        .media_graph_for_connection(conn_b)
        .await
        .expect("B graph");
    assert_eq!(a_graph.snapshot().await.sinks.len(), 1);
    assert_eq!(b_graph.snapshot().await.sinks.len(), 1);
    orch.unbridge_connections(successes.pop().unwrap())
        .await
        .expect("unbridge winner");
    assert!(a_graph.latest_snapshot().sinks.is_empty());
    assert!(b_graph.latest_snapshot().sinks.is_empty());
}

#[tokio::test]
async fn unbridge_aborts_pumps_and_emits_event() {
    let (orch, stream_a, stream_b, conn_a, conn_b) =
        setup_two_connection_orchestrator(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC).await;
    let mut events = orch.subscribe_events();
    let mut b_out = stream_b.take_external_out();

    let bridge_id = orch
        .bridge_connections(conn_a.clone(), conn_b.clone())
        .await
        .expect("bridge");
    let a_graph = orch
        .media_graph_for_connection(conn_a.clone())
        .await
        .expect("A graph");
    let b_graph = orch
        .media_graph_for_connection(conn_b.clone())
        .await
        .expect("B graph");

    // Confirm one frame propagates.
    stream_a.inject(mk_frame(stream_a.id(), 7)).await;
    let frame = tokio::time::timeout(Duration::from_secs(2), b_out.recv())
        .await
        .expect("timeout")
        .expect("closed");
    assert_eq!(frame.payload[0], 7);

    // Unbridge.
    orch.unbridge_connections(bridge_id.clone())
        .await
        .expect("unbridge");
    assert!(
        a_graph.latest_snapshot().sinks.is_empty(),
        "unbridge acknowledgement must follow A route removal"
    );
    assert!(
        b_graph.latest_snapshot().sinks.is_empty(),
        "unbridge acknowledgement must follow B route removal"
    );

    // The pump task is aborted; subsequent injects don't propagate.
    stream_a.inject(mk_frame(stream_a.id(), 99)).await;
    let result = tokio::time::timeout(Duration::from_millis(200), b_out.recv()).await;
    assert!(
        result.is_err(),
        "no frame should arrive after unbridge (got {:?})",
        result.ok().flatten().map(|f| f.payload[0])
    );

    // Look for ConnectionsUnbridged on the event bus.
    let mut saw = false;
    for _ in 0..30 {
        match tokio::time::timeout(Duration::from_millis(100), events.recv()).await {
            Ok(Ok(Event::ConnectionsUnbridged { bridge_id: bid, .. })) if bid == bridge_id => {
                saw = true;
                break;
            }
            Ok(Ok(_)) => continue,
            Ok(Err(_)) | Err(_) => continue,
        }
    }
    assert!(saw, "expected Event::ConnectionsUnbridged within 3s");
}

#[tokio::test(flavor = "current_thread")]
async fn cancelled_unbridge_releases_ownership_before_cleanup_awaits() {
    let (orch, _stream_a, _stream_b, conn_a, conn_b) =
        setup_two_connection_orchestrator(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC).await;
    let first = orch
        .bridge_connections(conn_a.clone(), conn_b.clone())
        .await
        .expect("first bridge");
    let mut unbridge = Box::pin(orch.unbridge_connections(first));

    // Poll exactly once. Managed route removal has queued actor work and is
    // pending on its acknowledgement, so dropping here models cancellation at
    // the first cleanup await after the synchronous detach commit.
    poll_fn(|context| {
        assert!(
            unbridge.as_mut().poll(context).is_pending(),
            "managed bridge cleanup unexpectedly completed in one poll"
        );
        Poll::Ready(())
    })
    .await;
    drop(unbridge);

    let second = orch
        .bridge_connections(conn_a, conn_b)
        .await
        .expect("cancelled cleanup must not strand endpoint ownership");
    orch.unbridge_connections(second)
        .await
        .expect("remove replacement bridge");
}

#[tokio::test]
async fn full_media_target_is_bounded_and_never_backpressures_the_source() {
    let (orch, stream_a, stream_b, conn_a, conn_b) =
        setup_two_connection_orchestrator(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC).await;
    let b_out = stream_b.take_external_out();
    let bridge_id = orch
        .bridge_connections(conn_a.clone(), conn_b)
        .await
        .expect("bridge");
    let source_graph = orch
        .media_graph_for_connection(conn_a)
        .await
        .expect("source graph");

    const FRAME_COUNT: usize = 400;
    tokio::time::timeout(Duration::from_secs(2), async {
        for value in 0..FRAME_COUNT {
            stream_a.inject(mk_frame(stream_a.id(), value as u8)).await;
        }
    })
    .await
    .expect("a full target must not apply unbounded backpressure to the source");

    let snapshot = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let snapshot = source_graph.snapshot().await;
            if snapshot.source_frames >= FRAME_COUNT as u64
                && (snapshot.dropped_frames > 0 || snapshot.evictions > 0)
            {
                return snapshot;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("bounded sink drop/eviction diagnostics did not converge");
    assert!(snapshot.source_frames >= FRAME_COUNT as u64);
    assert!(snapshot.dropped_frames > 0 || snapshot.evictions > 0);
    assert!(
        b_out.len() <= 64,
        "the transport-facing queue must remain at its configured bound"
    );
    assert_eq!(stream_a.source_acquisitions(), 1);

    match orch.unbridge_connections(bridge_id).await {
        Ok(()) | Err(RvoipError::BridgeNotFound(_)) => {}
        Err(error) => panic!("unexpected bridge cleanup error: {error}"),
    }
}

#[tokio::test]
async fn terminal_bridge_route_removes_owner_and_allows_rebridge() {
    let (orch, stream_a, stream_b, conn_a, conn_b, adapter) =
        setup_two_connection_orchestrator_with_adapter(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC)
            .await;
    let mut events = orch.subscribe_events();
    let closed_target = stream_b.take_external_out();
    let first = orch
        .bridge_connections(conn_a.clone(), conn_b.clone())
        .await
        .expect("first bridge");
    drop(closed_target);

    stream_a.inject(mk_frame(stream_a.id(), 1)).await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match events.recv().await {
                Ok(Event::ConnectionsUnbridged { bridge_id, .. }) if bridge_id == first => return,
                Ok(_) => continue,
                Err(error) => panic!("event stream closed: {error}"),
            }
        }
    })
    .await
    .expect("terminal route did not remove bridge owner");

    let replacement_b = MockMediaStream::new(DEFAULT_TEST_CODEC);
    let _replacement_out = replacement_b.take_external_out();
    adapter.register_connection(conn_b.clone(), replacement_b);
    let second = orch
        .bridge_connections(conn_a, conn_b)
        .await
        .expect("bridge ownership was not released");
    orch.unbridge_connections(second)
        .await
        .expect("remove replacement bridge");
}

#[tokio::test]
async fn lifecycle_drain_aborts_and_joins_cross_bridge_terminal_supervisor() {
    let (orch, _stream_a, _stream_b, conn_a, conn_b) =
        setup_two_connection_orchestrator(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC).await;
    let baseline = orch.connection_lifecycle_task_count();
    let bridge = orch
        .bridge_connections(conn_a.clone(), conn_b.clone())
        .await
        .expect("bridge");
    assert_eq!(
        orch.connection_lifecycle_task_count(),
        baseline + 1,
        "one combined terminal supervisor must be owned per bridge"
    );

    tokio::time::timeout(
        Duration::from_secs(1),
        orch.drain_connection_lifecycle_tasks(),
    )
    .await
    .expect("lifecycle supervisor drain");
    assert_eq!(orch.connection_lifecycle_task_count(), 0);
    assert!(matches!(
        orch.bridge_connections(conn_a, conn_b).await,
        Err(RvoipError::InvalidState(
            "connection lifecycle supervisor is draining"
        ))
    ));
    orch.unbridge_connections(bridge)
        .await
        .expect("explicitly remove bridge after terminal watcher drain");
}

#[tokio::test]
async fn lifecycle_drain_rejects_bridge_destination_replacement() {
    let (
        orch,
        _ingress_stream,
        _current_stream,
        _replacement_stream,
        ingress,
        current_destination,
        replacement_destination,
    ) = setup_cross_transport_replacement_orchestrator().await;
    let bridge = orch
        .bridge_connections(ingress.clone(), current_destination.clone())
        .await
        .expect("initial bridge");

    orch.drain_connection_lifecycle_tasks().await;
    assert!(matches!(
        orch.replace_bridge_destination(
            bridge.clone(),
            ingress,
            current_destination,
            replacement_destination,
        )
        .await,
        Err(RvoipError::InvalidState(
            "connection lifecycle supervisor is draining"
        ))
    ));
    orch.unbridge_connections(bridge)
        .await
        .expect("explicitly remove bridge after rejected replacement");
}

#[tokio::test]
async fn concurrent_graph_initialization_takes_source_once() {
    let (orch, stream_a, _stream_b, conn_a, _conn_b) =
        setup_two_connection_orchestrator(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC).await;
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..32 {
        let orch = Arc::clone(&orch);
        let conn_a = conn_a.clone();
        tasks.spawn(async move {
            orch.media_graph_for_connection(conn_a)
                .await
                .expect("graph")
                .id()
                .to_string()
        });
    }

    let mut graph_ids = Vec::new();
    while let Some(result) = tasks.join_next().await {
        graph_ids.push(result.expect("join"));
    }
    assert_eq!(graph_ids.len(), 32);
    assert!(graph_ids.iter().all(|id| id == &graph_ids[0]));
    assert_eq!(
        stream_a.source_acquisitions(),
        1,
        "concurrent graph users must share the one authoritative source receiver"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn directional_bridge_and_concurrent_graph_users_share_each_source_once() {
    let (orch, stream_a, stream_b, conn_a, conn_b) =
        setup_two_connection_orchestrator(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC).await;
    let barrier = Arc::new(Barrier::new(34));
    let mut graph_tasks = tokio::task::JoinSet::new();
    for _ in 0..32 {
        let orch = Arc::clone(&orch);
        let conn_a = conn_a.clone();
        let barrier = Arc::clone(&barrier);
        graph_tasks.spawn(async move {
            barrier.wait().await;
            orch.media_graph_for_connection(conn_a)
                .await
                .expect("concurrent graph")
                .id()
                .to_string()
        });
    }
    let bridge_task = {
        let orch = Arc::clone(&orch);
        let conn_a = conn_a.clone();
        let conn_b = conn_b.clone();
        let barrier = Arc::clone(&barrier);
        tokio::spawn(async move {
            barrier.wait().await;
            orch.bridge_connections_directional(
                conn_a,
                conn_b,
                DirectionalMediaBridgePlan::bidirectional(),
            )
            .await
        })
    };
    barrier.wait().await;

    let bridge = bridge_task
        .await
        .expect("bridge task")
        .expect("directional bridge");
    let mut graph_ids = Vec::new();
    while let Some(result) = graph_tasks.join_next().await {
        graph_ids.push(result.expect("graph task"));
    }
    assert_eq!(graph_ids.len(), 32);
    assert!(graph_ids.iter().all(|id| id == &graph_ids[0]));
    assert_eq!(stream_a.source_acquisitions(), 1);
    assert_eq!(stream_b.source_acquisitions(), 1);

    let a_graph = orch
        .media_graph_for_connection(conn_a)
        .await
        .expect("authoritative A graph");
    assert_eq!(a_graph.id().to_string(), graph_ids[0]);
    orch.unbridge_connections(bridge)
        .await
        .expect("remove concurrent bridge");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_graph_init_for_one_connection_does_not_block_another() {
    let adapter = MockAdapter::new(Transport::Quic);
    let conn_a = ConnectionId::new();
    let conn_b = ConnectionId::new();
    let stream_a = MockMediaStream::new(DEFAULT_TEST_CODEC);
    let stream_b = MockMediaStream::new(DEFAULT_TEST_CODEC);
    adapter.register_connection(conn_a.clone(), stream_a);
    adapter.register_connection(conn_b.clone(), stream_b);
    let gate = adapter.gate_next_stream_lookup(conn_a.clone());

    let orch = Orchestrator::new(Config::default());
    orch.register(adapter.clone() as Arc<dyn ConnectionAdapter>)
        .expect("register");
    let session = SessionId::new();
    adapter.announce(conn_a.clone(), session.clone()).await;
    adapter.announce(conn_b.clone(), session).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let slow = {
        let orch = Arc::clone(&orch);
        tokio::spawn(async move { orch.media_graph_for_connection(conn_a).await })
    };
    gate.entered.notified().await;
    tokio::time::timeout(
        Duration::from_millis(250),
        orch.media_graph_for_connection(conn_b),
    )
    .await
    .expect("independent graph init was blocked by connection A")
    .expect("B graph");
    gate.release.notify_one();
    slow.await.expect("slow init task").expect("A graph");
}

#[tokio::test]
async fn bridge_recording_ai_and_listener_share_one_source_and_cleanup_routes() {
    let (orch, stream_a, stream_b, conn_a, conn_b) =
        setup_two_connection_orchestrator(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC).await;
    let mut b_out = stream_b.take_external_out();
    let bridge_id = orch
        .bridge_connections(conn_a.clone(), conn_b)
        .await
        .expect("bridge");

    let recording = Arc::new(VecRecordingSink::new("memory:rec/fanout"));
    orch.register_recording_sink("fanout", recording.clone());
    let recording_id = orch
        .start_recording(RecordingTarget::Connection(conn_a.clone()), "fanout")
        .await
        .expect("recording");

    let asr_pushes = Arc::new(AtomicUsize::new(0));
    orch.register_asr_provider(
        "fanout",
        Arc::new(CountingAsrProvider {
            pushes: Arc::clone(&asr_pushes),
        }),
    );
    orch.register_tts_provider("fanout", Arc::new(NoOpTtsProvider));
    orch.register_dialog_provider("fanout", Arc::new(ListenOnlyDialog));
    let ai_id = orch
        .attach_ai(conn_a.clone(), AiAttachOptions::new("fanout"))
        .await
        .expect("AI attachment");

    let listener_id = orch
        .attach_listener(
            ListenerTarget::Connection(conn_a.clone()),
            ListenerSink::Channel,
        )
        .expect("listener");
    let mut listener = orch
        .listener_channel(&listener_id)
        .expect("listener channel");

    let graph = orch
        .media_graph_for_connection(conn_a.clone())
        .await
        .expect("source graph");
    wait_for_sink_count(&graph, 4).await;
    assert_eq!(stream_a.source_acquisitions(), 1);

    stream_a.inject(mk_frame(stream_a.id(), 42)).await;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), b_out.recv())
            .await
            .expect("bridge timeout")
            .expect("bridge closed")
            .payload[0],
        42
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), listener.recv())
            .await
            .expect("listener timeout")
            .expect("listener closed")
            .payload[0],
        42
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        while recording.bytes().is_empty() || asr_pushes.load(Ordering::Relaxed) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("observer fanout timeout");

    orch.stop_recording(recording_id)
        .await
        .expect("stop recording");
    orch.detach(AttachmentRef::Ai(ai_id))
        .await
        .expect("detach AI");
    orch.detach(AttachmentRef::Listener(listener_id))
        .await
        .expect("detach listener");
    wait_for_sink_count(&graph, 1).await;

    orch.unbridge_connections(bridge_id)
        .await
        .expect("unbridge");
    wait_for_sink_count(&graph, 0).await;
}

// =====================================================================
// Two-phase peer handoff (prepare / commit)
// =====================================================================

/// One Quic adapter holding `count` connections in a single Session, each
/// with a G.711 mock stream, admitted before the fixture returns.
async fn setup_shared_session_orchestrator(
    count: usize,
) -> (
    Arc<Orchestrator>,
    Vec<Arc<MockMediaStream>>,
    Vec<ConnectionId>,
    Arc<MockAdapter>,
) {
    let adapter = MockAdapter::new(Transport::Quic);
    let connections = (0..count).map(|_| ConnectionId::new()).collect::<Vec<_>>();
    let streams = (0..count)
        .map(|_| MockMediaStream::new(DEFAULT_TEST_CODEC))
        .collect::<Vec<_>>();
    for (connection_id, stream) in connections.iter().zip(&streams) {
        adapter.register_connection(connection_id.clone(), Arc::clone(stream));
    }
    let orchestrator = Orchestrator::new(Config::default());
    orchestrator
        .register(adapter.clone() as Arc<dyn ConnectionAdapter>)
        .expect("register handoff adapter");
    let session = SessionId::new();
    for connection_id in &connections {
        adapter
            .announce(connection_id.clone(), session.clone())
            .await;
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while connections
            .iter()
            .any(|connection_id| orchestrator.connection_transport(connection_id).is_err())
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("handoff fixture was not admitted");
    (orchestrator, streams, connections, adapter)
}

fn bidirectional_plan() -> DirectionalMediaBridgePlan {
    DirectionalMediaBridgePlan::new(true, true).expect("bidirectional plan")
}

async fn expect_frame(receiver: &mut mpsc::Receiver<MediaFrame>, expected: u8) {
    let frame = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap_or_else(|_| panic!("frame {expected} was not forwarded"))
        .expect("media output closed");
    assert_eq!(frame.payload[0], expected);
}

async fn expect_silence(receiver: &mut mpsc::Receiver<MediaFrame>) {
    assert!(
        tokio::time::timeout(Duration::from_millis(50), receiver.recv())
            .await
            .is_err(),
        "a silent route forwarded media"
    );
}

/// Skip unrelated bus traffic until `matches` accepts an event.
async fn next_event_matching(
    events: &mut tokio::sync::broadcast::Receiver<Event>,
    matches: impl Fn(&Event) -> bool,
) -> Event {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let event = events.recv().await.expect("core event bus closed");
            if matches(&event) {
                break event;
            }
        }
    })
    .await
    .expect("expected core event was not published")
}

fn assert_send_ref<T: Send>(_: &T) {}

#[tokio::test]
async fn staged_peer_handoff_is_silent_and_rollback_preserves_original_bridge() {
    let (orch, streams, connections, _adapter) = setup_shared_session_orchestrator(3).await;
    let (a, b, c) = (&streams[0], &streams[1], &streams[2]);
    let (ca, cb, cc) = (&connections[0], &connections[1], &connections[2]);
    let mut a_out = a.take_external_out();
    let mut b_out = b.take_external_out();
    let mut c_out = c.take_external_out();
    let bridge = orch
        .bridge_connections(ca.clone(), cb.clone())
        .await
        .expect("original bridge");
    let c_graph = orch
        .media_graph_for_connection(cc.clone())
        .await
        .expect("target graph");

    for await_rollback in [false, true] {
        let staged = orch
            .prepare_peer_handoff(
                bridge.clone(),
                ca.clone(),
                cc.clone(),
                bidirectional_plan(),
                Arc::new(SelectiveDataPolicy::default()),
            )
            .await
            .expect("stage (or restage after rollback) the target");
        assert_eq!(staged.previous_bridge_id(), &bridge);
        assert_eq!(staged.retained_connection(), ca);
        assert_eq!(staged.source_connection(), cb);
        assert_eq!(staged.target_connection(), cc);
        assert_ne!(staged.replacement_bridge_id(), &bridge);
        assert_eq!(
            active_bridge_count(&orch),
            1,
            "staging must not publish a bridge"
        );

        a.inject(mk_frame(a.id(), 71)).await;
        b.inject(mk_frame(b.id(), 72)).await;
        c.inject(mk_frame(c.id(), 73)).await;
        expect_frame(&mut b_out, 71).await;
        expect_frame(&mut a_out, 72).await;
        expect_silence(&mut c_out).await;
        expect_silence(&mut a_out).await;

        if await_rollback {
            staged.abandon().await;
            assert!(
                c_graph.latest_snapshot().sinks.is_empty(),
                "awaited rollback must remove the dormant target route"
            );
        } else {
            drop(staged);
        }
        wait_for_sink_count(&c_graph, 0).await;
        assert_eq!(active_bridge_count(&orch), 1);
    }

    a.inject(mk_frame(a.id(), 74)).await;
    expect_frame(&mut b_out, 74).await;
    orch.unbridge_connections(bridge)
        .await
        .expect("remove original bridge");
    let retry = orch
        .bridge_connections(ca.clone(), cc.clone())
        .await
        .expect("rolled-back handoff released the target reservation");
    orch.unbridge_connections(retry).await.expect("cleanup");
}

#[tokio::test]
async fn committed_peer_handoff_switches_both_directions_and_can_switch_back() {
    let (orch, streams, connections, _adapter) = setup_shared_session_orchestrator(3).await;
    let (a, b, c) = (&streams[0], &streams[1], &streams[2]);
    let (ca, cb, cc) = (&connections[0], &connections[1], &connections[2]);
    let mut a_out = a.take_external_out();
    let mut b_out = b.take_external_out();
    let mut c_out = c.take_external_out();
    let mut bridge = orch
        .bridge_connections(ca.clone(), cb.clone())
        .await
        .expect("original bridge");

    // Legacy mock queues carry no transport delivery fence, so the strict
    // variant must refuse before reserving anything.
    assert!(matches!(
        orch.prepare_transport_fenced_peer_handoff(
            bridge.clone(),
            ca.clone(),
            cc.clone(),
            bidirectional_plan(),
            Arc::new(rvoip_core::stream::PassThroughDataMessageBridgePolicy),
        )
        .await,
        Err(RvoipError::NotImplemented(_))
    ));

    let recording = Arc::new(VecRecordingSink::new("memory:rec/handoff"));
    orch.register_recording_sink("handoff", recording.clone());
    let recording_id = orch
        .start_recording(RecordingTarget::Connection(ca.clone()), "handoff")
        .await
        .expect("record the retained connection");
    a.inject(mk_frame(a.id(), 60)).await;
    expect_frame(&mut b_out, 60).await;

    let mut events = orch.subscribe_events();
    let staged = orch
        .prepare_peer_handoff(
            bridge.clone(),
            ca.clone(),
            cc.clone(),
            bidirectional_plan(),
            Arc::new(SelectiveDataPolicy::default()),
        )
        .await
        .expect("stage the target");
    assert_eq!(staged.source_connection(), cb);
    let previous = bridge.clone();
    let expected_replacement = staged.replacement_bridge_id().clone();
    let commit = orch.commit_peer_handoff_with_timeout_and_receipt(staged, Duration::from_secs(1));
    assert_send_ref(&commit);
    let receipt = commit.await.expect("commit the target");
    bridge = receipt.bridge_id.clone();
    assert_eq!(bridge, expected_replacement);
    assert_eq!(receipt.previous_bridge_id, previous);
    assert_eq!(receipt.retained, *ca);
    assert_eq!(receipt.source, *cb);
    assert_eq!(receipt.target, *cc);

    let handoff = next_event_matching(&mut events, |event| {
        matches!(
            event,
            Event::PeerHandoffCommitted { .. }
                | Event::ConnectionsUnbridged { .. }
                | Event::ConnectionsBridged { .. }
        )
    })
    .await;
    match handoff {
        Event::PeerHandoffCommitted {
            previous_bridge_id,
            bridge_id,
            retained,
            source,
            target,
            at,
        } => {
            assert_eq!(at, receipt.committed_at);
            assert_eq!(previous_bridge_id, previous);
            assert_eq!(bridge_id, bridge);
            assert_eq!(retained, *ca);
            assert_eq!(source, *cb);
            assert_eq!(target, *cc);
        }
        other => panic!("handoff must precede compatibility events: {other:?}"),
    }
    assert!(matches!(
        next_event_matching(&mut events, |event| matches!(
            event,
            Event::ConnectionsUnbridged { .. } | Event::ConnectionsBridged { .. }
        ))
        .await,
        Event::ConnectionsUnbridged { bridge_id, .. } if bridge_id == previous
    ));
    assert!(matches!(
        next_event_matching(&mut events, |event| matches!(
            event,
            Event::ConnectionsBridged { .. }
        ))
        .await,
        Event::ConnectionsBridged { bridge_id, a, b, .. }
            if bridge_id == bridge && a == *ca && b == *cc
    ));

    a.inject(mk_frame(a.id(), 81)).await;
    c.inject(mk_frame(c.id(), 82)).await;
    b.inject(mk_frame(b.id(), 83)).await;
    expect_frame(&mut c_out, 81).await;
    expect_frame(&mut a_out, 82).await;
    expect_silence(&mut b_out).await;
    expect_silence(&mut a_out).await;

    // The retired peer is unowned again and can be handed back in.
    let staged = orch
        .prepare_peer_handoff(
            bridge.clone(),
            ca.clone(),
            cb.clone(),
            bidirectional_plan(),
            Arc::new(SelectiveDataPolicy::default()),
        )
        .await
        .expect("old peer released for return");
    assert_eq!(staged.source_connection(), cc);
    let returned = orch
        .commit_peer_handoff_with_timeout(staged, Duration::from_secs(1))
        .await
        .expect("commit the return");
    a.inject(mk_frame(a.id(), 91)).await;
    b.inject(mk_frame(b.id(), 92)).await;
    expect_frame(&mut b_out, 91).await;
    expect_frame(&mut a_out, 92).await;
    expect_silence(&mut c_out).await;

    assert_eq!(a.source_acquisitions(), 1);
    assert_eq!(b.source_acquisitions(), 1);
    assert_eq!(c.source_acquisitions(), 1);
    let expected: Vec<u8> = [60, 81, 91]
        .into_iter()
        .flat_map(|byte| mk_frame(a.id(), byte).payload.to_vec())
        .collect();
    tokio::time::timeout(Duration::from_secs(2), async {
        while recording.bytes().len() < expected.len() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("retained recording receives frames across both commits");
    orch.stop_recording(recording_id)
        .await
        .expect("same recording remains controllable");
    assert_eq!(recording.bytes(), expected);
    orch.unbridge_connections(returned).await.expect("cleanup");
}

#[tokio::test]
async fn peer_handoff_derives_source_from_either_bridge_side() {
    let (orch, streams, connections, _adapter) = setup_shared_session_orchestrator(3).await;
    let (a, b, c) = (&streams[0], &streams[1], &streams[2]);
    let (ca, cb, cc) = (&connections[0], &connections[1], &connections[2]);
    let mut a_out = a.take_external_out();
    let _b_out = b.take_external_out();
    let mut c_out = c.take_external_out();
    // Retain the `b` side of the original bridge.
    let bridge = orch
        .bridge_connections(cb.clone(), ca.clone())
        .await
        .expect("original bridge");
    let mut events = orch.subscribe_events();
    let staged = orch
        .prepare_peer_handoff(
            bridge.clone(),
            ca.clone(),
            cc.clone(),
            bidirectional_plan(),
            Arc::new(SelectiveDataPolicy::default()),
        )
        .await
        .expect("stage from the b side");
    assert_eq!(staged.source_connection(), cb);
    let receipt = orch
        .commit_peer_handoff_with_receipt(staged)
        .expect("synchronous commit");
    assert_eq!(receipt.retained, *ca);
    assert_eq!(receipt.source, *cb);
    assert_eq!(receipt.target, *cc);
    // The replacement keeps the original endpoint orientation.
    assert!(matches!(
        next_event_matching(&mut events, |event| matches!(
            event,
            Event::ConnectionsBridged { .. }
        ))
        .await,
        Event::ConnectionsBridged { bridge_id, a, b, .. }
            if bridge_id == receipt.bridge_id && a == *cc && b == *ca
    ));
    a.inject(mk_frame(a.id(), 51)).await;
    c.inject(mk_frame(c.id(), 52)).await;
    expect_frame(&mut c_out, 51).await;
    expect_frame(&mut a_out, 52).await;
    orch.unbridge_connections(receipt.bridge_id)
        .await
        .expect("cleanup");
    orch.drain_connection_lifecycle_tasks().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_handoff_commit_rejects_foreign_and_stale_preparations_and_releases_target() {
    let (orch, streams, connections, _adapter) = setup_shared_session_orchestrator(3).await;
    let (a, b) = (&streams[0], &streams[1]);
    let (ca, cb, cc) = (&connections[0], &connections[1], &connections[2]);
    let mut b_out = b.take_external_out();
    let original = orch
        .bridge_connections(ca.clone(), cb.clone())
        .await
        .expect("original bridge");
    let prepare = || {
        orch.prepare_peer_handoff(
            original.clone(),
            ca.clone(),
            cc.clone(),
            bidirectional_plan(),
            Arc::new(SelectiveDataPolicy::default()),
        )
    };

    let foreign = Orchestrator::new(Config::default());
    assert!(matches!(
        foreign.commit_peer_handoff(prepare().await.expect("stage")),
        Err(RvoipError::InvalidState(
            "handoff belongs to another orchestrator"
        ))
    ));
    assert!(matches!(
        foreign
            .commit_peer_handoff_with_timeout(
                prepare().await.expect("restage"),
                Duration::from_secs(1)
            )
            .await,
        Err(RvoipError::InvalidState(
            "handoff belongs to another orchestrator"
        ))
    ));
    a.inject(mk_frame(a.id(), 61)).await;
    expect_frame(&mut b_out, 61).await;

    let stale = prepare()
        .await
        .expect("foreign rejection released the target");
    orch.unbridge_connections(original.clone())
        .await
        .expect("remove original bridge");
    let committing = {
        let orch = Arc::clone(&orch);
        tokio::spawn(async move { orch.commit_peer_handoff(stale) })
    };
    let result = tokio::time::timeout(Duration::from_secs(2), committing)
        .await
        .expect("failed commit must not deadlock reservation cleanup")
        .expect("commit task panicked");
    assert!(
        matches!(result, Err(RvoipError::BridgeNotFound(id)) if id == original),
        "a retired original bridge is a lost generation, not an invalid state"
    );
    let retry = orch
        .bridge_connections(ca.clone(), cc.clone())
        .await
        .expect("stale rejection released the target");
    orch.unbridge_connections(retry).await.expect("cleanup");
    orch.drain_connection_lifecycle_tasks().await;
}

#[tokio::test]
async fn peer_handoff_commit_after_concurrent_replacement_reports_bridge_not_found() {
    for bounded in [false, true] {
        let (orch, streams, connections, _adapter) = setup_shared_session_orchestrator(4).await;
        let (a, d) = (&streams[0], &streams[3]);
        let (ca, cb, cc, cd) = (
            &connections[0],
            &connections[1],
            &connections[2],
            &connections[3],
        );
        let mut d_out = d.take_external_out();
        let original = orch
            .bridge_connections(ca.clone(), cb.clone())
            .await
            .expect("original bridge");
        let staged = orch
            .prepare_peer_handoff(
                original.clone(),
                ca.clone(),
                cc.clone(),
                bidirectional_plan(),
                Arc::new(SelectiveDataPolicy::default()),
            )
            .await
            .expect("stage the first contender");

        // A second contender wins the generation while the first is staged.
        let winner = orch
            .replace_bridge_destination(original.clone(), ca.clone(), cb.clone(), cd.clone())
            .await
            .expect("concurrent one-shot replacement");

        let result = if bounded {
            orch.commit_peer_handoff_with_timeout(staged, Duration::from_secs(1))
                .await
        } else {
            orch.commit_peer_handoff(staged)
        };
        assert!(
            matches!(result, Err(RvoipError::BridgeNotFound(id)) if id == original),
            "bounded={bounded}: losing the generation must classify as BridgeNotFound"
        );
        a.inject(mk_frame(a.id(), 41)).await;
        expect_frame(&mut d_out, 41).await;
        let released = orch
            .bridge_connections(cc.clone(), cb.clone())
            .await
            .expect("losing contender released its target");
        orch.unbridge_connections(released).await.expect("cleanup");
        orch.unbridge_connections(winner.bridge_id)
            .await
            .expect("cleanup");
        orch.drain_connection_lifecycle_tasks().await;
    }
}

#[tokio::test]
async fn peer_handoff_preparation_rejects_original_bridge_removed_during_setup() {
    let (orch, _streams, connections, adapter) = setup_shared_session_orchestrator(3).await;
    let (ca, cb, cc) = (&connections[0], &connections[1], &connections[2]);
    let original = orch
        .bridge_connections(ca.clone(), cb.clone())
        .await
        .expect("original bridge");
    let gate = adapter.gate_next_stream_lookup(cc.clone());
    let pending = {
        let orch = Arc::clone(&orch);
        let original = original.clone();
        let ca = ca.clone();
        let cc = cc.clone();
        tokio::spawn(async move {
            orch.prepare_peer_handoff(
                original,
                ca,
                cc,
                bidirectional_plan(),
                Arc::new(SelectiveDataPolicy::default()),
            )
            .await
        })
    };
    tokio::time::timeout(Duration::from_secs(2), gate.entered.notified())
        .await
        .expect("preparation did not reach the target stream lookup");
    orch.unbridge_connections(original.clone())
        .await
        .expect("remove original bridge mid-preparation");
    gate.release.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(2), pending)
        .await
        .expect("preparation hung")
        .expect("preparation task panicked");
    assert!(matches!(result, Err(RvoipError::BridgeNotFound(id)) if id == original));
    let retry = orch
        .bridge_connections(ca.clone(), cc.clone())
        .await
        .expect("failed preparation released the target");
    orch.unbridge_connections(retry).await.expect("cleanup");
}

#[tokio::test]
async fn peer_handoff_preparation_validates_endpoints_before_reserving() {
    let (orch, _streams, connections, _adapter) = setup_shared_session_orchestrator(4).await;
    let (ca, cb, cc, cd) = (
        &connections[0],
        &connections[1],
        &connections[2],
        &connections[3],
    );
    let original = orch
        .bridge_connections(ca.clone(), cb.clone())
        .await
        .expect("original bridge");
    let policy = || Arc::new(SelectiveDataPolicy::default());
    // The retained connection must be on the expected bridge.
    assert!(matches!(
        orch.prepare_peer_handoff(
            original.clone(),
            cc.clone(),
            cd.clone(),
            bidirectional_plan(),
            policy()
        )
        .await,
        Err(RvoipError::AdmissionRejected(_))
    ));
    // The target must be distinct from both bridge endpoints.
    assert!(matches!(
        orch.prepare_peer_handoff(
            original.clone(),
            ca.clone(),
            cb.clone(),
            bidirectional_plan(),
            policy()
        )
        .await,
        Err(RvoipError::AdmissionRejected(_))
    ));
    assert!(matches!(
        orch.prepare_peer_handoff(
            original.clone(),
            ca.clone(),
            ca.clone(),
            bidirectional_plan(),
            policy()
        )
        .await,
        Err(RvoipError::AdmissionRejected(_))
    ));
    // An unknown generation is a lost fence.
    let stale = BridgeId::new();
    assert!(matches!(
        orch.prepare_peer_handoff(stale.clone(), ca.clone(), cc.clone(), bidirectional_plan(), policy())
            .await,
        Err(RvoipError::BridgeNotFound(id)) if id == stale
    ));
    // Nothing above reserved the spare connections.
    let probe = orch
        .bridge_connections(cc.clone(), cd.clone())
        .await
        .expect("rejected preparations reserved nothing");
    orch.unbridge_connections(probe).await.expect("cleanup");

    orch.drain_connection_lifecycle_tasks().await;
    assert!(matches!(
        orch.prepare_peer_handoff(
            original.clone(),
            ca.clone(),
            cc.clone(),
            bidirectional_plan(),
            policy()
        )
        .await,
        Err(RvoipError::InvalidState(
            "connection lifecycle supervisor is draining"
        ))
    ));
    orch.unbridge_connections(original)
        .await
        .expect("explicitly remove bridge after rejected preparation");
}

/// Drain everything currently on the bus, returning the events in order.
async fn drain_events(events: &mut tokio::sync::broadcast::Receiver<Event>) -> Vec<Event> {
    let mut drained = Vec::new();
    while let Ok(Ok(event)) = tokio::time::timeout(Duration::from_millis(100), events.recv()).await
    {
        drained.push(event);
    }
    drained
}

#[tokio::test]
async fn peer_handoff_committed_is_published_once_after_commit_and_never_on_failure() {
    let (orch, streams, connections, _adapter) = setup_shared_session_orchestrator(3).await;
    let (a, c) = (&streams[0], &streams[2]);
    let (ca, cb, cc) = (&connections[0], &connections[1], &connections[2]);
    let _a_out = a.take_external_out();
    let mut c_out = c.take_external_out();
    let original = orch
        .bridge_connections(ca.clone(), cb.clone())
        .await
        .expect("original bridge");
    let mut events = orch.subscribe_events();
    let prepare = |bridge: BridgeId, target: ConnectionId| {
        orch.prepare_peer_handoff(
            bridge,
            ca.clone(),
            target,
            bidirectional_plan(),
            Arc::new(SelectiveDataPolicy::default()),
        )
    };

    // Rejected commits publish nothing: a foreign orchestrator, and a
    // generation lost to a one-shot contender while the handoff was staged.
    let foreign = Orchestrator::new(Config::default());
    let staged = prepare(original.clone(), cc.clone()).await.expect("stage");
    assert!(foreign
        .commit_peer_handoff_with_timeout(staged, Duration::from_secs(1))
        .await
        .is_err());
    let lost = prepare(original.clone(), cc.clone())
        .await
        .expect("restage after foreign rejection");
    // Rolling the lost handoff back must not publish either.
    lost.abandon().await;
    assert!(
        !drain_events(&mut events)
            .await
            .iter()
            .any(|event| matches!(event, Event::PeerHandoffCommitted { .. })),
        "a rejected or abandoned handoff must not publish PeerHandoffCommitted"
    );

    // Two-phase commit: exactly one PeerHandoffCommitted, carrying the
    // receipt's identities, published before the replacement's
    // ConnectionsBridged.
    let staged = prepare(original.clone(), cc.clone()).await.expect("stage");
    let receipt = orch
        .commit_peer_handoff_with_timeout_and_receipt(staged, Duration::from_secs(1))
        .await
        .expect("commit");
    a.inject(mk_frame(a.id(), 21)).await;
    expect_frame(&mut c_out, 21).await;
    let published = drain_events(&mut events).await;
    let handoffs = published
        .iter()
        .enumerate()
        .filter(|(_, event)| matches!(event, Event::PeerHandoffCommitted { .. }))
        .collect::<Vec<_>>();
    assert_eq!(
        handoffs.len(),
        1,
        "exactly one handoff event: {published:?}"
    );
    let (handoff_index, handoff) = handoffs[0];
    match handoff {
        Event::PeerHandoffCommitted {
            previous_bridge_id,
            bridge_id,
            retained,
            source,
            target,
            at,
        } => {
            assert_eq!(previous_bridge_id, &receipt.previous_bridge_id);
            assert_eq!(bridge_id, &receipt.bridge_id);
            assert_eq!(retained, &receipt.retained);
            assert_eq!(source, &receipt.source);
            assert_eq!(target, &receipt.target);
            assert_eq!(at, &receipt.committed_at);
            assert_eq!(previous_bridge_id, &original);
            assert_eq!((retained, source, target), (ca, cb, cc));
        }
        other => unreachable!("filtered handoff event: {other:?}"),
    }
    let unbridged_index = published
        .iter()
        .position(|event| {
            matches!(event, Event::ConnectionsUnbridged { bridge_id, .. } if bridge_id == &original)
        })
        .expect("retired generation publishes ConnectionsUnbridged");
    let bridged_index = published
        .iter()
        .position(|event| {
            matches!(event, Event::ConnectionsBridged { bridge_id, .. } if bridge_id == &receipt.bridge_id)
        })
        .expect("replacement generation publishes ConnectionsBridged");
    assert!(
        handoff_index < unbridged_index && unbridged_index < bridged_index,
        "handoff must precede the compatibility events: {published:?}"
    );

    // The one-shot path shares the commit and publishes the same event.
    let replacement = orch
        .replace_bridge_destination(
            receipt.bridge_id.clone(),
            ca.clone(),
            cc.clone(),
            cb.clone(),
        )
        .await
        .expect("one-shot replacement back to the first peer");
    let published = drain_events(&mut events).await;
    let handoffs = published
        .iter()
        .filter(|event| matches!(event, Event::PeerHandoffCommitted { .. }))
        .collect::<Vec<_>>();
    assert_eq!(
        handoffs.len(),
        1,
        "one-shot path publishes one handoff event"
    );
    assert!(matches!(
        handoffs[0],
        Event::PeerHandoffCommitted { previous_bridge_id, bridge_id, retained, source, target, .. }
            if previous_bridge_id == &replacement.previous_bridge_id
                && bridge_id == &replacement.bridge_id
                && retained == &replacement.ingress
                && source == &replacement.previous_destination
                && target == &replacement.destination
    ));
    orch.unbridge_connections(replacement.bridge_id)
        .await
        .expect("cleanup");
    orch.drain_connection_lifecycle_tasks().await;
}

/// Register two streams on one adapter and bridge them both ways.
async fn bridge_two_streams(
    stream_a: Arc<MockMediaStream>,
    stream_b: Arc<MockMediaStream>,
) -> rvoip_core::error::Result<()> {
    let adapter = MockAdapter::new(Transport::Quic);
    let conn_a = ConnectionId::new();
    let conn_b = ConnectionId::new();
    adapter.register_connection(conn_a.clone(), stream_a);
    adapter.register_connection(conn_b.clone(), stream_b);
    let orchestrator = Orchestrator::new(Config::default());
    orchestrator
        .register(adapter.clone() as Arc<dyn ConnectionAdapter>)
        .expect("register");
    let session = SessionId::new();
    adapter.announce(conn_a.clone(), session.clone()).await;
    adapter.announce(conn_b.clone(), session).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    orchestrator
        .bridge_connections_directional(
            conn_a,
            conn_b,
            DirectionalMediaBridgePlan::new(true, true).expect("two-way plan"),
        )
        .await
        .map(|_| ())
}

/// The bridge gate admits a leg by its negotiated payload type, as the graphs
/// do. AMR has no row in the name table by design (its payload type is
/// settled per call), so a leg that reports the payload type its SDP chose
/// must not be refused for that reason alone. Ported from Thelve's vendored
/// core, where an AMR-WB carrier leg was torn down the instant it connected.
#[cfg(feature = "amr-wb")]
#[tokio::test]
async fn bridge_admits_an_amr_wb_leg_by_its_negotiated_payload_type() {
    let amr_wb = MockMediaStream::with_codec(
        CodecInfo {
            name: "AMR-WB".into(),
            clock_rate_hz: 16_000,
            channels: 1,
            fmtp: Some("octet-align=1".into()),
            payload_type: Some(105),
        },
        64,
    );
    let pcmu = MockMediaStream::new("PCMU");
    bridge_two_streams(amr_wb, pcmu)
        .await
        .expect("an AMR-WB leg with its negotiated payload type bridges");
}

/// Without the negotiated payload type there is nothing to key AMR on, and
/// the gate must still refuse rather than invent one.
#[tokio::test]
async fn bridge_still_refuses_amr_wb_without_a_negotiated_payload_type() {
    let unlabelled = MockMediaStream::new("AMR-WB");
    let pcmu = MockMediaStream::new("PCMU");
    assert!(matches!(
        bridge_two_streams(unlabelled, pcmu).await,
        Err(RvoipError::UnsupportedCodec(codec)) if codec == "AMR-WB"
    ));
}

/// The next handoff lifecycle event (started, committed or failed).
async fn next_handoff_event(events: &mut tokio::sync::broadcast::Receiver<Event>) -> Event {
    next_event_matching(events, |event| {
        matches!(
            event,
            Event::PeerHandoffStarted { .. }
                | Event::PeerHandoffCommitted { .. }
                | Event::PeerHandoffFailed { .. }
        )
    })
    .await
}

async fn expect_handoff_started(
    events: &mut tokio::sync::broadcast::Receiver<Event>,
    bridge: &BridgeId,
    retained: &ConnectionId,
    source: &ConnectionId,
    target: &ConnectionId,
) {
    match next_handoff_event(events).await {
        Event::PeerHandoffStarted {
            previous_bridge_id,
            retained: r,
            source: s,
            target: t,
            ..
        } => {
            assert_eq!(&previous_bridge_id, bridge);
            assert_eq!((&r, &s, &t), (retained, source, target));
        }
        other => panic!("expected PeerHandoffStarted, got {other:?}"),
    }
}

async fn expect_handoff_failed(
    events: &mut tokio::sync::broadcast::Receiver<Event>,
    bridge: &BridgeId,
    target: &ConnectionId,
    expected: rvoip_core::events::PeerHandoffFailure,
) {
    match next_handoff_event(events).await {
        Event::PeerHandoffFailed {
            previous_bridge_id,
            target: t,
            reason,
            ..
        } => {
            assert_eq!(&previous_bridge_id, bridge);
            assert_eq!(&t, target);
            assert_eq!(reason, expected);
        }
        other => panic!("expected PeerHandoffFailed, got {other:?}"),
    }
}

#[tokio::test]
async fn committed_peer_handoff_emits_started_then_committed() {
    let (orch, _streams, connections, _adapter) = setup_shared_session_orchestrator(3).await;
    let (ca, cb, cc) = (&connections[0], &connections[1], &connections[2]);
    let bridge = orch
        .bridge_connections(ca.clone(), cb.clone())
        .await
        .expect("original bridge");
    let mut events = orch.subscribe_events();
    let staged = orch
        .prepare_peer_handoff(
            bridge.clone(),
            ca.clone(),
            cc.clone(),
            bidirectional_plan(),
            Arc::new(SelectiveDataPolicy::default()),
        )
        .await
        .expect("stage");
    let receipt = orch
        .commit_peer_handoff_with_timeout_and_receipt(staged, Duration::from_secs(1))
        .await
        .expect("commit");
    expect_handoff_started(&mut events, &bridge, ca, cb, cc).await;
    match next_handoff_event(&mut events).await {
        Event::PeerHandoffCommitted {
            previous_bridge_id,
            bridge_id,
            ..
        } => {
            assert_eq!(previous_bridge_id, bridge);
            assert_eq!(bridge_id, receipt.bridge_id);
        }
        other => panic!("expected PeerHandoffCommitted, got {other:?}"),
    }
    assert!(
        !matches!(events.try_recv(), Ok(Event::PeerHandoffFailed { .. })),
        "a committed handoff never reports failure"
    );
    orch.unbridge_connections(receipt.bridge_id)
        .await
        .expect("cleanup");
    orch.drain_connection_lifecycle_tasks().await;
}

#[tokio::test]
async fn timed_out_peer_handoff_commit_emits_started_then_failed() {
    use rvoip_core::events::PeerHandoffFailure;
    let (orch, streams, connections, _adapter) = setup_shared_session_orchestrator(3).await;
    let (a, b) = (&streams[0], &streams[1]);
    let (ca, cb, cc) = (&connections[0], &connections[1], &connections[2]);
    // The retiring peer's transport holds one delivery open.
    let mut b_peer = b.offer_peer_queue();
    let bridge = orch
        .bridge_connections(ca.clone(), cb.clone())
        .await
        .expect("original bridge");
    a.inject(mk_frame(a.id(), 31)).await;
    let queued = tokio::time::timeout(Duration::from_secs(2), b_peer.recv())
        .await
        .expect("frame reached the retiring peer's transport")
        .expect("peer queue open");
    let (_frame, delivery) = queued.into_delivery().expect("current generation");

    let mut events = orch.subscribe_events();
    let staged = orch
        .prepare_peer_handoff(
            bridge.clone(),
            ca.clone(),
            cc.clone(),
            bidirectional_plan(),
            Arc::new(SelectiveDataPolicy::default()),
        )
        .await
        .expect("stage");
    let result = orch
        .commit_peer_handoff_with_timeout(staged, Duration::from_millis(50))
        .await;
    assert!(
        matches!(result, Err(RvoipError::InvalidState(_))),
        "an undrained delivery times the commit out: {result:?}"
    );
    expect_handoff_started(&mut events, &bridge, ca, cb, cc).await;
    expect_handoff_failed(&mut events, &bridge, cc, PeerHandoffFailure::TimedOut).await;

    drop(delivery);
    orch.unbridge_connections(bridge).await.expect("cleanup");
    orch.drain_connection_lifecycle_tasks().await;
}

#[tokio::test]
async fn glare_lost_peer_handoff_emits_started_then_failed() {
    use rvoip_core::events::PeerHandoffFailure;
    for bounded in [false, true] {
        let (orch, _streams, connections, _adapter) = setup_shared_session_orchestrator(4).await;
        let (ca, cb, cc, cd) = (
            &connections[0],
            &connections[1],
            &connections[2],
            &connections[3],
        );
        let original = orch
            .bridge_connections(ca.clone(), cb.clone())
            .await
            .expect("original bridge");
        let mut events = orch.subscribe_events();
        let staged = orch
            .prepare_peer_handoff(
                original.clone(),
                ca.clone(),
                cc.clone(),
                bidirectional_plan(),
                Arc::new(SelectiveDataPolicy::default()),
            )
            .await
            .expect("stage the first contender");
        expect_handoff_started(&mut events, &original, ca, cb, cc).await;

        let winner = orch
            .replace_bridge_destination(original.clone(), ca.clone(), cb.clone(), cd.clone())
            .await
            .expect("concurrent one-shot replacement");
        // The winner reports its own started/committed pair.
        expect_handoff_started(&mut events, &original, ca, cb, cd).await;
        assert!(matches!(
            next_handoff_event(&mut events).await,
            Event::PeerHandoffCommitted { target, .. } if target == *cd
        ));

        let result = if bounded {
            orch.commit_peer_handoff_with_timeout(staged, Duration::from_secs(1))
                .await
        } else {
            orch.commit_peer_handoff(staged)
        };
        assert!(matches!(result, Err(RvoipError::BridgeNotFound(_))));
        expect_handoff_failed(&mut events, &original, cc, PeerHandoffFailure::Superseded).await;

        orch.unbridge_connections(winner.bridge_id)
            .await
            .expect("cleanup");
        orch.drain_connection_lifecycle_tasks().await;
    }
}

#[tokio::test]
async fn abandoned_peer_handoff_emits_started_then_failed() {
    use rvoip_core::events::PeerHandoffFailure;
    let (orch, _streams, connections, _adapter) = setup_shared_session_orchestrator(3).await;
    let (ca, cb, cc) = (&connections[0], &connections[1], &connections[2]);
    let bridge = orch
        .bridge_connections(ca.clone(), cb.clone())
        .await
        .expect("original bridge");
    let mut events = orch.subscribe_events();
    for abandon in [true, false] {
        let staged = orch
            .prepare_peer_handoff(
                bridge.clone(),
                ca.clone(),
                cc.clone(),
                bidirectional_plan(),
                Arc::new(SelectiveDataPolicy::default()),
            )
            .await
            .expect("stage");
        if abandon {
            staged.abandon().await;
        } else {
            drop(staged);
        }
        expect_handoff_started(&mut events, &bridge, ca, cb, cc).await;
        expect_handoff_failed(&mut events, &bridge, cc, PeerHandoffFailure::Abandoned).await;
    }
    orch.unbridge_connections(bridge).await.expect("cleanup");
    orch.drain_connection_lifecycle_tasks().await;
}

#[tokio::test]
async fn handoff_with_end_disposition_ends_the_source_once_without_a_gap() {
    use rvoip_core::HandoffSourceDisposition;
    let (orch, streams, connections, adapter) = setup_shared_session_orchestrator(3).await;
    let (a, b, c) = (&streams[0], &streams[1], &streams[2]);
    let (ca, cb, cc) = (&connections[0], &connections[1], &connections[2]);
    let mut a_out = a.take_external_out();
    let mut b_out = b.take_external_out();
    let mut c_out = c.take_external_out();
    let bridge = orch
        .bridge_connections(ca.clone(), cb.clone())
        .await
        .expect("original bridge");
    a.inject(mk_frame(a.id(), 11)).await;
    expect_frame(&mut b_out, 11).await;

    let staged = orch
        .prepare_peer_handoff(
            bridge.clone(),
            ca.clone(),
            cc.clone(),
            bidirectional_plan(),
            Arc::new(SelectiveDataPolicy::default()),
        )
        .await
        .expect("stage");
    let receipt = orch
        .commit_peer_handoff_with_disposition(
            staged,
            Duration::from_secs(1),
            HandoffSourceDisposition::End(AdapterEndReason::Normal),
        )
        .await
        .expect("commit");
    assert_eq!(receipt.source, *cb);

    // The retained Connection hears the target immediately, before and
    // after the source is ended.
    a.inject(mk_frame(a.id(), 12)).await;
    c.inject(mk_frame(c.id(), 13)).await;
    expect_frame(&mut c_out, 12).await;
    expect_frame(&mut a_out, 13).await;

    tokio::time::timeout(Duration::from_secs(2), async {
        while !adapter.ended().contains(cb) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the source was ended");
    orch.drain_connection_lifecycle_tasks().await;
    assert_eq!(
        adapter.ended().iter().filter(|id| *id == cb).count(),
        1,
        "the source is ended exactly once"
    );
    assert!(
        !adapter.ended().iter().any(|id| id == ca || id == cc),
        "only the source is ended"
    );

    a.inject(mk_frame(a.id(), 14)).await;
    c.inject(mk_frame(c.id(), 15)).await;
    expect_frame(&mut c_out, 14).await;
    expect_frame(&mut a_out, 15).await;
    expect_silence(&mut b_out).await;
    assert_eq!(
        active_bridge_count(&orch),
        1,
        "the replacement bridge stays"
    );

    orch.unbridge_connections(receipt.bridge_id)
        .await
        .expect("cleanup");
    orch.drain_connection_lifecycle_tasks().await;
}

#[tokio::test]
async fn handoff_with_keep_disposition_or_a_failed_commit_leaves_the_source_up() {
    use rvoip_core::HandoffSourceDisposition;
    let (orch, _streams, connections, adapter) = setup_shared_session_orchestrator(4).await;
    let (ca, cb, cc, cd) = (
        &connections[0],
        &connections[1],
        &connections[2],
        &connections[3],
    );
    let bridge = orch
        .bridge_connections(ca.clone(), cb.clone())
        .await
        .expect("original bridge");
    let staged = orch
        .prepare_peer_handoff(
            bridge.clone(),
            ca.clone(),
            cc.clone(),
            bidirectional_plan(),
            Arc::new(SelectiveDataPolicy::default()),
        )
        .await
        .expect("stage");
    let receipt = orch
        .commit_peer_handoff_with_disposition(
            staged,
            Duration::from_secs(1),
            HandoffSourceDisposition::Keep,
        )
        .await
        .expect("commit");

    // A losing contender must not end its source.
    let losing = orch
        .prepare_peer_handoff(
            receipt.bridge_id.clone(),
            ca.clone(),
            cd.clone(),
            bidirectional_plan(),
            Arc::new(SelectiveDataPolicy::default()),
        )
        .await
        .expect("stage a contender");
    let winner = orch
        .replace_bridge_destination(
            receipt.bridge_id.clone(),
            ca.clone(),
            cc.clone(),
            cb.clone(),
        )
        .await
        .expect("winner");
    assert!(orch
        .commit_peer_handoff_with_disposition(
            losing,
            Duration::from_secs(1),
            HandoffSourceDisposition::End(AdapterEndReason::Normal),
        )
        .await
        .is_err());
    orch.drain_connection_lifecycle_tasks().await;
    assert!(adapter.ended().is_empty(), "no Connection was ended");

    orch.unbridge_connections(winner.bridge_id)
        .await
        .expect("cleanup");
    orch.drain_connection_lifecycle_tasks().await;
}

/// Connections bound to one real Session. `owners[i]` picks the participant
/// of Connection `i`, so tests can make two Connections one participant.
async fn setup_participant_session_orchestrator(
    owners: &[usize],
) -> (
    Arc<Orchestrator>,
    Vec<Arc<MockMediaStream>>,
    Vec<ConnectionId>,
    Arc<MockAdapter>,
) {
    let adapter = MockAdapter::new(Transport::Quic);
    let connections = owners
        .iter()
        .map(|_| ConnectionId::new())
        .collect::<Vec<_>>();
    let streams = owners
        .iter()
        .map(|_| MockMediaStream::new(DEFAULT_TEST_CODEC))
        .collect::<Vec<_>>();
    for (connection_id, stream) in connections.iter().zip(&streams) {
        adapter.register_connection(connection_id.clone(), Arc::clone(stream));
    }
    let orchestrator = Orchestrator::new(Config::default());
    orchestrator
        .register(adapter.clone() as Arc<dyn ConnectionAdapter>)
        .expect("register adapter");
    let conversation = orchestrator
        .open_conversation(
            rvoip_core::ids::TenantId::new(),
            rvoip_core::conversation::ConversationPolicy::default(),
            std::collections::HashMap::new(),
        )
        .await
        .expect("conversation");
    let session = orchestrator
        .start_session(
            conversation,
            rvoip_core::session::SessionMedium::Voice,
            vec![],
        )
        .await
        .expect("session");
    let participants = (0..=owners.iter().copied().max().unwrap_or(0))
        .map(|_| ParticipantId::new())
        .collect::<Vec<_>>();
    for (connection_id, owner) in connections.iter().zip(owners) {
        adapter
            .announce(connection_id.clone(), session.clone())
            .await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while orchestrator
                .route_inbound_connection(
                    connection_id.clone(),
                    rvoip_core::commands::InboundAction::Accept {
                        session_id: session.clone(),
                        participant_id: participants[*owner].clone(),
                    },
                )
                .await
                .is_err()
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("Connection bound to the Session");
    }
    (orchestrator, streams, connections, adapter)
}

/// Counts ASR pushes per Connection.
#[derive(Default)]
struct PerConnectionAsr {
    pushed: Arc<StdMutex<std::collections::HashMap<ConnectionId, usize>>>,
}

struct PerConnectionStream {
    connection_id: ConnectionId,
    pushed: Arc<StdMutex<std::collections::HashMap<ConnectionId, usize>>>,
}

#[async_trait]
impl AsrStream for PerConnectionStream {
    async fn push(&self, _frame: MediaFrame) -> rvoip_core::error::Result<()> {
        *self
            .pushed
            .lock()
            .unwrap()
            .entry(self.connection_id.clone())
            .or_default() += 1;
        Ok(())
    }
    async fn next(&self) -> Option<AsrResult> {
        std::future::pending().await
    }
    async fn close(&self) -> rvoip_core::error::Result<()> {
        Ok(())
    }
}

#[async_trait]
impl AsrProvider for PerConnectionAsr {
    async fn open_stream(
        &self,
        connection_id: ConnectionId,
        _config: AsrConfig,
    ) -> rvoip_core::error::Result<Box<dyn AsrStream>> {
        Ok(Box::new(PerConnectionStream {
            connection_id,
            pushed: Arc::clone(&self.pushed),
        }))
    }
}

impl PerConnectionAsr {
    fn pushed(&self, connection_id: &ConnectionId) -> usize {
        self.pushed
            .lock()
            .unwrap()
            .get(connection_id)
            .copied()
            .unwrap_or(0)
    }
}

/// Record, transcribe and listen to `observed`, hand `retained`'s bridge
/// from `source` to `target`, and return what each observer received from
/// frames injected on `source` and `target` after the commit.
async fn observe_across_handoff(owners: &[usize]) -> (Vec<u8>, usize, usize, Vec<u8>) {
    let (orch, streams, connections, _adapter) =
        setup_participant_session_orchestrator(owners).await;
    let (b, c) = (&streams[1], &streams[2]);
    let (ca, cb, cc) = (&connections[0], &connections[1], &connections[2]);
    let recording = Arc::new(VecRecordingSink::new("memory:rec/follow"));
    orch.register_recording_sink("follow", recording.clone());
    let asr = Arc::new(PerConnectionAsr::default());
    orch.register_asr_provider("follow", asr.clone());
    let bridge = orch
        .bridge_connections(ca.clone(), cb.clone())
        .await
        .expect("original bridge");
    let recording_id = orch
        .start_recording(RecordingTarget::Connection(cb.clone()), "follow")
        .await
        .expect("record the source");
    let transcription_id = orch
        .start_transcription(RecordingTarget::Connection(cb.clone()), "follow")
        .await
        .expect("transcribe the source");
    let listener_id = orch
        .attach_listener(
            ListenerTarget::Connection(cb.clone()),
            ListenerSink::Channel,
        )
        .expect("listen to the source");
    let mut heard = orch
        .listener_channel(&listener_id)
        .expect("listener channel");

    let staged = orch
        .prepare_peer_handoff(
            bridge,
            ca.clone(),
            cc.clone(),
            bidirectional_plan(),
            Arc::new(SelectiveDataPolicy::default()),
        )
        .await
        .expect("stage");
    let receipt = orch
        .commit_peer_handoff_with_timeout_and_receipt(staged, Duration::from_secs(1))
        .await
        .expect("commit");

    // Let the background move settle, then speak on both devices.
    tokio::time::sleep(Duration::from_millis(200)).await;
    b.inject(mk_frame(b.id(), 21)).await;
    c.inject(mk_frame(c.id(), 22)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let mut listened = Vec::new();
    while let Ok(frame) = heard.try_recv() {
        listened.push(frame.payload[0]);
    }
    let pushed_source = asr.pushed(cb);
    let pushed_target = asr.pushed(cc);
    orch.stop_transcription(transcription_id)
        .await
        .expect("transcription still live");
    let recorded = orch
        .stop_recording(recording_id)
        .await
        .expect("recording still live");
    let _ = recorded;
    let written = recording.bytes();
    orch.unbridge_connections(receipt.bridge_id)
        .await
        .expect("cleanup");
    orch.drain_connection_lifecycle_tasks().await;
    (written, pushed_source, pushed_target, listened)
}

#[tokio::test]
async fn same_participant_handoff_moves_connection_observers_to_the_new_connection() {
    // a is one participant; b and c are two devices of another.
    let (recorded, pushed_source, pushed_target, listened) =
        observe_across_handoff(&[0, 1, 1]).await;
    assert_eq!(
        recorded,
        vec![22],
        "recording follows to the new device only"
    );
    assert_eq!(
        (pushed_source, pushed_target),
        (0, 1),
        "transcription follows"
    );
    assert_eq!(listened, vec![22], "listener follows");
}

#[tokio::test]
async fn different_participant_handoff_leaves_connection_observers_on_the_source() {
    let (recorded, pushed_source, pushed_target, listened) =
        observe_across_handoff(&[0, 1, 2]).await;
    assert_eq!(recorded, vec![21], "recording stays on the source");
    assert_eq!(
        (pushed_source, pushed_target),
        (1, 0),
        "transcription stays"
    );
    assert_eq!(listened, vec![21], "listener stays");
}

#[tokio::test]
async fn a_listener_attached_just_before_a_handoff_commit_still_follows() {
    // a is one participant; b and c are two devices of another.
    let (orch, streams, connections, _adapter) =
        setup_participant_session_orchestrator(&[0, 1, 1]).await;
    let c = &streams[2];
    let (ca, cb, cc) = (&connections[0], &connections[1], &connections[2]);
    let bridge = orch
        .bridge_connections(ca.clone(), cb.clone())
        .await
        .expect("original bridge");
    let staged = orch
        .prepare_peer_handoff(
            bridge,
            ca.clone(),
            cc.clone(),
            bidirectional_plan(),
            Arc::new(SelectiveDataPolicy::default()),
        )
        .await
        .expect("stage");

    // Attach and commit without yielding, so the commit lands before the
    // listener's task has tapped the source.
    let listener_id = orch
        .attach_listener(
            ListenerTarget::Connection(cb.clone()),
            ListenerSink::Channel,
        )
        .expect("listen to the source");
    let mut heard = orch
        .listener_channel(&listener_id)
        .expect("listener channel");
    let receipt = orch
        .commit_peer_handoff_with_receipt(staged)
        .expect("commit");

    tokio::time::sleep(Duration::from_millis(200)).await;
    c.inject(mk_frame(c.id(), 22)).await;
    let frame = tokio::time::timeout(Duration::from_secs(2), heard.recv())
        .await
        .expect("the listener hears the new device")
        .expect("the listener is still attached");
    assert_eq!(frame.payload[0], 22);

    orch.detach(rvoip_core::commands::AttachmentRef::Listener(listener_id))
        .await
        .expect("listener still live");
    orch.unbridge_connections(receipt.bridge_id)
        .await
        .expect("cleanup");
    orch.drain_connection_lifecycle_tasks().await;
}

#[cfg(feature = "vcon")]
#[tokio::test]
async fn provenance_shows_one_span_per_device_after_a_same_participant_handoff() {
    let (orch, _streams, connections, _adapter) =
        setup_participant_session_orchestrator(&[0, 1, 1]).await;
    let (ca, cb, cc) = (&connections[0], &connections[1], &connections[2]);
    let session_id = orch.session_of(cb).expect("session");
    let participant = orch
        .session(&session_id)
        .expect("session")
        .read()
        .unwrap()
        .connections
        .get(cb)
        .expect("source in session")
        .participant_id
        .clone();
    orch.register_recording_sink(
        "provenance",
        Arc::new(VecRecordingSink::new("memory:rec/provenance")),
    );
    let bridge = orch
        .bridge_connections(ca.clone(), cb.clone())
        .await
        .expect("original bridge");
    let recording_id = orch
        .start_recording(RecordingTarget::Connection(cb.clone()), "provenance")
        .await
        .expect("record the source");
    let staged = orch
        .prepare_peer_handoff(
            bridge,
            ca.clone(),
            cc.clone(),
            bidirectional_plan(),
            Arc::new(SelectiveDataPolicy::default()),
        )
        .await
        .expect("stage");
    orch.commit_peer_handoff_with_timeout_and_receipt(staged, Duration::from_secs(1))
        .await
        .expect("commit");
    tokio::time::sleep(Duration::from_millis(200)).await;

    let mut events = orch.subscribe_events();
    orch.end_session(session_id.clone(), AdapterEndReason::Normal)
        .await
        .expect("end session");
    let mut spans = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while spans.len() < 2 {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("both spans arrive")
            .expect("event channel open");
        if let Event::RecordingParticipantProvenance {
            recording_id: id,
            participant_id,
            connection_id,
            started_at,
            ended_at,
            ..
        } = event
        {
            assert_eq!(id, recording_id);
            assert_eq!(participant_id, participant, "same participant throughout");
            spans.push((connection_id, started_at, ended_at));
        }
    }
    spans.sort_by_key(|(_, started_at, _)| *started_at);
    assert_eq!(spans[0].0, *cb, "the old device first");
    let source_ended = spans[0].2.expect("the old device's span ended");
    assert_eq!(spans[1].0, *cc, "then the new device");
    // The new device is tapped before the old one's queued frames drain,
    // so the two spans may overlap briefly; the old one still ends.
    assert!(
        source_ended >= spans[0].1,
        "the old device's span ends after it starts"
    );
    assert!(spans[1].2.is_none(), "the recording was still running");
}

/// Ending one Session hangs up its own call only. A call in another Session
/// that was bridged to it stays up, unbridged.
#[tokio::test]
async fn ending_a_session_leaves_the_other_sessions_bridged_call_up() {
    let (orch, _stream_a, _stream_b, ours, theirs, adapter) =
        setup_two_connection_orchestrator_with_adapter(DEFAULT_TEST_CODEC, DEFAULT_TEST_CODEC)
            .await;
    let conversation = orch
        .open_conversation(
            rvoip_core::ids::TenantId::new(),
            rvoip_core::conversation::ConversationPolicy::default(),
            std::collections::HashMap::new(),
        )
        .await
        .expect("conversation");
    let mut sessions = Vec::new();
    for connection in [&ours, &theirs] {
        let session = orch
            .start_session(
                conversation.clone(),
                rvoip_core::session::SessionMedium::Voice,
                vec![],
            )
            .await
            .expect("session");
        orch.route_inbound_connection(
            connection.clone(),
            rvoip_core::commands::InboundAction::Accept {
                session_id: session.clone(),
                participant_id: ParticipantId::new(),
            },
        )
        .await
        .expect("accept");
        sessions.push(session);
    }
    orch.bridge_connections(ours.clone(), theirs.clone())
        .await
        .expect("bridge");
    let mut events = orch.subscribe_events();

    let report = orch
        .end_session(sessions[0].clone(), AdapterEndReason::Normal)
        .await
        .expect("end session");
    assert_eq!(report.connections.len(), 1);
    assert_eq!(*adapter.ended.lock().unwrap(), vec![ours.clone()]);
    adapter.announce_end(ours.clone()).await;
    wait_for_active_bridge_count(&orch, 0).await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert!(orch.connection_transport(&theirs).is_ok());
    assert_eq!(orch.session_of(&theirs), Some(sessions[1].clone()));
    let (mut unbridged, mut ended) = (0, Vec::new());
    while let Ok(event) = events.try_recv() {
        match event {
            Event::ConnectionsUnbridged { .. } => unbridged += 1,
            Event::SessionEnded { session_id, .. } => ended.push(session_id),
            _ => {}
        }
    }
    assert_eq!(unbridged, 1);
    assert_eq!(ended, vec![sessions[0].clone()]);
}

// =====================================================================
// Dual-leg transcription (spec v1 first slice)
// =====================================================================

mod dual_transcription_tests {
    use super::*;
    use chrono::Utc;
    use rvoip_core::transcription::{
        CallAssignmentSource, CurrentAssignment, DualTranscriptionService, MapAssignmentSource,
        RunState, StartErrorCode, StartOutcome, StartRequest, TranscriptionEvent,
        TranscriptionEventSink,
    };
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::sync::Mutex as StdMutex;
    use tokio::sync::Notify;

    // --- deterministic scripted ASR -------------------------------------

    struct ScriptedStream {
        #[allow(dead_code)]
        connection: ConnectionId,
        results: StdMutex<VecDeque<AsrResult>>,
        notify: Notify,
        closed_notify: Notify,
        closed: AtomicBool,
        fail_next: AtomicBool,
        fail_push: AtomicBool,
        push_error: StdMutex<Option<String>>,
        reject_empty: AtomicBool,
        block_push: AtomicBool,
        push_entered: AtomicBool,
        push_release: Notify,
        pushes: AtomicUsize,
    }

    impl ScriptedStream {
        fn new(connection: ConnectionId) -> Arc<Self> {
            Arc::new(Self {
                connection,
                results: StdMutex::new(VecDeque::new()),
                notify: Notify::new(),
                closed_notify: Notify::new(),
                closed: AtomicBool::new(false),
                fail_next: AtomicBool::new(false),
                fail_push: AtomicBool::new(false),
                push_error: StdMutex::new(None),
                reject_empty: AtomicBool::new(false),
                block_push: AtomicBool::new(false),
                push_entered: AtomicBool::new(false),
                push_release: Notify::new(),
                pushes: AtomicUsize::new(0),
            })
        }

        fn push_result(&self, result: AsrResult) {
            self.results.lock().unwrap().push_back(result);
            self.notify.notify_waiters();
        }

        fn fail_now(&self) {
            self.fail_next.store(true, Ordering::SeqCst);
            self.notify.notify_waiters();
        }

        fn fail_pushes(&self) {
            self.fail_push.store(true, Ordering::SeqCst);
        }

        /// Fail every push with an adapter error carrying `message`, the way a
        /// real provider's error text would reach rvoip.
        fn fail_pushes_with(&self, message: &str) {
            *self.push_error.lock().unwrap() = Some(message.to_string());
        }

        /// Refuse empty payloads the way a strict provider would.
        fn reject_empty_payloads(&self) {
            self.reject_empty.store(true, Ordering::SeqCst);
        }

        fn block_pushes(&self) {
            self.block_push.store(true, Ordering::SeqCst);
        }

        fn pushes(&self) -> usize {
            self.pushes.load(Ordering::SeqCst)
        }

        fn is_closed(&self) -> bool {
            self.closed.load(Ordering::SeqCst)
        }

        async fn feed(&self, frame: MediaFrame) -> rvoip_core::error::Result<()> {
            self.pushes.fetch_add(1, Ordering::SeqCst);
            if self.reject_empty.load(Ordering::SeqCst) && frame.payload.is_empty() {
                return Err(RvoipError::AdmissionRejected("empty audio payload"));
            }
            if let Some(message) = self.push_error.lock().unwrap().clone() {
                return Err(RvoipError::Adapter(message));
            }
            if self.fail_push.load(Ordering::SeqCst) {
                return Err(RvoipError::AdmissionRejected("scripted asr push failure"));
            }
            if self.block_push.load(Ordering::SeqCst) {
                self.push_entered.store(true, Ordering::SeqCst);
                self.push_release.notified().await;
            }
            Ok(())
        }

        async fn next_result(&self) -> Option<AsrResult> {
            loop {
                if self.fail_next.load(Ordering::SeqCst) {
                    return None;
                }
                if let Some(result) = self.results.lock().unwrap().pop_front() {
                    return Some(result);
                }
                if self.closed.load(Ordering::SeqCst) {
                    return None;
                }
                tokio::select! {
                    _ = self.notify.notified() => {}
                    _ = self.closed_notify.notified() => return None,
                }
            }
        }

        async fn close_stream(&self) -> rvoip_core::error::Result<()> {
            self.closed.store(true, Ordering::SeqCst);
            self.closed_notify.notify_waiters();
            self.push_release.notify_waiters();
            Ok(())
        }
    }

    struct SharedStream(Arc<ScriptedStream>);

    #[async_trait]
    impl AsrStream for SharedStream {
        async fn push(&self, frame: MediaFrame) -> rvoip_core::error::Result<()> {
            self.0.feed(frame).await
        }
        async fn next(&self) -> Option<AsrResult> {
            self.0.next_result().await
        }
        async fn close(&self) -> rvoip_core::error::Result<()> {
            self.0.close_stream().await
        }
    }

    #[derive(Default)]
    struct ScriptedAsrProvider {
        streams: StdMutex<HashMap<ConnectionId, Arc<ScriptedStream>>>,
        fail_open: StdMutex<HashSet<ConnectionId>>,
        hang_open: StdMutex<HashSet<ConnectionId>>,
        opens: StdMutex<usize>,
    }

    impl ScriptedAsrProvider {
        fn register(&self, connection: ConnectionId) -> Arc<ScriptedStream> {
            let stream = ScriptedStream::new(connection.clone());
            self.streams
                .lock()
                .unwrap()
                .insert(connection, Arc::clone(&stream));
            stream
        }

        fn fail_open(&self, connection: ConnectionId) {
            self.fail_open.lock().unwrap().insert(connection);
        }

        /// The provider accepts the open call and never answers it.
        fn hang_open(&self, connection: ConnectionId) {
            self.hang_open.lock().unwrap().insert(connection);
        }

        fn open_attempts(&self) -> usize {
            *self.opens.lock().unwrap()
        }
    }

    #[async_trait]
    impl AsrProvider for ScriptedAsrProvider {
        async fn open_stream(
            &self,
            conn: ConnectionId,
            _config: AsrConfig,
        ) -> rvoip_core::error::Result<Box<dyn AsrStream>> {
            *self.opens.lock().unwrap() += 1;
            if self.hang_open.lock().unwrap().contains(&conn) {
                return std::future::pending().await;
            }
            if self.fail_open.lock().unwrap().contains(&conn) {
                return Err(RvoipError::AdmissionRejected("scripted asr open failure"));
            }
            // A live pre-registered stream is reused (one session); after a
            // session closes it, a new open gets a fresh stream, like a real
            // provider. This keeps the second session of an operator change
            // independent from the retired one.
            let stream = {
                let mut streams = self.streams.lock().unwrap();
                match streams.get(&conn) {
                    Some(existing) if !existing.is_closed() => Arc::clone(existing),
                    _ => {
                        let stream = ScriptedStream::new(conn.clone());
                        streams.insert(conn.clone(), Arc::clone(&stream));
                        stream
                    }
                }
            };
            Ok(Box::new(SharedStream(stream)))
        }
    }

    // --- sink / helpers -------------------------------------------------

    struct TestSink {
        tx: mpsc::UnboundedSender<TranscriptionEvent>,
    }

    impl TestSink {
        fn pair() -> (Arc<Self>, mpsc::UnboundedReceiver<TranscriptionEvent>) {
            let (tx, rx) = mpsc::unbounded_channel();
            (Arc::new(Self { tx }), rx)
        }
    }

    impl TranscriptionEventSink for TestSink {
        fn emit(&self, event: TranscriptionEvent) {
            let _ = self.tx.send(event);
        }
    }

    fn request(call: &str, assignment: &str, profile: &str, key: &str) -> StartRequest {
        StartRequest {
            call_uuid: call.to_string(),
            assignment_id: assignment.to_string(),
            profile_id: profile.to_string(),
            idempotency_key: key.to_string(),
            peer_closed: None,
        }
    }

    fn result(text: &str, is_final: bool) -> AsrResult {
        AsrResult {
            stream_id: StreamId::new(),
            speaker: None,
            text: text.to_string(),
            confidence: 1.0,
            is_final,
        }
    }

    fn frame_at(stream: &MockMediaStream, timestamp: u32) -> MediaFrame {
        MediaFrame {
            stream_id: stream.id(),
            kind: StreamKind::Audio,
            payload: Bytes::from(vec![0x10u8; 160]),
            timestamp_rtp: timestamp,
            captured_at: Utc::now(),
            payload_type: Some(0),
        }
    }

    fn empty_frame_at(stream: &MockMediaStream, timestamp: u32) -> MediaFrame {
        MediaFrame {
            stream_id: stream.id(),
            kind: StreamKind::Audio,
            payload: Bytes::new(),
            timestamp_rtp: timestamp,
            captured_at: Utc::now(),
            payload_type: Some(0),
        }
    }

    fn tone_frame(stream: &MockMediaStream, timestamp: u32, value: u8) -> MediaFrame {
        MediaFrame {
            stream_id: stream.id(),
            kind: StreamKind::Audio,
            payload: Bytes::from(vec![value; 160]),
            timestamp_rtp: timestamp,
            captured_at: Utc::now(),
            payload_type: Some(0),
        }
    }

    async fn recv_event(
        rx: &mut mpsc::UnboundedReceiver<TranscriptionEvent>,
    ) -> TranscriptionEvent {
        tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("transcription event timeout")
            .expect("transcription sink closed")
    }

    async fn wait_for(
        rx: &mut mpsc::UnboundedReceiver<TranscriptionEvent>,
        predicate: impl Fn(&TranscriptionEvent) -> bool,
    ) -> TranscriptionEvent {
        loop {
            let event = recv_event(rx).await;
            if predicate(&event) {
                return event;
            }
        }
    }

    async fn assert_no_event(rx: &mut mpsc::UnboundedReceiver<TranscriptionEvent>) {
        match tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
            Err(_) => {}
            Ok(Some(event)) => panic!(
                "unexpected event after terminal: {} {:?}",
                event.kind(),
                event.wire_payload()
            ),
            Ok(None) => {}
        }
    }

    fn accepted(outcome: StartOutcome) -> rvoip_core::ids::TranscriptionId {
        match outcome {
            StartOutcome::Accepted { transcription_id } => transcription_id,
            StartOutcome::Existing { .. } => panic!("expected a fresh start"),
        }
    }

    async fn setup_bridged(
        call: &str,
        assignment: &str,
    ) -> (
        Arc<Orchestrator>,
        Arc<MockMediaStream>,
        Arc<MockMediaStream>,
        ConnectionId,
        ConnectionId,
        BridgeId,
        Arc<MockAdapter>,
        Arc<MapAssignmentSource>,
    ) {
        let (orch, stream_a, stream_b, conn_a, conn_b, adapter) =
            setup_two_connection_orchestrator_with_adapter("PCMU", "PCMU").await;
        let bridge = orch
            .bridge_connections(conn_a.clone(), conn_b.clone())
            .await
            .expect("bridge");
        let source = MapAssignmentSource::new();
        source.set(
            call,
            CurrentAssignment {
                assignment_id: assignment.to_string(),
                customer: conn_a.clone(),
                agent: conn_b.clone(),
                bridge_id: bridge.clone(),
            },
        );
        (
            orch, stream_a, stream_b, conn_a, conn_b, bridge, adapter, source,
        )
    }

    // --- tests ----------------------------------------------------------

    #[tokio::test]
    async fn two_speakers_segments_single_terminal_and_late_output_discarded() {
        let (orch, _sa, _sb, conn_a, conn_b, _bridge, _adapter, source) =
            setup_bridged("call-1", "as-1").await;
        let provider = Arc::new(ScriptedAsrProvider::default());
        let customer_asr = provider.register(conn_a.clone());
        let agent_asr = provider.register(conn_b.clone());
        let (sink, mut events) = TestSink::pair();
        let service = DualTranscriptionService::new(
            Arc::clone(&orch),
            source as Arc<dyn CallAssignmentSource>,
            provider as Arc<dyn AsrProvider>,
        );
        orch.set_provider_teardown_timeout(Duration::from_millis(500));

        let tid = accepted(
            service
                .start(request("call-1", "as-1", "p1", "k1"), sink)
                .await
                .expect("start"),
        );
        assert!(matches!(
            recv_event(&mut events).await,
            TranscriptionEvent::Started { .. }
        ));
        assert_eq!(service.status("call-1").state, RunState::Running.as_str());

        customer_asr.push_result(result("hello", false));
        customer_asr.push_result(result("hello.", true));
        agent_asr.push_result(result("hi", false));
        agent_asr.push_result(result("hi.", true));

        let mut seen = Vec::new();
        for _ in 0..4 {
            seen.push(recv_event(&mut events).await);
        }
        let mut last_seq = 1;
        for event in &seen {
            assert!(event.seq() > last_seq, "seq must be monotonic");
            last_seq = event.seq();
        }
        let customer_partial = seen
            .iter()
            .find_map(|event| match event {
                TranscriptionEvent::Partial(segment)
                    if segment.speaker == rvoip_core::transcription::Speaker::Customer =>
                {
                    Some(segment.clone())
                }
                _ => None,
            })
            .expect("customer partial");
        let customer_final = seen
            .iter()
            .find_map(|event| match event {
                TranscriptionEvent::Final(segment)
                    if segment.speaker == rvoip_core::transcription::Speaker::Customer =>
                {
                    Some(segment.clone())
                }
                _ => None,
            })
            .expect("customer final");
        let agent_final = seen
            .iter()
            .find_map(|event| match event {
                TranscriptionEvent::Final(segment)
                    if segment.speaker == rvoip_core::transcription::Speaker::Agent =>
                {
                    Some(segment.clone())
                }
                _ => None,
            })
            .expect("agent final");
        assert_eq!(customer_partial.text, "hello");
        assert_eq!(customer_partial.segment_id, 1);
        assert_eq!(customer_partial.revision, 0);
        assert_eq!(customer_final.text, "hello.");
        assert_eq!(customer_final.segment_id, 1);
        assert_eq!(customer_final.revision, 1);
        assert_eq!(agent_final.text, "hi.");
        assert_eq!(agent_final.segment_id, 1);

        let stopped = service.stop("call-1", tid.as_str()).await.expect("stop");
        assert!(stopped.stopped);
        assert!(matches!(
            recv_event(&mut events).await,
            TranscriptionEvent::Ended { .. }
        ));
        assert_eq!(service.status("call-1").state, RunState::Ended.as_str());

        // Late provider output is discarded after the single terminal.
        customer_asr.push_result(result("late", true));
        assert_no_event(&mut events).await;
    }

    #[tokio::test]
    async fn retry_concurrent_and_idempotency_conflict_are_distinct() {
        let (orch, _sa, _sb, conn_a, conn_b, _bridge, _adapter, source) =
            setup_bridged("call-2", "as-2").await;
        let provider = Arc::new(ScriptedAsrProvider::default());
        provider.register(conn_a.clone());
        provider.register(conn_b.clone());
        let (sink, mut events) = TestSink::pair();
        let service = DualTranscriptionService::new(
            Arc::clone(&orch),
            source as Arc<dyn CallAssignmentSource>,
            provider as Arc<dyn AsrProvider>,
        );
        orch.set_provider_teardown_timeout(Duration::from_millis(500));

        let tid = accepted(
            service
                .start(request("call-2", "as-2", "p1", "k2"), sink)
                .await
                .expect("start"),
        );
        let (_sink2, _events2) = TestSink::pair();
        let retry = service
            .start(request("call-2", "as-2", "p1", "k2"), _sink2)
            .await
            .expect("idempotent retry");
        assert!(matches!(
            retry,
            StartOutcome::Existing { transcription_id } if transcription_id == tid
        ));

        let conflict = service
            .start(request("call-2", "as-2", "other", "k2"), TestSink::pair().0)
            .await
            .expect_err("coherent key with different params must conflict");
        assert_eq!(conflict.code, StartErrorCode::Conflict);

        let active = service
            .start(request("call-2", "as-2", "p1", "k3"), TestSink::pair().0)
            .await
            .expect_err("second key while active");
        assert_eq!(active.code, StartErrorCode::AlreadyActive);

        assert!(matches!(
            recv_event(&mut events).await,
            TranscriptionEvent::Started { .. }
        ));
        service.stop("call-2", tid.as_str()).await.expect("stop");
    }

    #[tokio::test]
    async fn stale_assignment_and_no_bridge_are_distinct() {
        let (orch, _sa, _sb, conn_a, conn_b, bridge, _adapter, source) =
            setup_bridged("call-3", "as-current").await;
        let provider = Arc::new(ScriptedAsrProvider::default());
        provider.register(conn_a.clone());
        provider.register(conn_b.clone());
        let service = DualTranscriptionService::new(
            Arc::clone(&orch),
            source as Arc<dyn CallAssignmentSource>,
            provider as Arc<dyn AsrProvider>,
        );

        let stale = service
            .start(
                request("call-3", "as-old", "p1", "k-stale"),
                TestSink::pair().0,
            )
            .await
            .expect_err("stale assignment");
        assert_eq!(stale.code, StartErrorCode::StaleAssignment);

        orch.unbridge_connections(bridge.clone())
            .await
            .expect("unbridge");
        tokio::time::sleep(Duration::from_millis(50)).await;
        let no_bridge = service
            .start(
                request("call-3", "as-current", "p1", "k-nobridge"),
                TestSink::pair().0,
            )
            .await
            .expect_err("no bridge");
        assert_eq!(no_bridge.code, StartErrorCode::NoBridge);
    }

    #[tokio::test]
    async fn operator_change_ends_old_session_and_new_assignment_uses_new_id() {
        let (orch, _sa, _sb, conn_a, conn_b, old_bridge, adapter, source) =
            setup_bridged("call-4", "as-old").await;
        let session_id = orch.session_of(&conn_a).unwrap_or_else(SessionId::new);
        let provider = Arc::new(ScriptedAsrProvider::default());
        let old_agent_asr = provider.register(conn_b.clone());
        let old_customer_asr = provider.register(conn_a.clone());
        let (sink, mut events) = TestSink::pair();
        let source_for_service: Arc<dyn CallAssignmentSource> = source.clone();
        let provider_for_service: Arc<dyn AsrProvider> = provider.clone();
        let service = DualTranscriptionService::new(
            Arc::clone(&orch),
            source_for_service,
            provider_for_service,
        );
        orch.set_provider_teardown_timeout(Duration::from_millis(500));

        let old_tid = accepted(
            service
                .start(request("call-4", "as-old", "p1", "k-old"), sink)
                .await
                .expect("old start"),
        );
        assert!(matches!(
            recv_event(&mut events).await,
            TranscriptionEvent::Started { .. }
        ));

        // Operator change: detach the old agent leg and bridge a new one.
        orch.unbridge_connections(old_bridge)
            .await
            .expect("unbridge");
        let conn_c = ConnectionId::new();
        let stream_c = MockMediaStream::new("PCMU");
        adapter.register_connection(conn_c.clone(), Arc::clone(&stream_c));
        adapter.announce(conn_c.clone(), session_id).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        let new_bridge = orch
            .bridge_connections(conn_a.clone(), conn_c.clone())
            .await
            .expect("re-bridge");
        provider.register(conn_c.clone());
        source.set(
            "call-4",
            CurrentAssignment {
                assignment_id: "as-new".to_string(),
                customer: conn_a.clone(),
                agent: conn_c.clone(),
                bridge_id: new_bridge,
            },
        );

        let ended = wait_for(&mut events, |event| {
            matches!(event, TranscriptionEvent::Ended { .. })
        })
        .await;
        assert_eq!(ended.transcription_id(), &old_tid);
        // The retired session must finish closing its provider streams before
        // the next session opens fresh ones on the same legs.
        tokio::time::timeout(Duration::from_secs(2), async {
            while !(old_customer_asr.is_closed() && old_agent_asr.is_closed()) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("retired provider streams closed");

        let (sink2, mut events2) = TestSink::pair();
        let new_tid = accepted(
            service
                .start(request("call-4", "as-new", "p1", "k-new"), sink2)
                .await
                .expect("new start"),
        );
        assert_ne!(new_tid, old_tid);
        assert!(matches!(
            recv_event(&mut events2).await,
            TranscriptionEvent::Started { .. }
        ));

        // Output from the retired agent leg must never reach the new session.
        old_agent_asr.push_result(result("stale-agent", true));
        assert_no_event(&mut events2).await;
        service
            .stop("call-4", new_tid.as_str())
            .await
            .expect("stop");
    }

    #[tokio::test]
    async fn one_asr_failure_closes_both_and_emits_a_single_failed() {
        let (orch, stream_a, stream_b, conn_a, conn_b, bridge, _adapter, source) =
            setup_bridged("call-5", "as-5").await;
        let mut out_b = stream_b.take_external_out();
        let mut out_a = stream_a.take_external_out();
        let provider = Arc::new(ScriptedAsrProvider::default());
        let customer_asr = provider.register(conn_a.clone());
        let agent_asr = provider.register(conn_b.clone());
        let (sink, mut events) = TestSink::pair();
        let service =
            DualTranscriptionService::new(Arc::clone(&orch), source.clone(), provider.clone());
        orch.set_provider_teardown_timeout(Duration::from_millis(500));

        let _tid = accepted(
            service
                .start(request("call-5", "as-5", "p1", "k5"), sink)
                .await
                .expect("start"),
        );
        assert!(matches!(
            recv_event(&mut events).await,
            TranscriptionEvent::Started { .. }
        ));

        // Quantitative bidirectional audio through the real bridge before the
        // failure: distinct payloads must arrive in both directions.
        stream_a.inject(tone_frame(&stream_a, 0, 0xA1)).await;
        let a_to_b = tokio::time::timeout(Duration::from_secs(2), out_b.recv())
            .await
            .expect("A->B timeout")
            .expect("B out closed");
        assert_eq!(a_to_b.payload[0], 0xA1);
        stream_b.inject(tone_frame(&stream_b, 160, 0xB1)).await;
        let b_to_a = tokio::time::timeout(Duration::from_secs(2), out_a.recv())
            .await
            .expect("B->A timeout")
            .expect("A out closed");
        assert_eq!(b_to_a.payload[0], 0xB1);

        agent_asr.fail_now();
        let failed = wait_for(&mut events, |event| {
            matches!(event, TranscriptionEvent::Failed { .. })
        })
        .await;
        assert!(matches!(failed, TranscriptionEvent::Failed { .. }));
        assert_eq!(service.status("call-5").state, RunState::Failed.as_str());
        // The call itself is still active and bridged.
        assert_eq!(orch.bridge_id_for_connection(&conn_a), Some(bridge));

        // Audio still flows both ways after the single ASR failed.
        stream_a.inject(tone_frame(&stream_a, 320, 0xA2)).await;
        let a_to_b_after = tokio::time::timeout(Duration::from_secs(2), out_b.recv())
            .await
            .expect("A->B after failure timeout")
            .expect("B out closed");
        assert_eq!(a_to_b_after.payload[0], 0xA2);
        stream_b.inject(tone_frame(&stream_b, 480, 0xB2)).await;
        let b_to_a_after = tokio::time::timeout(Duration::from_secs(2), out_a.recv())
            .await
            .expect("B->A after failure timeout")
            .expect("A out closed");
        assert_eq!(b_to_a_after.payload[0], 0xB2);

        // No second terminal, and the healthy stream is closed.
        assert_no_event(&mut events).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while !customer_asr.is_closed() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("healthy ASR closed");
    }

    #[tokio::test]
    async fn stop_while_provider_push_is_blocked_still_terminates_and_closes() {
        let (orch, stream_a, _sb, conn_a, conn_b, _bridge, _adapter, source) =
            setup_bridged("call-6", "as-6").await;
        let provider = Arc::new(ScriptedAsrProvider::default());
        let customer_asr = provider.register(conn_a.clone());
        let agent_asr = provider.register(conn_b.clone());
        let (sink, mut events) = TestSink::pair();
        let service = DualTranscriptionService::new(
            Arc::clone(&orch),
            source as Arc<dyn CallAssignmentSource>,
            provider as Arc<dyn AsrProvider>,
        );
        orch.set_provider_teardown_timeout(Duration::from_millis(300));

        let tid = accepted(
            service
                .start(request("call-6", "as-6", "p1", "k6"), sink)
                .await
                .expect("start"),
        );
        assert!(matches!(
            recv_event(&mut events).await,
            TranscriptionEvent::Started { .. }
        ));
        customer_asr.block_pushes();
        stream_a.inject(frame_at(&stream_a, 0)).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while customer_asr.pushes() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("push entered");

        let stopped = service
            .stop("call-6", tid.as_str())
            .await
            .expect("stop must not hang on a blocked provider");
        assert!(stopped.stopped);
        assert!(matches!(
            recv_event(&mut events).await,
            TranscriptionEvent::Ended { .. }
        ));
        tokio::time::timeout(Duration::from_secs(2), async {
            while !(customer_asr.is_closed() && agent_asr.is_closed()) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("both ASR streams closed despite the blocked push");
    }

    #[tokio::test]
    async fn observable_audio_loss_emits_gap_with_stream_and_interval() {
        let (orch, stream_a, _sb, conn_a, conn_b, _bridge, _adapter, source) =
            setup_bridged("call-7", "as-7").await;
        let provider = Arc::new(ScriptedAsrProvider::default());
        provider.register(conn_a.clone());
        provider.register(conn_b.clone());
        let (sink, mut events) = TestSink::pair();
        let service = DualTranscriptionService::new(
            Arc::clone(&orch),
            source as Arc<dyn CallAssignmentSource>,
            provider as Arc<dyn AsrProvider>,
        );
        orch.set_provider_teardown_timeout(Duration::from_millis(500));

        let tid = accepted(
            service
                .start(request("call-7", "as-7", "p1", "k7"), sink)
                .await
                .expect("start"),
        );
        assert!(matches!(
            recv_event(&mut events).await,
            TranscriptionEvent::Started { .. }
        ));
        for timestamp in [0u32, 160, 320, 1_600] {
            stream_a.inject(frame_at(&stream_a, timestamp)).await;
        }
        let gap = wait_for(&mut events, |event| {
            matches!(event, TranscriptionEvent::Gap(_))
        })
        .await;
        match gap {
            TranscriptionEvent::Gap(gap) => {
                assert_eq!(gap.speaker, rvoip_core::transcription::Speaker::Customer);
                assert_eq!(gap.interval.precision, "rtp_timestamp");
                assert!(gap.interval.to_offset_ms >= gap.interval.from_offset_ms);
            }
            _ => unreachable!(),
        }
        service.stop("call-7", tid.as_str()).await.expect("stop");
    }

    #[tokio::test]
    async fn no_started_event_until_both_asrs_are_ready() {
        let (orch, _sa, _sb, conn_a, conn_b, _bridge, _adapter, source) =
            setup_bridged("call-8", "as-8").await;
        let provider = Arc::new(ScriptedAsrProvider::default());
        provider.register(conn_a.clone());
        provider.fail_open(conn_b.clone());
        let (sink, mut events) = TestSink::pair();
        let service =
            DualTranscriptionService::new(Arc::clone(&orch), source.clone(), provider.clone());
        orch.set_provider_teardown_timeout(Duration::from_millis(500));

        let _tid = accepted(
            service
                .start(request("call-8", "as-8", "p1", "k8"), sink)
                .await
                .expect("start"),
        );
        let first = recv_event(&mut events).await;
        assert!(
            matches!(first, TranscriptionEvent::Failed { .. }),
            "started must not fire before both ASRs are open"
        );
        assert_eq!(service.status("call-8").state, RunState::Failed.as_str());
        assert_no_event(&mut events).await;
    }

    #[tokio::test]
    async fn asr_push_failure_closes_both_and_emits_one_failed() {
        let (orch, _sa, stream_b, conn_a, conn_b, _bridge, _adapter, source) =
            setup_bridged("call-9", "as-9").await;
        let provider = Arc::new(ScriptedAsrProvider::default());
        let customer_asr = provider.register(conn_a.clone());
        let agent_asr = provider.register(conn_b.clone());
        let (sink, mut events) = TestSink::pair();
        let service =
            DualTranscriptionService::new(Arc::clone(&orch), source.clone(), provider.clone());
        orch.set_provider_teardown_timeout(Duration::from_millis(500));

        let _tid = accepted(
            service
                .start(request("call-9", "as-9", "p1", "k9"), sink)
                .await
                .expect("start"),
        );
        assert!(matches!(
            recv_event(&mut events).await,
            TranscriptionEvent::Started { .. }
        ));
        agent_asr.fail_pushes();
        stream_b.inject(frame_at(&stream_b, 0)).await;
        let failed = wait_for(&mut events, |event| {
            matches!(event, TranscriptionEvent::Failed { .. })
        })
        .await;
        assert!(matches!(failed, TranscriptionEvent::Failed { .. }));
        assert_eq!(service.status("call-9").state, RunState::Failed.as_str());
        tokio::time::timeout(Duration::from_secs(2), async {
            while !customer_asr.is_closed() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("healthy ASR closed");
        assert_no_event(&mut events).await;
    }

    #[tokio::test]
    async fn empty_payload_frames_are_skipped_before_the_provider() {
        let (orch, _sa, stream_b, conn_a, conn_b, _bridge, _adapter, source) =
            setup_bridged("call-e1", "as-e1").await;
        let provider = Arc::new(ScriptedAsrProvider::default());
        let _customer_asr = provider.register(conn_a.clone());
        let agent_asr = provider.register(conn_b.clone());
        // A strict provider would fail the session on an empty push.
        agent_asr.reject_empty_payloads();
        let (sink, mut events) = TestSink::pair();
        let service =
            DualTranscriptionService::new(Arc::clone(&orch), source.clone(), provider.clone());
        orch.set_provider_teardown_timeout(Duration::from_millis(500));

        let _tid = accepted(
            service
                .start(request("call-e1", "as-e1", "p1", "ke1"), sink)
                .await
                .expect("start"),
        );
        assert!(matches!(
            recv_event(&mut events).await,
            TranscriptionEvent::Started { .. }
        ));

        stream_b.inject(empty_frame_at(&stream_b, 0)).await;
        assert_no_event(&mut events).await;
        assert_eq!(
            agent_asr.pushes(),
            0,
            "an empty frame must not reach the provider"
        );
        assert_eq!(service.status("call-e1").state, RunState::Running.as_str());

        stream_b.inject(frame_at(&stream_b, 160)).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while agent_asr.pushes() < 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the real frame reaches the provider");
        assert_eq!(service.status("call-e1").state, RunState::Running.as_str());
        assert_no_event(&mut events).await;
    }

    #[tokio::test]
    async fn provider_push_error_detail_is_bounded_and_sanitized_for_the_observer() {
        let (orch, _sa, stream_b, conn_a, conn_b, _bridge, _adapter, source) =
            setup_bridged("call-e2", "as-e2").await;
        let provider = Arc::new(ScriptedAsrProvider::default());
        let _customer_asr = provider.register(conn_a.clone());
        let agent_asr = provider.register(conn_b.clone());
        let (sink, mut events) = TestSink::pair();
        let service =
            DualTranscriptionService::new(Arc::clone(&orch), source.clone(), provider.clone());
        orch.set_provider_teardown_timeout(Duration::from_millis(500));

        let _tid = accepted(
            service
                .start(request("call-e2", "as-e2", "p1", "ke2"), sink)
                .await
                .expect("start"),
        );
        assert!(matches!(
            recv_event(&mut events).await,
            TranscriptionEvent::Started { .. }
        ));
        let long_tail = "x".repeat(2_000);
        agent_asr.fail_pushes_with(&format!(
            "provider quota\r\n\texceeded\u{1b}[31m for profile {long_tail}"
        ));
        stream_b.inject(frame_at(&stream_b, 0)).await;

        let failed = wait_for(&mut events, |event| {
            matches!(event, TranscriptionEvent::Failed { .. })
        })
        .await;
        let wire = failed.wire_payload().to_string();
        assert!(
            wire.contains("asr_push_failed") && !wire.contains("quota"),
            "the UCTP wire keeps the stable reason and never carries provider text: {wire}"
        );
        let TranscriptionEvent::Failed { reason, detail, .. } = failed else {
            unreachable!("wait_for returned a Failed event");
        };
        assert_eq!(reason, "asr_push_failed", "the stable reason code is kept");
        let detail = detail.expect("the provider error text reaches the observer");
        assert!(
            detail.starts_with("provider quota exceeded"),
            "control characters become spaces: {detail:?}"
        );
        assert!(
            !detail.chars().any(char::is_control),
            "no control characters survive: {detail:?}"
        );
        assert!(
            detail.chars().count() <= 201,
            "bounded to 200 characters plus an ellipsis, got {}",
            detail.chars().count()
        );
        assert!(!detail.contains(&long_tail), "the long tail is cut");
    }

    // --- cross-session validation regressions ---------------------------

    /// Announce an inbound connection and bind it to `session` (retrying until
    /// the adapter event pump has registered it), so the orchestrator records
    /// the leg as a member of that Session.
    async fn announce_and_bind(
        orch: &Arc<Orchestrator>,
        adapter: &Arc<MockAdapter>,
        conn: ConnectionId,
        session: SessionId,
    ) {
        adapter.announce(conn.clone(), session.clone()).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while orch
                .route_inbound_connection(
                    conn.clone(),
                    rvoip_core::commands::InboundAction::Accept {
                        session_id: session.clone(),
                        participant_id: ParticipantId::new(),
                    },
                )
                .await
                .is_err()
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("connection bound to session");
    }

    /// One bridge whose two legs live in two different live Sessions (the
    /// gateway topology: SIP leg and WebRTC leg in separate Sessions).
    async fn setup_bridged_cross_session(
        call: &str,
        assignment: &str,
    ) -> (
        Arc<Orchestrator>,
        Arc<MockMediaStream>,
        Arc<MockMediaStream>,
        ConnectionId,
        ConnectionId,
        BridgeId,
        Arc<MockAdapter>,
        Arc<MapAssignmentSource>,
        SessionId,
        SessionId,
    ) {
        let adapter = MockAdapter::new(Transport::Quic);
        let conn_a = ConnectionId::new();
        let conn_b = ConnectionId::new();
        let stream_a = MockMediaStream::new("PCMU");
        let stream_b = MockMediaStream::new("PCMU");
        adapter.register_connection(conn_a.clone(), Arc::clone(&stream_a));
        adapter.register_connection(conn_b.clone(), Arc::clone(&stream_b));
        let orch = Orchestrator::new(Config::default());
        orch.register(adapter.clone() as Arc<dyn ConnectionAdapter>)
            .expect("register");
        let conversation_a = orch
            .open_conversation(
                rvoip_core::TenantId::new(),
                rvoip_core::conversation::ConversationPolicy::default(),
                HashMap::new(),
            )
            .await
            .expect("conversation a");
        let conversation_b = orch
            .open_conversation(
                rvoip_core::TenantId::new(),
                rvoip_core::conversation::ConversationPolicy::default(),
                HashMap::new(),
            )
            .await
            .expect("conversation b");
        let session_a = orch
            .start_session(
                conversation_a,
                rvoip_core::session::SessionMedium::Voice,
                vec![],
            )
            .await
            .expect("session a");
        let session_b = orch
            .start_session(
                conversation_b,
                rvoip_core::session::SessionMedium::Voice,
                vec![],
            )
            .await
            .expect("session b");
        announce_and_bind(&orch, &adapter, conn_a.clone(), session_a.clone()).await;
        announce_and_bind(&orch, &adapter, conn_b.clone(), session_b.clone()).await;
        let bridge = orch
            .bridge_connections(conn_a.clone(), conn_b.clone())
            .await
            .expect("bridge");
        let source = MapAssignmentSource::new();
        source.set(
            call,
            CurrentAssignment {
                assignment_id: assignment.to_string(),
                customer: conn_a.clone(),
                agent: conn_b.clone(),
                bridge_id: bridge.clone(),
            },
        );
        (
            orch, stream_a, stream_b, conn_a, conn_b, bridge, adapter, source, session_a, session_b,
        )
    }

    /// Both legs bridged inside one real live Session (the same-session path).
    async fn setup_bridged_same_session(
        call: &str,
        assignment: &str,
    ) -> (
        Arc<Orchestrator>,
        ConnectionId,
        ConnectionId,
        BridgeId,
        Arc<MapAssignmentSource>,
        SessionId,
    ) {
        let adapter = MockAdapter::new(Transport::Quic);
        let conn_a = ConnectionId::new();
        let conn_b = ConnectionId::new();
        adapter.register_connection(conn_a.clone(), MockMediaStream::new("PCMU"));
        adapter.register_connection(conn_b.clone(), MockMediaStream::new("PCMU"));
        let orch = Orchestrator::new(Config::default());
        orch.register(adapter.clone() as Arc<dyn ConnectionAdapter>)
            .expect("register");
        let conversation = orch
            .open_conversation(
                rvoip_core::TenantId::new(),
                rvoip_core::conversation::ConversationPolicy::default(),
                HashMap::new(),
            )
            .await
            .expect("conversation");
        let session = orch
            .start_session(
                conversation,
                rvoip_core::session::SessionMedium::Voice,
                vec![],
            )
            .await
            .expect("session");
        announce_and_bind(&orch, &adapter, conn_a.clone(), session.clone()).await;
        announce_and_bind(&orch, &adapter, conn_b.clone(), session.clone()).await;
        let bridge = orch
            .bridge_connections(conn_a.clone(), conn_b.clone())
            .await
            .expect("bridge");
        let source = MapAssignmentSource::new();
        source.set(
            call,
            CurrentAssignment {
                assignment_id: assignment.to_string(),
                customer: conn_a.clone(),
                agent: conn_b.clone(),
                bridge_id: bridge.clone(),
            },
        );
        (orch, conn_a, conn_b, bridge, source, session)
    }

    #[tokio::test]
    async fn cross_session_pair_on_one_bridge_starts_and_taps_both_legs() {
        let (orch, _sa, _sb, conn_a, conn_b, _bridge, _adapter, source, session_a, session_b) =
            setup_bridged_cross_session("call-x1", "as-x1").await;
        assert_ne!(session_a, session_b);
        assert_eq!(orch.session_of(&conn_a), Some(session_a));
        assert_eq!(orch.session_of(&conn_b), Some(session_b));

        let provider = Arc::new(ScriptedAsrProvider::default());
        let customer_asr = provider.register(conn_a.clone());
        let agent_asr = provider.register(conn_b.clone());
        let (sink, mut events) = TestSink::pair();
        let service = DualTranscriptionService::new(
            Arc::clone(&orch),
            source as Arc<dyn CallAssignmentSource>,
            provider as Arc<dyn AsrProvider>,
        );
        orch.set_provider_teardown_timeout(Duration::from_millis(500));

        let tid = accepted(
            service
                .start(request("call-x1", "as-x1", "p1", "kx1"), sink)
                .await
                .expect("cross-session start"),
        );
        assert!(matches!(
            recv_event(&mut events).await,
            TranscriptionEvent::Started { .. }
        ));

        // Both taps are live: each leg's own ASR sees its own audio.
        customer_asr.push_result(result("customer-x", false));
        agent_asr.push_result(result("agent-x", false));
        let mut speakers = HashSet::new();
        for _ in 0..2 {
            if let TranscriptionEvent::Partial(segment) = recv_event(&mut events).await {
                speakers.insert(format!("{:?}", segment.speaker));
            }
        }
        assert!(speakers.contains("Customer"), "customer tap active");
        assert!(speakers.contains("Agent"), "agent tap active");

        let stopped = service.stop("call-x1", tid.as_str()).await.expect("stop");
        assert!(stopped.stopped);
        assert!(matches!(
            recv_event(&mut events).await,
            TranscriptionEvent::Ended { .. }
        ));
        // Late output from either retired tap is discarded.
        customer_asr.push_result(result("late-customer", true));
        agent_asr.push_result(result("late-agent", true));
        assert_no_event(&mut events).await;
    }

    #[tokio::test]
    async fn same_session_pair_still_starts() {
        let (orch, conn_a, conn_b, _bridge, source, session) =
            setup_bridged_same_session("call-x2", "as-x2").await;
        assert_eq!(orch.session_of(&conn_a), Some(session.clone()));
        assert_eq!(orch.session_of(&conn_b), Some(session));

        let provider = Arc::new(ScriptedAsrProvider::default());
        provider.register(conn_a.clone());
        provider.register(conn_b.clone());
        let (sink, mut events) = TestSink::pair();
        let service = DualTranscriptionService::new(
            Arc::clone(&orch),
            source as Arc<dyn CallAssignmentSource>,
            provider as Arc<dyn AsrProvider>,
        );
        orch.set_provider_teardown_timeout(Duration::from_millis(500));

        let tid = accepted(
            service
                .start(request("call-x2", "as-x2", "p1", "kx2"), sink)
                .await
                .expect("same-session start"),
        );
        assert!(matches!(
            recv_event(&mut events).await,
            TranscriptionEvent::Started { .. }
        ));
        service.stop("call-x2", tid.as_str()).await.expect("stop");
        assert!(matches!(
            recv_event(&mut events).await,
            TranscriptionEvent::Ended { .. }
        ));
    }

    /// The claimed generation must be the bridge that *currently* owns both
    /// legs, not merely a pair that is bridged at all.
    #[tokio::test]
    async fn assignment_bridge_must_match_the_current_generation() {
        let (orch, _sa, _sb, conn_a, conn_b, _bridge, _adapter, source) =
            setup_bridged("call-x3", "as-x3").await;
        let mut forged = source.current("call-x3").expect("current");
        forged.bridge_id = BridgeId::new();
        source.set("call-x3", forged);

        let provider = Arc::new(ScriptedAsrProvider::default());
        provider.register(conn_a.clone());
        provider.register(conn_b.clone());
        let service = DualTranscriptionService::new(
            Arc::clone(&orch),
            source as Arc<dyn CallAssignmentSource>,
            provider as Arc<dyn AsrProvider>,
        );
        let err = service
            .start(request("call-x3", "as-x3", "p1", "kx3"), TestSink::pair().0)
            .await
            .expect_err("a different bridge generation must be refused");
        assert_eq!(err.code, StartErrorCode::NoBridge);
    }

    /// After a re-bridge the same two live legs are a *new* generation; a
    /// source still naming the retired one must not be accepted.
    #[tokio::test]
    async fn rebridged_pair_rejects_the_stale_generation() {
        let (orch, _sa, _sb, conn_a, conn_b, old_bridge, _adapter, source) =
            setup_bridged("call-x4", "as-x4").await;
        let stale = source.current("call-x4").expect("current");
        orch.unbridge_connections(old_bridge)
            .await
            .expect("unbridge");
        let new_bridge = orch
            .bridge_connections(conn_a.clone(), conn_b.clone())
            .await
            .expect("re-bridge");
        assert_ne!(new_bridge, stale.bridge_id);
        source.set("call-x4", stale);

        let provider = Arc::new(ScriptedAsrProvider::default());
        provider.register(conn_a.clone());
        provider.register(conn_b.clone());
        let service = DualTranscriptionService::new(
            Arc::clone(&orch),
            source as Arc<dyn CallAssignmentSource>,
            provider as Arc<dyn AsrProvider>,
        );
        let err = service
            .start(request("call-x4", "as-x4", "p1", "kx4"), TestSink::pair().0)
            .await
            .expect_err("stale generation must be refused");
        assert_eq!(err.code, StartErrorCode::NoBridge);
    }

    /// A leg can be attached while its own Session has already ended. The pair
    /// must be refused even though both Connections are still live.
    #[tokio::test]
    async fn ended_leg_session_is_rejected_while_legs_stay_live() {
        let (orch, _sa, _sb, conn_a, conn_b, _bridge, _adapter, source, _session_a, session_b) =
            setup_bridged_cross_session("call-x5", "as-x5").await;
        // Simulate an ended Session without tearing down its leg or bridge.
        orch.session(&session_b)
            .expect("agent session")
            .write()
            .expect("session lock")
            .state = rvoip_core::session::SessionState::Ended;

        let provider = Arc::new(ScriptedAsrProvider::default());
        provider.register(conn_a.clone());
        provider.register(conn_b.clone());
        let service = DualTranscriptionService::new(
            Arc::clone(&orch),
            source as Arc<dyn CallAssignmentSource>,
            provider as Arc<dyn AsrProvider>,
        );
        let err = service
            .start(request("call-x5", "as-x5", "p1", "kx5"), TestSink::pair().0)
            .await
            .expect_err("ended leg session must be refused");
        assert_eq!(err.code, StartErrorCode::NoBridge);
    }

    /// A->B operator change across Sessions: the old session ends once, its
    /// late output is discarded, and a fresh transcription gets a new id on the
    /// same `call_uuid` while the call stays bridged.
    #[tokio::test]
    async fn cross_session_operator_change_keeps_call_and_discards_late_output() {
        let (orch, _sa, _sb, conn_a, conn_b, old_bridge, adapter, source, _session_a, _session_b) =
            setup_bridged_cross_session("call-x6", "as-old").await;
        let provider = Arc::new(ScriptedAsrProvider::default());
        let old_customer_asr = provider.register(conn_a.clone());
        let old_agent_asr = provider.register(conn_b.clone());
        let (sink, mut events) = TestSink::pair();
        let service = DualTranscriptionService::new(
            Arc::clone(&orch),
            source.clone() as Arc<dyn CallAssignmentSource>,
            provider.clone() as Arc<dyn AsrProvider>,
        );
        orch.set_provider_teardown_timeout(Duration::from_millis(500));

        let old_tid = accepted(
            service
                .start(request("call-x6", "as-old", "p1", "k-old"), sink)
                .await
                .expect("old start"),
        );
        assert!(matches!(
            recv_event(&mut events).await,
            TranscriptionEvent::Started { .. }
        ));

        // Operator change: bridge the customer to a new agent leg in a third
        // Session, retiring the old cross-session bridge.
        orch.unbridge_connections(old_bridge)
            .await
            .expect("unbridge");
        let conn_c = ConnectionId::new();
        let stream_c = MockMediaStream::new("PCMU");
        adapter.register_connection(conn_c.clone(), Arc::clone(&stream_c));
        let conversation_c = orch
            .open_conversation(
                rvoip_core::TenantId::new(),
                rvoip_core::conversation::ConversationPolicy::default(),
                HashMap::new(),
            )
            .await
            .expect("conversation c");
        let session_c = orch
            .start_session(
                conversation_c,
                rvoip_core::session::SessionMedium::Voice,
                vec![],
            )
            .await
            .expect("session c");
        announce_and_bind(&orch, &adapter, conn_c.clone(), session_c).await;
        let new_bridge = orch
            .bridge_connections(conn_a.clone(), conn_c.clone())
            .await
            .expect("re-bridge");
        provider.register(conn_c.clone());
        source.set(
            "call-x6",
            CurrentAssignment {
                assignment_id: "as-new".to_string(),
                customer: conn_a.clone(),
                agent: conn_c.clone(),
                bridge_id: new_bridge.clone(),
            },
        );

        let ended = wait_for(&mut events, |event| {
            matches!(event, TranscriptionEvent::Ended { .. })
        })
        .await;
        assert_eq!(ended.transcription_id(), &old_tid);
        // A single old terminal: no second Ended/Failed for the retired id.
        assert_no_event(&mut events).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while !(old_customer_asr.is_closed() && old_agent_asr.is_closed()) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("retired provider streams closed");

        let (sink2, mut events2) = TestSink::pair();
        let new_tid = accepted(
            service
                .start(request("call-x6", "as-new", "p1", "k-new"), sink2)
                .await
                .expect("new start"),
        );
        assert_ne!(new_tid, old_tid);
        assert!(matches!(
            recv_event(&mut events2).await,
            TranscriptionEvent::Started { .. }
        ));

        // Output from either retired tap never reaches the new session.
        old_customer_asr.push_result(result("stale-customer", true));
        old_agent_asr.push_result(result("stale-agent", true));
        assert_no_event(&mut events2).await;
        // The call itself is still up on the new generation.
        assert_eq!(orch.bridge_id_for_connection(&conn_a), Some(new_bridge));
        service
            .stop("call-x6", new_tid.as_str())
            .await
            .expect("stop");
    }

    #[tokio::test]
    async fn peer_close_ends_the_run_its_starter_created_and_a_joined_retry_does_not_own_it() {
        let (orch, _sa, _sb, conn_a, conn_b, _bridge, _adapter, source) =
            setup_bridged("call-pc", "as-pc").await;
        let provider = Arc::new(ScriptedAsrProvider::default());
        let _customer_asr = provider.register(conn_a.clone());
        let _agent_asr = provider.register(conn_b.clone());
        let (sink, mut events) = TestSink::pair();
        let service =
            DualTranscriptionService::new(Arc::clone(&orch), source.clone(), provider.clone());

        let owner = tokio_util::sync::CancellationToken::new();
        let mut owner_request = request("call-pc", "as-pc", "p1", "kpc");
        owner_request.peer_closed = Some(owner.clone());
        accepted(service.start(owner_request, sink).await.expect("start"));
        assert!(matches!(
            recv_event(&mut events).await,
            TranscriptionEvent::Started { .. }
        ));

        // A retry with the same key from another peer joins the run. Its token
        // must not end the run.
        let joiner = tokio_util::sync::CancellationToken::new();
        let mut retry = request("call-pc", "as-pc", "p1", "kpc");
        retry.peer_closed = Some(joiner.clone());
        let (retry_sink, _retry_events) = TestSink::pair();
        let outcome = service.start(retry, retry_sink).await.expect("retry");
        assert!(matches!(outcome, StartOutcome::Existing { .. }));
        joiner.cancel();
        assert_no_event(&mut events).await;
        assert_eq!(service.status("call-pc").state, RunState::Running.as_str());

        // The starter's peer closing ends the run it created, with its reason.
        owner.cancel();
        let ended = wait_for(&mut events, |event| {
            matches!(event, TranscriptionEvent::Ended { .. })
        })
        .await;
        assert!(
            matches!(&ended, TranscriptionEvent::Ended { reason, .. } if reason == "peer_closed"),
            "unexpected terminal event: {ended:?}"
        );
        assert_eq!(service.status("call-pc").state, RunState::Ended.as_str());
    }

    #[tokio::test]
    async fn drain_ends_live_dual_runs_and_refuses_new_starts() {
        let (orch, _sa, _sb, conn_a, conn_b, _bridge, _adapter, source) =
            setup_bridged("call-dr", "as-dr").await;
        let provider = Arc::new(ScriptedAsrProvider::default());
        let _customer_asr = provider.register(conn_a.clone());
        let _agent_asr = provider.register(conn_b.clone());
        let (sink, mut events) = TestSink::pair();
        let service =
            DualTranscriptionService::new(Arc::clone(&orch), source.clone(), provider.clone());
        orch.set_provider_teardown_timeout(Duration::from_millis(500));

        accepted(
            service
                .start(request("call-dr", "as-dr", "p1", "kdr"), sink)
                .await
                .expect("start"),
        );
        assert!(matches!(
            recv_event(&mut events).await,
            TranscriptionEvent::Started { .. }
        ));

        assert_eq!(orch.drain_transcriptions().await, 0);
        let ended = wait_for(&mut events, |event| {
            matches!(event, TranscriptionEvent::Ended { .. })
        })
        .await;
        assert!(
            matches!(&ended, TranscriptionEvent::Ended { reason, .. } if reason == "shutdown"),
            "unexpected terminal event: {ended:?}"
        );
        assert_eq!(service.status("call-dr").state, RunState::Ended.as_str());

        let (late_sink, _late_events) = TestSink::pair();
        let refused = service
            .start(request("call-dr", "as-dr", "p1", "kdr-late"), late_sink)
            .await
            .expect_err("a draining service refuses new starts");
        assert_eq!(refused.code, StartErrorCode::Draining);
        assert_eq!(refused.code_u16(), 503);
    }

    #[tokio::test]
    async fn hung_stream_open_fails_the_run_within_the_teardown_timeout() {
        let (orch, _sa, _sb, conn_a, conn_b, _bridge, _adapter, source) =
            setup_bridged("call-ho", "as-ho").await;
        let provider = Arc::new(ScriptedAsrProvider::default());
        provider.hang_open(conn_a.clone());
        let _agent_asr = provider.register(conn_b.clone());
        let (sink, mut events) = TestSink::pair();
        let service =
            DualTranscriptionService::new(Arc::clone(&orch), source.clone(), provider.clone());
        orch.set_provider_teardown_timeout(Duration::from_millis(300));

        accepted(
            service
                .start(request("call-ho", "as-ho", "p1", "kho"), sink)
                .await
                .expect("start"),
        );
        let failed = wait_for(&mut events, |event| {
            matches!(event, TranscriptionEvent::Failed { .. })
        })
        .await;
        assert!(
            matches!(&failed, TranscriptionEvent::Failed { reason, .. } if reason == "asr_open_failed"),
            "unexpected terminal event: {failed:?}"
        );
        assert_eq!(service.status("call-ho").state, RunState::Failed.as_str());
    }

    #[tokio::test]
    async fn drain_does_not_wait_for_a_hung_stream_open() {
        let (orch, _sa, _sb, conn_a, conn_b, _bridge, _adapter, source) =
            setup_bridged("call-hd", "as-hd").await;
        let provider = Arc::new(ScriptedAsrProvider::default());
        provider.hang_open(conn_a.clone());
        let _agent_asr = provider.register(conn_b.clone());
        let (sink, _events) = TestSink::pair();
        let service =
            DualTranscriptionService::new(Arc::clone(&orch), source.clone(), provider.clone());
        orch.set_provider_teardown_timeout(Duration::from_secs(2));

        accepted(
            service
                .start(request("call-hd", "as-hd", "p1", "khd"), sink)
                .await
                .expect("start"),
        );
        // The run is inside the hung open before the drain begins.
        tokio::time::timeout(Duration::from_secs(2), async {
            while provider.open_attempts() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the run reached the provider open");

        assert_eq!(
            orch.drain_transcriptions().await,
            0,
            "a drain must end a run that is waiting in a provider open"
        );
    }
}
