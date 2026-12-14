//! Allocation budget per media frame for an active recording and a
//! Connection listener, in steady state.
//!
//! The observers' own per-frame work (the recording pump with its strict
//! pause fence, and the listener's forwarding loop) allocates nothing. The
//! graph routes a single-sink frame without allocating
//! (`rvoip_core::media_graph::route_source_frame`), and a sink that takes
//! frames through `RecordingSink::try_write_now` skips the boxed future of
//! the `#[async_trait]` `RecordingSink::write`. This test's sink does, so
//! both scenarios allocate nothing per frame.
//!
//! The budgets below are zero: an observer change that adds a per-frame
//! allocation fails this test.
//!
//! The counter is process-wide, so both scenarios run in one `#[test]`,
//! one after the other, each on its own runtime.

use bytes::Bytes;
use chrono::Utc;
use rvoip_core::adapter::{
    AdapterEvent, AdapterKind, ConnectionAdapter, ConnectionHandle, EndReason, OriginateRequest,
    RejectReason, SignatureHeaders, TransferTarget,
};
use rvoip_core::capability::{CapabilityDescriptor, CodecInfo, NegotiatedCodecs};
use rvoip_core::commands::{InboundAction, ListenerSink, ListenerTarget, RecordingTarget};
use rvoip_core::config::Config;
use rvoip_core::connection::{Connection, ConnectionState, Direction, Transport, TransportHandle};
use rvoip_core::conversation::ConversationPolicy;
use rvoip_core::error::{Result as RvResult, RvoipError};
use rvoip_core::identity::IdentityAssurance;
use rvoip_core::ids::{ConnectionId, ParticipantId, SessionId, StreamId, TenantId};
use rvoip_core::message::Message;
use rvoip_core::orchestrator::Orchestrator;
use rvoip_core::session::SessionMedium;
use rvoip_core::stream::{MediaFrame, MediaStream, QualitySnapshot, StreamKind};
use rvoip_harness::{RecordingArtifact, RecordingSink, RecordingWrite};
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

struct Counting;

