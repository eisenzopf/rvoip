//! Allocation count of `Orchestrator::fanout_frame` to plain subscriber
//! streams, in steady state.
//!
//! Once each subscriber's stream is resolved (on the first frame), fan-out
//! reads a shared subscriber snapshot and the cached stream per subscriber,
//! and allocates nothing of its own. The one allocation left per subscriber
//! per frame is the `MediaFrame` clone handed to that subscriber: its
//! `StreamId` is a `String`. The payload is a `Bytes`, whose clone shares
//! the buffer.
//!
//! The counter is process-wide, so the measurement lives in a single
//! `#[test]` in its own target, on a current-thread runtime.

use bytes::Bytes;
use chrono::Utc;
use rvoip_core::adapter::{
    AdapterEvent, AdapterKind, ConnectionAdapter, ConnectionHandle, EndReason, OriginateRequest,
    RejectReason, SignatureHeaders, TransferTarget,
};
use rvoip_core::capability::{CapabilityDescriptor, CodecInfo, NegotiatedCodecs};
use rvoip_core::config::Config;
use rvoip_core::connection::{Connection, ConnectionState, Direction, Transport, TransportHandle};
use rvoip_core::error::{Result, RvoipError};
use rvoip_core::identity::IdentityAssurance;
use rvoip_core::ids::{ConnectionId, ParticipantId, SessionId, StreamId};
use rvoip_core::message::Message;
use rvoip_core::orchestrator::Orchestrator;
use rvoip_core::stream::{MediaFrame, MediaStream, QualitySnapshot, StreamKind};
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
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

/// A subscriber-side stream; the test drains its `frames_out` queue.
struct SubscriberStream {
    id: StreamId,
    out_tx: mpsc::Sender<MediaFrame>,
}

#[async_trait::async_trait]
impl MediaStream for SubscriberStream {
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
        Direction::Outbound
    }
    fn frames_in(&self) -> mpsc::Receiver<MediaFrame> {
        let (_, rx) = mpsc::channel(1);
        rx
    }
    fn frames_out(&self) -> mpsc::Sender<MediaFrame> {
        self.out_tx.clone()
    }
    fn quality_snapshot(&self) -> QualitySnapshot {
        QualitySnapshot::default()
    }
    async fn close(self: Arc<Self>) -> Result<()> {
        Ok(())
    }
}

/// An adapter without per-subscription streams (the default
/// `allocate_subscriber_stream`), so fan-out caches each subscriber's
/// first audio stream.
struct PlainAdapter {
    streams: Mutex<HashMap<ConnectionId, Arc<dyn MediaStream>>>,
    inbound: Mutex<Option<mpsc::Receiver<AdapterEvent>>>,
}

#[async_trait::async_trait]
impl ConnectionAdapter for PlainAdapter {
    fn transport(&self) -> Transport {
        Transport::Sip
    }
    fn kind(&self) -> AdapterKind {
        AdapterKind::Substrate
    }
    async fn originate(&self, _: OriginateRequest) -> Result<ConnectionHandle> {
        Err(RvoipError::NotImplemented("originate"))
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
    async fn streams(&self, conn: ConnectionId) -> Result<Vec<Arc<dyn MediaStream>>> {
        Ok(self
            .streams
            .lock()
            .unwrap()
            .get(&conn)
            .cloned()
            .into_iter()
            .collect())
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
        self.inbound.lock().unwrap().take().expect("once")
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

const SUBSCRIBERS: usize = 8;
const WARMUP: usize = 64;
const FRAMES: usize = 2_000;
/// Allocations per subscriber per frame: the `MediaFrame` clone.
const PER_SUBSCRIBER_PER_FRAME: u64 = 1;
/// Background tasks (timers, runtime bookkeeping) may allocate a little.
const BACKGROUND_SLACK: u64 = 64;

fn inbound(id: ConnectionId) -> Connection {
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

async fn fanout_allocations() -> u64 {
    let orch = Orchestrator::new(Config::default());
    let (events, events_rx) = mpsc::channel(64);
    let adapter = Arc::new(PlainAdapter {
        streams: Mutex::new(HashMap::new()),
        inbound: Mutex::new(Some(events_rx)),
    });
    orch.register(adapter.clone() as Arc<dyn ConnectionAdapter>)
        .unwrap();

    let sid = SessionId::new();
    let publisher = ConnectionId::new();
    let strm_id = StreamId::new();
    let mut receivers = Vec::with_capacity(SUBSCRIBERS);
    for _ in 0..SUBSCRIBERS {
        let subscriber = ConnectionId::new();
        let (out_tx, out_rx) = mpsc::channel(16);
        adapter.streams.lock().unwrap().insert(
            subscriber.clone(),
            Arc::new(SubscriberStream {
                id: StreamId::new(),
                out_tx,
            }),
        );
        events
            .send(AdapterEvent::InboundConnection {
                connection: inbound(subscriber.clone()),
            })
            .await
            .unwrap();
        orch.add_subscription(sid.clone(), subscriber, publisher.clone(), strm_id.clone());
        receivers.push(out_rx);
    }
    // Let the event loop track every subscriber Connection.
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Frames are built before measuring. `Bytes::from_static` payloads
    // clone without allocating.
    static PAYLOAD: [u8; 160] = [0x55; 160];
    let mut frames: Vec<MediaFrame> = (0..WARMUP + FRAMES)
        .map(|i| MediaFrame {
            stream_id: strm_id.clone(),
            kind: StreamKind::Audio,
            payload: Bytes::from_static(&PAYLOAD),
            timestamp_rtp: (i as u32) * 160,
            captured_at: Utc::now(),
            payload_type: Some(0),
        })
        .collect();
    let measured = frames.split_off(WARMUP);

    let send = |frame: MediaFrame| {
        let orch = &orch;
        let sid = &sid;
        let publisher = &publisher;
        let strm_id = &strm_id;
        async move { orch.fanout_frame(sid, publisher, strm_id, frame).await }
    };
    // Warm-up resolves and caches each subscriber's stream, and lets the
    // subscriber queues reach their steady size.
    for frame in frames {
        assert_eq!(send(frame).await, SUBSCRIBERS);
        for rx in &mut receivers {
            rx.recv().await.expect("warm-up frame");
        }
    }

    let before = ALL.load(Ordering::Relaxed);
    for frame in measured {
        assert_eq!(send(frame).await, SUBSCRIBERS);
        for rx in &mut receivers {
            drop(rx.try_recv().expect("frame delivered"));
        }
    }
    ALL.load(Ordering::Relaxed) - before
}

/// One test so that nothing else allocates while fan-out is measured.
#[test]
fn steady_state_fanout_allocates_one_frame_clone_per_subscriber() {
    let allocations = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(fanout_allocations());
    let deliveries = (SUBSCRIBERS * FRAMES) as u64;
    eprintln!(
        "per subscriber per frame: {:.3} ({allocations} allocations, {deliveries} deliveries)",
        allocations as f64 / deliveries as f64
    );
    let budget = PER_SUBSCRIBER_PER_FRAME * deliveries + BACKGROUND_SLACK;
    assert!(
        allocations <= budget,
        "{allocations} allocations for {deliveries} deliveries; budget {budget}"
    );
    // The clone is the floor: fewer means the frames were not delivered.
    assert!(
        allocations >= PER_SUBSCRIBER_PER_FRAME * deliveries,
        "{allocations} allocations for {deliveries} deliveries"
    );
}