static ALL: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALL.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALL.fetch_add(1, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

struct TestStream {
    id: StreamId,
    inbound_rx: Mutex<Option<mpsc::Receiver<MediaFrame>>>,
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
        self.inbound_rx.lock().unwrap().take().expect("once")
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

/// One audio stream per Connection; the test feeds each through its sender.
struct MultiStreamAdapter {
    inbound: Mutex<Option<mpsc::Receiver<AdapterEvent>>>,
    streams: Mutex<HashMap<ConnectionId, (Arc<TestStream>, mpsc::Sender<MediaFrame>)>>,
}

impl MultiStreamAdapter {
    fn stream(&self, connection_id: &ConnectionId) -> (Arc<TestStream>, mpsc::Sender<MediaFrame>) {
        let mut streams = self.streams.lock().unwrap();
        streams
            .entry(connection_id.clone())
            .or_insert_with(|| {
                let (in_tx, in_rx) = mpsc::channel(256);
                let (out_tx, out_rx) = mpsc::channel(64);
                (
                    Arc::new(TestStream {
                        id: StreamId::new(),
                        inbound_rx: Mutex::new(Some(in_rx)),
                        outbound_tx: out_tx,
                        _outbound_rx: Mutex::new(Some(out_rx)),
                    }),
                    in_tx,
                )
            })
            .clone()
    }
}

#[async_trait::async_trait]
impl ConnectionAdapter for MultiStreamAdapter {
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
    async fn streams(&self, connection_id: ConnectionId) -> RvResult<Vec<Arc<dyn MediaStream>>> {
        Ok(vec![self.stream(&connection_id).0 as Arc<dyn MediaStream>])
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

struct Call {
    orch: Arc<Orchestrator>,
    adapter: Arc<MultiStreamAdapter>,
    events: mpsc::Sender<AdapterEvent>,
    session_id: SessionId,
}

impl Call {
    async fn new() -> Self {
        let orch = Orchestrator::new(Config::default());
        let (events, rx) = mpsc::channel(16);
        let adapter = Arc::new(MultiStreamAdapter {
            inbound: Mutex::new(Some(rx)),
            streams: Mutex::new(HashMap::new()),
        });
        orch.register(adapter.clone()).unwrap();
        let conversation_id = orch
            .open_conversation(
                TenantId::new(),
                ConversationPolicy::default(),
                HashMap::new(),
            )
            .await
            .unwrap();
        let session_id = orch
            .start_session(conversation_id, SessionMedium::Voice, vec![])
            .await
            .unwrap();
        Self {
            orch,
            adapter,
            events,
            session_id,
        }
    }

    /// Admit one inbound Connection into the Session.
    async fn join(&self) -> ConnectionId {
        let connection_id = ConnectionId::new();
        let participant_id = ParticipantId::new();
        self.events
            .send(AdapterEvent::InboundConnection {
                connection: Connection {
                    id: connection_id.clone(),
                    session_id: self.session_id.clone(),
                    participant_id: participant_id.clone(),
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
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            match self
                .orch
                .route_inbound_connection(
                    connection_id.clone(),
                    InboundAction::Accept {
                        session_id: self.session_id.clone(),
                        participant_id: participant_id.clone(),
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
        connection_id
    }
}

/// A recording sink that only counts frames, on the non-blocking fast path.
struct CountingSink(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl RecordingSink for CountingSink {
    async fn write(&self, _frame: MediaFrame) -> RvResult<()> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    fn try_write_now(&self, _frame: MediaFrame) -> RecordingWrite {
        self.0.fetch_add(1, Ordering::Relaxed);
        RecordingWrite::Done(Ok(()))
    }
    async fn close(&self) -> RvResult<RecordingArtifact> {
        Ok(RecordingArtifact {
            url: "memory:rec/counting".into(),
            bytes_written: 0,
            duration_ms: 0,
            content_hash: String::new(),
        })
    }
}

const WARMUP: usize = 64;
const FRAMES: usize = 2_000;
const PACE: usize = 16;
/// Measured allocations per recorded frame; see the module docs.
const RECORDING_PER_FRAME_BUDGET: u64 = 0;
/// Measured allocations per listened frame; see the module docs.
const LISTENER_PER_FRAME_BUDGET: u64 = 0;
/// Background tasks (timers, runtime bookkeeping) may allocate a little.
const BACKGROUND_SLACK: u64 = 200;

fn budget(per_frame: u64) -> u64 {
    per_frame * FRAMES as u64 + BACKGROUND_SLACK
}

/// Frames for `connection_id`, built before measuring. `Bytes::from_static`
/// payloads clone without allocating.
fn frames(call: &Call, connection_id: &ConnectionId, count: usize) -> Vec<MediaFrame> {
    let (stream, _) = call.adapter.stream(connection_id);
    static PAYLOAD: [u8; 160] = [0x55; 160];
    (0..count)
        .map(|i| MediaFrame {
            stream_id: stream.id.clone(),
            kind: StreamKind::Audio,
            payload: Bytes::from_static(&PAYLOAD),
            timestamp_rtp: (i as u32) * 160,
            captured_at: Utc::now(),
            payload_type: Some(0),
        })
        .collect()
}

/// Warm the path up until frames flow (the observer's tap attaches in the
/// background, so the first frames may go nowhere), then feed `frames` to
/// `connection_id`, pacing on `delivered`, and return the process-wide
/// allocations made from the first measured frame until the last one was
/// delivered.
async fn measure(
    call: &Call,
    connection_id: &ConnectionId,
    delivered: &AtomicUsize,
    mut frames: Vec<MediaFrame>,
) -> u64 {
    let (_, sender) = call.adapter.stream(connection_id);
    let wait_for = |count: usize| async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while delivered.load(Ordering::Relaxed) < count {
            assert!(
                tokio::time::Instant::now() < deadline,
                "frames did not arrive: {} of {count}",
                delivered.load(Ordering::Relaxed)
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let measured = frames.split_off(WARMUP);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while delivered.load(Ordering::Relaxed) < WARMUP {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the observer never received frames"
        );
        for chunk in frames.chunks(PACE) {
            for frame in chunk {
                sender.send(frame.clone()).await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    // Let anything still queued from the warm-up land before measuring.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let base = delivered.load(Ordering::Relaxed);

    let before = ALL.load(Ordering::Relaxed);
    for (i, frame) in measured.into_iter().enumerate() {
        sender.send(frame).await.unwrap();
        // Pace below the graph's per-sink queue depth (25 frames by default),
        // so no queue on the way fills and drops a frame.
        if i % PACE == PACE - 1 {
            wait_for(base + i + 1).await;
        }
    }
    wait_for(base + FRAMES).await;
    ALL.load(Ordering::Relaxed) - before
}

async fn recording_allocations() -> u64 {
    let call = Call::new().await;
    let connection_id = call.join().await;
    let written = Arc::new(AtomicUsize::new(0));
    call.orch
        .register_recording_sink("counting", Arc::new(CountingSink(written.clone())));
    let recording_id = call
        .orch
        .start_recording(
            RecordingTarget::Connection(connection_id.clone()),
            "counting",
        )
        .await
        .unwrap();
    let frames = frames(&call, &connection_id, WARMUP + FRAMES);

    let allocations = measure(&call, &connection_id, &written, frames).await;
    call.orch.stop_recording(recording_id).await.unwrap();
    allocations
}

async fn listener_allocations() -> u64 {
    let call = Call::new().await;
    let connection_id = call.join().await;
    let listener_id = call
        .orch
        .attach_listener(
            ListenerTarget::Connection(connection_id.clone()),
            ListenerSink::Channel,
        )
        .unwrap();
    let mut heard = call
        .orch
        .listener_channel(&listener_id)
        .expect("listener channel");
    let received = Arc::new(AtomicUsize::new(0));
    let counter = received.clone();
    let reader = tokio::spawn(async move {
        while heard.recv().await.is_some() {
            counter.fetch_add(1, Ordering::Relaxed);
        }
    });
    let frames = frames(&call, &connection_id, WARMUP + FRAMES);

    let allocations = measure(&call, &connection_id, &received, frames).await;
    call.orch
        .detach(rvoip_core::commands::AttachmentRef::Listener(listener_id))
        .await
        .unwrap();
    reader.abort();
    allocations
}

fn run(scenario: impl std::future::Future<Output = u64>) -> u64 {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(scenario)
}

/// One test so that nothing else allocates while a scenario is measured.
#[test]
fn recording_and_listener_stay_within_their_allocation_budgets() {
    let recorded = run(recording_allocations());
    let listened = run(listener_allocations());
    eprintln!(
        "per frame: recording {:.2}, listener {:.2}",
        recorded as f64 / FRAMES as f64,
        listened as f64 / FRAMES as f64
    );
    let recording_budget = budget(RECORDING_PER_FRAME_BUDGET);
    assert!(
        recorded <= recording_budget,
        "{recorded} allocations for {FRAMES} recorded frames; budget {recording_budget}"
    );
    let listener_budget = budget(LISTENER_PER_FRAME_BUDGET);
    assert!(
        listened <= listener_budget,
        "{listened} allocations for {FRAMES} listened frames; budget {listener_budget}"
    );
}
