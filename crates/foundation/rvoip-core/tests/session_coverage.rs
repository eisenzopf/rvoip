//! Session recordings and transcriptions cover every Connection in the
//! Session, including ones that join after they start, and pause is a strict
//! fence.

use bytes::Bytes;
use chrono::Utc;
use rvoip_core::adapter::{
    AdapterEvent, AdapterKind, ConnectionAdapter, ConnectionHandle, EndReason, OriginateRequest,
    RejectReason, SignatureHeaders, TransferTarget,
};
use rvoip_core::capability::{CapabilityDescriptor, CodecInfo, NegotiatedCodecs};
use rvoip_core::commands::{InboundAction, RecordingTarget};
use rvoip_core::config::Config;
use rvoip_core::connection::{Connection, ConnectionState, Direction, Transport, TransportHandle};
use rvoip_core::conversation::ConversationPolicy;
use rvoip_core::error::{Result as RvResult, RvoipError};
use rvoip_core::events::{Event, TranscriptionFailure};
use rvoip_core::identity::IdentityAssurance;
use rvoip_core::ids::{ConnectionId, ParticipantId, SessionId, StreamId, TenantId};
use rvoip_core::message::Message;
use rvoip_core::orchestrator::Orchestrator;
use rvoip_core::session::SessionMedium;
use rvoip_core::stream::{MediaFrame, MediaStream, QualitySnapshot, StreamKind};
use rvoip_core::{TranscriptSegment, TranscriptionEndReason, TranscriptionOptions};
use rvoip_harness::{
    AsrConfig, AsrProvider, AsrResult, AsrSegment, AsrStream, RecordingArtifact, RecordingSink,
    RecordingWrite,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, Semaphore};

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

    /// The Connection hangs up.
    async fn leave(&self, connection_id: &ConnectionId) {
        self.events
            .send(AdapterEvent::Ended {
                connection_id: connection_id.clone(),
                reason: EndReason::Normal,
            })
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while self.orch.session_of(connection_id).is_some() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "Connection never left the Session"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn send(&self, connection_id: &ConnectionId, byte: u8) {
        let (stream, sender) = self.adapter.stream(connection_id);
        sender
            .send(MediaFrame {
                stream_id: stream.id.clone(),
                kind: StreamKind::Audio,
                payload: Bytes::from(vec![byte; 4]),
                timestamp_rtp: 0,
                captured_at: Utc::now(),
                payload_type: Some(0),
            })
            .await
            .unwrap();
    }
}

/// Records the first payload byte of every written frame. With `fast`, it
/// takes frames through `try_write_now` instead of `write`.
#[derive(Default)]
struct TaggedSink {
    written: Mutex<Vec<u8>>,
    fast: bool,
}

impl TaggedSink {
    fn written(&self) -> Vec<u8> {
        self.written.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl RecordingSink for TaggedSink {
    async fn write(&self, frame: MediaFrame) -> RvResult<()> {
        self.written.lock().unwrap().push(frame.payload[0]);
        Ok(())
    }
    fn try_write_now(&self, frame: MediaFrame) -> RecordingWrite {
        if !self.fast {
            return RecordingWrite::Pending(frame);
        }
        self.written.lock().unwrap().push(frame.payload[0]);
        RecordingWrite::Done(Ok(()))
    }
    async fn close(&self) -> RvResult<RecordingArtifact> {
        Ok(RecordingArtifact::new("memory:rec/tagged"))
    }
}

async fn eventually(mut check: impl FnMut() -> bool, what: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !check() {
        assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_session_recording_records_a_connection_that_joins_later() {
    let call = Call::new().await;
    let first = call.join().await;
    let sink = Arc::new(TaggedSink::default());
    call.orch.register_recording_sink("tagged", sink.clone());
    let recording_id = call
        .orch
        .start_recording(RecordingTarget::Session(call.session_id.clone()), "tagged")
        .await
        .unwrap();

    let late = call.join().await;
    // The late joiner is tapped in the background; keep offering its audio
    // until the sink sees it.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !sink.written().contains(&2) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "late joiner was never recorded"
        );
        call.send(&late, 2).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    call.send(&first, 1).await;
    eventually(|| sink.written().contains(&1), "first member recorded").await;

    call.orch.stop_recording(recording_id).await.unwrap();
}

/// An ASR provider that counts streams and pushed frames per Connection.
#[derive(Default)]
struct CountingAsr {
    pushed: Arc<Mutex<HashMap<ConnectionId, usize>>>,
    opened: AtomicUsize,
}

struct CountingStream {
    connection_id: ConnectionId,
    pushed: Arc<Mutex<HashMap<ConnectionId, usize>>>,
}

#[async_trait::async_trait]
impl AsrStream for CountingStream {
    async fn push(&self, _frame: MediaFrame) -> RvResult<()> {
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
    async fn close(&self) -> RvResult<()> {
        Ok(())
    }
}

#[async_trait::async_trait]
impl AsrProvider for CountingAsr {
    async fn open_stream(
        &self,
        connection_id: ConnectionId,
        _config: AsrConfig,
    ) -> RvResult<Box<dyn AsrStream>> {
        self.opened.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(CountingStream {
            connection_id,
            pushed: Arc::clone(&self.pushed),
        }))
    }
}

#[tokio::test]
async fn a_session_transcription_opens_one_stream_by_default() {
    let call = Call::new().await;
    let _first = call.join().await;
    let _second = call.join().await;
    let asr = Arc::new(CountingAsr::default());
    call.orch.register_asr_provider("counting", asr.clone());
    let transcription_id = call
        .orch
        .start_transcription(
            RecordingTarget::Session(call.session_id.clone()),
            "counting",
        )
        .await
        .unwrap();
    let _late = call.join().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        asr.opened.load(Ordering::SeqCst),
        1,
        "a Session transcription opens one ASR stream unless per-member is asked for"
    );
    call.orch
        .stop_transcription(transcription_id)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_session_transcription_covers_every_connection_including_late_joiners() {
    let call = Call::new().await;
    let first = call.join().await;
    let second = call.join().await;
    let asr = Arc::new(CountingAsr::default());
    call.orch.register_asr_provider("counting", asr.clone());
    let transcription_id = call
        .orch
        .start_session_transcription_per_member(call.session_id.clone(), "counting")
        .await
        .unwrap();
    assert_eq!(
        asr.opened.load(Ordering::SeqCst),
        2,
        "one ASR stream per Connection at start"
    );

    let late = call.join().await;
    let pushed = Arc::clone(&asr.pushed);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !pushed.lock().unwrap().contains_key(&late) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "late joiner was never transcribed"
        );
        call.send(&late, 3).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    call.send(&first, 1).await;
    call.send(&second, 2).await;
    eventually(
        || {
            let pushed = pushed.lock().unwrap();
            pushed.contains_key(&first) && pushed.contains_key(&second)
        },
        "every member transcribed",
    )
    .await;
    assert_eq!(asr.opened.load(Ordering::SeqCst), 3);

    call.orch
        .stop_transcription(transcription_id)
        .await
        .unwrap();
}

#[tokio::test]
async fn no_frame_reaches_the_sink_after_pause_returns() {
    pause_is_strict(TaggedSink::default()).await;
}

#[tokio::test]
async fn no_fast_path_frame_reaches_the_sink_after_pause_returns() {
    pause_is_strict(TaggedSink {
        fast: true,
        ..TaggedSink::default()
    })
    .await;
}

async fn pause_is_strict(sink: TaggedSink) {
    let call = Call::new().await;
    let connection_id = call.join().await;
    let sink = Arc::new(sink);
    call.orch.register_recording_sink("tagged", sink.clone());
    let recording_id = call
        .orch
        .start_recording(RecordingTarget::Connection(connection_id.clone()), "tagged")
        .await
        .unwrap();

    // Keep audio queued in front of the pump while pausing.
    for _ in 0..64 {
        call.send(&connection_id, 1).await;
    }
    call.orch
        .pause_recording(recording_id.clone())
        .await
        .unwrap();
    let at_pause = sink.written().len();
    for _ in 0..32 {
        call.send(&connection_id, 2).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        sink.written().len(),
        at_pause,
        "a frame was written after pause returned"
    );

    call.orch
        .resume_recording(recording_id.clone())
        .await
        .unwrap();
    call.send(&connection_id, 3).await;
    eventually(|| sink.written().contains(&3), "resumed recording writes").await;
    call.orch.stop_recording(recording_id).await.unwrap();
}

#[tokio::test]
async fn a_session_recording_keeps_running_when_a_late_joiner_hangs_up() {
    let call = Call::new().await;
    let a = call.join().await;
    let b = call.join().await;
    let sink = Arc::new(TaggedSink::default());
    call.orch.register_recording_sink("tagged", sink.clone());
    let mut events = call.orch.subscribe_events();
    let recording_id = call
        .orch
        .start_recording(RecordingTarget::Session(call.session_id.clone()), "tagged")
        .await
        .unwrap();

    let c = call.join().await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !sink.written().contains(&3) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "late joiner was never recorded"
        );
        call.send(&c, 3).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    call.leave(&c).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    call.send(&a, 1).await;
    call.send(&b, 2).await;
    eventually(
        || {
            let written = sink.written();
            written.contains(&1) && written.contains(&2)
        },
        "the remaining members are still recorded",
    )
    .await;
    while let Ok(event) = events.try_recv() {
        assert!(
            !matches!(
                &event,
                rvoip_core::events::Event::RecordingStopped { recording_id: id, .. }
                    if *id == recording_id
            ),
            "the recording stopped when a member hung up"
        );
    }

    call.orch.stop_recording(recording_id).await.unwrap();
}

#[tokio::test]
async fn a_session_transcription_keeps_running_when_a_member_hangs_up() {
    let call = Call::new().await;
    let a = call.join().await;
    let b = call.join().await;
    let asr = Arc::new(CountingAsr::default());
    call.orch.register_asr_provider("counting", asr.clone());
    let transcription_id = call
        .orch
        .start_session_transcription_per_member(call.session_id.clone(), "counting")
        .await
        .unwrap();

    call.leave(&a).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    call.send(&b, 2).await;
    let pushed = Arc::clone(&asr.pushed);
    eventually(
        || pushed.lock().unwrap().contains_key(&b),
        "the remaining member is still transcribed",
    )
    .await;

    call.orch
        .stop_transcription(transcription_id)
        .await
        .expect("the transcription is still running");
}

/// Never finishes a write whose first payload byte is 9.
#[derive(Default)]
struct StallingSink {
    stalled: AtomicBool,
}

#[async_trait::async_trait]
impl RecordingSink for StallingSink {
    fn try_write_now(&self, frame: MediaFrame) -> RecordingWrite {
        // Every frame goes through `write`.
        RecordingWrite::Pending(frame)
    }

    async fn write(&self, frame: MediaFrame) -> RvResult<()> {
        if frame.payload[0] == 9 {
            self.stalled.store(true, Ordering::SeqCst);
            std::future::pending::<()>().await;
        }
        Ok(())
    }
    async fn close(&self) -> RvResult<RecordingArtifact> {
        Ok(RecordingArtifact::new("memory:rec/stalling"))
    }
}

#[tokio::test]
async fn an_aborted_pump_does_not_hold_up_a_later_pause() {
    let call = Call::new().await;
    let a = call.join().await;
    let _b = call.join().await;
    let sink = Arc::new(StallingSink::default());
    call.orch.register_recording_sink("stalling", sink.clone());
    let recording_id = call
        .orch
        .start_recording(
            RecordingTarget::Session(call.session_id.clone()),
            "stalling",
        )
        .await
        .unwrap();

    // a's pump stalls inside a write; a then hangs up, and its leg is
    // aborted once the drain bound runs out.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !sink.stalled.load(Ordering::SeqCst) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the write never began"
        );
        call.send(&a, 9).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    call.leave(&a).await;
    tokio::time::sleep(Duration::from_millis(3_500)).await;

    let started = tokio::time::Instant::now();
    call.orch
        .pause_recording(recording_id.clone())
        .await
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "pause waited {:?} on a pump that was aborted",
        started.elapsed()
    );
    call.orch.stop_recording(recording_id).await.unwrap();
}

/// Opens and closes ASR streams, holding back the open or the close of any
/// Connection outside `free` until it is released.
struct GatedAsr {
    free: HashSet<ConnectionId>,
    hold_opens: bool,
    hold_closes: bool,
    opens: Arc<Semaphore>,
    closes: Arc<Semaphore>,
    opened: Mutex<Vec<ConnectionId>>,
    closed: Arc<Mutex<Vec<ConnectionId>>>,
}

impl GatedAsr {
    fn new(
        free: impl IntoIterator<Item = ConnectionId>,
        hold_opens: bool,
        hold_closes: bool,
    ) -> Self {
        Self {
            free: free.into_iter().collect(),
            hold_opens,
            hold_closes,
            opens: Arc::new(Semaphore::new(0)),
            closes: Arc::new(Semaphore::new(0)),
            opened: Mutex::new(Vec::new()),
            closed: Arc::new(Mutex::new(Vec::new())),
        }
    }
    /// Connections whose open has begun, held or not.
    fn opened(&self) -> Vec<ConnectionId> {
        self.opened.lock().unwrap().clone()
    }
    fn closed(&self) -> Vec<ConnectionId> {
        self.closed.lock().unwrap().clone()
    }
    fn release_opens(&self) {
        self.opens.add_permits(Semaphore::MAX_PERMITS / 2);
    }
    fn release_closes(&self) {
        self.closes.add_permits(Semaphore::MAX_PERMITS / 2);
    }
}

struct GatedStream {
    connection_id: ConnectionId,
    gate: Option<Arc<Semaphore>>,
    closed: Arc<Mutex<Vec<ConnectionId>>>,
}

#[async_trait::async_trait]
impl AsrStream for GatedStream {
    async fn push(&self, _frame: MediaFrame) -> RvResult<()> {
        Ok(())
    }
    async fn next(&self) -> Option<AsrResult> {
        std::future::pending().await
    }
    async fn close(&self) -> RvResult<()> {
        if let Some(gate) = &self.gate {
            let _permit = gate.acquire().await.expect("gate open");
        }
        self.closed.lock().unwrap().push(self.connection_id.clone());
        Ok(())
    }
}

#[async_trait::async_trait]
impl AsrProvider for GatedAsr {
    async fn open_stream(
        &self,
        connection_id: ConnectionId,
        _config: AsrConfig,
    ) -> RvResult<Box<dyn AsrStream>> {
        self.opened.lock().unwrap().push(connection_id.clone());
        let held = !self.free.contains(&connection_id);
        if held && self.hold_opens {
            let _permit = self.opens.acquire().await.expect("gate open");
        }
        Ok(Box::new(GatedStream {
            connection_id,
            gate: (held && self.hold_closes).then(|| Arc::clone(&self.closes)),
            closed: Arc::clone(&self.closed),
        }))
    }
}

fn spawn_drain(orch: &Arc<Orchestrator>) -> tokio::task::JoinHandle<usize> {
    let orch = Arc::clone(orch);
    tokio::spawn(async move { orch.drain_transcriptions().await })
}

#[tokio::test]
async fn a_drain_waits_for_a_late_joiners_transcription_leg_to_close() {
    let call = Call::new().await;
    let first = call.join().await;
    let asr = Arc::new(GatedAsr::new([first], false, true));
    call.orch.register_asr_provider("gated", asr.clone());
    call.orch
        .start_session_transcription_per_member(call.session_id.clone(), "gated")
        .await
        .unwrap();
    let late = call.join().await;
    eventually(
        || asr.opened().contains(&late),
        "the late joiner's stream opened",
    )
    .await;

    // Hanging up retires the late joiner's leg; its ASR close is held.
    call.leave(&late).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let drain = spawn_drain(&call.orch);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !drain.is_finished(),
        "the drain waits for a late joiner's leg that is still closing"
    );

    asr.release_closes();
    let still_running = tokio::time::timeout(Duration::from_secs(3), drain)
        .await
        .expect("the drain finishes once the close does")
        .unwrap();
    assert_eq!(still_running, 0, "nothing left running at the deadline");
    assert!(
        asr.closed().contains(&late),
        "the late joiner's stream closed"
    );
}

#[tokio::test]
async fn a_late_joiner_during_a_drain_is_refused_and_not_left_transcribing() {
    let call = Call::new().await;
    let first = call.join().await;
    let asr = Arc::new(GatedAsr::new([first], true, false));
    call.orch.register_asr_provider("gated", asr.clone());
    call.orch
        .start_session_transcription_per_member(call.session_id.clone(), "gated")
        .await
        .unwrap();

    // A late joiner's stream is still opening when the drain begins.
    let late = call.join().await;
    eventually(
        || asr.opened().contains(&late),
        "the late joiner's open began",
    )
    .await;
    let drain = spawn_drain(&call.orch);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !drain.is_finished(),
        "the drain waits for a late joiner's leg still opening"
    );
    asr.release_opens();
    let still_running = tokio::time::timeout(Duration::from_secs(3), drain)
        .await
        .expect("the drain finishes once the open does")
        .unwrap();
    assert_eq!(still_running, 0, "nothing left running at the deadline");
    assert!(
        asr.closed().contains(&late),
        "the leg opened during the drain was closed, not kept"
    );

    // A Connection that joins once the drain has begun gets no stream.
    let after = call.join().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !asr.opened().contains(&after),
        "no ASR stream opens for a Connection that joins after the drain"
    );
    assert!(
        call.orch
            .start_session_transcription_per_member(call.session_id.clone(), "gated")
            .await
            .is_err(),
        "a new transcription is refused after the drain"
    );
}

#[tokio::test]
async fn a_member_whose_audio_ends_does_not_stop_the_others_transcription() {
    let call = Call::new().await;
    let a = call.join().await;
    let b = call.join().await;
    let asr = Arc::new(CountingAsr::default());
    call.orch.register_asr_provider("counting", asr.clone());
    let transcription_id = call
        .orch
        .start_session_transcription_per_member(call.session_id.clone(), "counting")
        .await
        .unwrap();
    call.send(&a, 1).await;
    call.send(&b, 1).await;

    // A's audio ends (its inbound source is dropped); A stays in the Session.
    call.adapter.streams.lock().unwrap().remove(&a);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        call.orch.transcription_count(),
        1,
        "A's audio ending stopped the whole transcription"
    );
    let before = asr.pushed.lock().unwrap().get(&b).copied().unwrap_or(0);
    call.send(&b, 2).await;
    let pushed = Arc::clone(&asr.pushed);
    eventually(
        || pushed.lock().unwrap().get(&b).copied().unwrap_or(0) > before,
        "the other member is still transcribed",
    )
    .await;

    call.orch
        .stop_transcription(transcription_id)
        .await
        .expect("the transcription is still running");
}

// --- Per-segment transcription ---------------------------------------------

/// Results the test feeds in, per Connection, and what its streams did.
#[derive(Default)]
struct FeedState {
    queues: Mutex<HashMap<ConnectionId, VecDeque<AsrSegment>>>,
    closed: Mutex<HashSet<ConnectionId>>,
    pushes: Mutex<HashMap<ConnectionId, usize>>,
    reject_push: Mutex<HashSet<ConnectionId>>,
    configs: Mutex<Vec<AsrConfig>>,
    /// Each push takes this long.
    push_delay: Duration,
    /// Pushes that finished, after their delay.
    pushes_finished: AtomicUsize,
    hang_open: AtomicBool,
    hang_close: AtomicBool,
    /// Each open takes this long, in milliseconds.
    open_delay_ms: AtomicUsize,
    /// Opens that have begun, whether or not they finish.
    opening: AtomicUsize,
    /// Every open fails when set.
    fail_opens: AtomicBool,
    opened: AtomicUsize,
}

impl FeedState {
    fn feed_segment(&self, connection_id: &ConnectionId, segment: AsrSegment) {
        self.queues
            .lock()
            .unwrap()
            .entry(connection_id.clone())
            .or_default()
            .push_back(segment);
    }

    fn feed(&self, connection_id: &ConnectionId, text: &str, is_final: bool) {
        self.feed_segment(connection_id, AsrSegment::new(feed_result(text, is_final)));
    }
}

fn feed_result(text: &str, is_final: bool) -> AsrResult {
    AsrResult {
        stream_id: StreamId::new(),
        speaker: None,
        text: text.into(),
        confidence: 0.5,
        is_final,
    }
}

struct FeedProvider(Arc<FeedState>);

struct FeedStream {
    connection_id: ConnectionId,
    state: Arc<FeedState>,
}

#[async_trait::async_trait]
impl AsrStream for FeedStream {
    async fn push(&self, _frame: MediaFrame) -> RvResult<()> {
        *self
            .state
            .pushes
            .lock()
            .unwrap()
            .entry(self.connection_id.clone())
            .or_default() += 1;
        if !self.state.push_delay.is_zero() {
            tokio::time::sleep(self.state.push_delay).await;
        }
        self.state.pushes_finished.fetch_add(1, Ordering::SeqCst);
        if self
            .state
            .reject_push
            .lock()
            .unwrap()
            .contains(&self.connection_id)
        {
            return Err(RvoipError::InvalidState("fake push failure"));
        }
        Ok(())
    }

    async fn next(&self) -> Option<AsrResult> {
        self.next_segment().await.map(|segment| segment.result)
    }

    /// Cancel-safe: the queue is read in one step with no await in between,
    /// so a dropped call loses nothing.
    async fn next_segment(&self) -> Option<AsrSegment> {
        loop {
            let queued = self
                .state
                .queues
                .lock()
                .unwrap()
                .get_mut(&self.connection_id)
                .and_then(VecDeque::pop_front);
            if queued.is_some() {
                return queued;
            }
            if self
                .state
                .closed
                .lock()
                .unwrap()
                .contains(&self.connection_id)
            {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn close(&self) -> RvResult<()> {
        if self.state.hang_close.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        self.state
            .closed
            .lock()
            .unwrap()
            .insert(self.connection_id.clone());
        Ok(())
    }
}

#[async_trait::async_trait]
impl AsrProvider for FeedProvider {
    async fn open_stream(
        &self,
        connection_id: ConnectionId,
        config: AsrConfig,
    ) -> RvResult<Box<dyn AsrStream>> {
        self.0.configs.lock().unwrap().push(config);
        self.0.opening.fetch_add(1, Ordering::SeqCst);
        if self.0.hang_open.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        let delay = self.0.open_delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay as u64)).await;
        }
        if self.0.fail_opens.load(Ordering::SeqCst) {
            return Err(RvoipError::InvalidState("fake open failure"));
        }
        self.0.opened.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(FeedStream {
            connection_id,
            state: Arc::clone(&self.0),
        }))
    }
}

fn feed_provider(call: &Call, push_delay: Duration) -> Arc<FeedState> {
    let state = Arc::new(FeedState {
        push_delay,
        ..FeedState::default()
    });
    call.orch
        .register_asr_provider("feed", Arc::new(FeedProvider(Arc::clone(&state))));
    state
}

/// Receive events into `log` until `done` holds for it.
async fn receive_until(
    events: &mut tokio::sync::broadcast::Receiver<Event>,
    log: &mut Vec<Event>,
    what: &str,
    done: impl Fn(&[Event]) -> bool,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        drain(events, log);
        if done(log) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn drain(events: &mut tokio::sync::broadcast::Receiver<Event>, log: &mut Vec<Event>) {
    while let Ok(event) = events.try_recv() {
        log.push(event);
    }
}

fn segments(log: &[Event]) -> Vec<TranscriptSegment> {
    log.iter()
        .filter_map(|event| match event {
            Event::TranscriptSegment(segment) => Some((**segment).clone()),
            _ => None,
        })
        .collect()
}

/// `(connection, reason)` of each leg end, in order.
fn leg_ends(log: &[Event]) -> Vec<(ConnectionId, TranscriptionEndReason)> {
    log.iter()
        .filter_map(|event| match event {
            Event::TranscriptionLegEnded {
                connection_id,
                reason,
                ..
            } => Some((connection_id.clone(), *reason)),
            _ => None,
        })
        .collect()
}

/// `(reason, last_seq)` of each run end, in order.
fn run_ends(log: &[Event]) -> Vec<(TranscriptionEndReason, u64)> {
    log.iter()
        .filter_map(|event| match event {
            Event::TranscriptionEnded {
                reason, last_seq, ..
            } => Some((*reason, *last_seq)),
            _ => None,
        })
        .collect()
}

fn count_kind(log: &[Event], kind: fn(&Event) -> bool) -> usize {
    log.iter().filter(|event| kind(event)).count()
}

#[tokio::test]
async fn a_segment_run_announces_its_segments_and_ends_once() {
    let call = Call::new().await;
    let c = call.join().await;
    let feed = feed_provider(&call, Duration::ZERO);
    let mut events = call.orch.subscribe_events();
    let mut log = Vec::new();
    let tid = call
        .orch
        .start_transcription_with(
            RecordingTarget::Connection(c.clone()),
            "feed",
            TranscriptionOptions::new().with_partial_results(true),
        )
        .await
        .unwrap();
    feed.feed(&c, "he", false);
    feed.feed(&c, "hello", true);
    receive_until(&mut events, &mut log, "two segments", |log| {
        segments(log).len() == 2
    })
    .await;
    call.orch.stop_transcription(tid.clone()).await.unwrap();
    drain(&mut events, &mut log);

    assert!(
        matches!(log.first(), Some(Event::TranscriptionStarted { .. })),
        "the run announces itself before its first segment"
    );
    let segs = segments(&log);
    assert_eq!(
        segs.iter()
            .map(|s| (s.seq, s.segment_id, s.revision, s.is_final, s.text.as_str()))
            .collect::<Vec<_>>(),
        vec![(1, 1, 0, false, "he"), (2, 1, 1, true, "hello")],
        "a partial and its final share a segment; the final is its last revision"
    );
    assert!(segs.iter().all(|s| s.transcription_id == tid));
    assert!(
        segs[0].start_is_estimated,
        "no provider timing: arrival time"
    );
    assert_eq!(segs[1].provider.as_deref(), Some("feed"));
    assert!(
        !log.iter()
            .any(|event| matches!(event, Event::TranscriptTurn { .. })),
        "a segment run emits no TranscriptTurn"
    );
    assert_eq!(
        leg_ends(&log),
        vec![(c.clone(), TranscriptionEndReason::Stopped)]
    );
    assert_eq!(run_ends(&log), vec![(TranscriptionEndReason::Stopped, 2)]);
    let leg_at = log
        .iter()
        .position(|e| matches!(e, Event::TranscriptionLegEnded { .. }))
        .unwrap();
    let end_at = log
        .iter()
        .position(|e| matches!(e, Event::TranscriptionEnded { .. }))
        .unwrap();
    assert!(leg_at < end_at, "the run ends after its leg");
    assert_eq!(end_at, log.len() - 1, "the run's end is the last event");
}

#[tokio::test]
async fn partial_results_are_dropped_unless_the_run_asks_for_them() {
    let call = Call::new().await;
    let c = call.join().await;
    let feed = feed_provider(&call, Duration::ZERO);
    let mut events = call.orch.subscribe_events();
    let mut log = Vec::new();
    let tid = call
        .orch
        .start_transcription_with(
            RecordingTarget::Connection(c.clone()),
            "feed",
            TranscriptionOptions::new(),
        )
        .await
        .unwrap();
    feed.feed(&c, "he", false);
    feed.feed(&c, "hello", true);
    feed.feed(&c, "bye", true);
    receive_until(&mut events, &mut log, "two finals", |log| {
        segments(log).len() == 2
    })
    .await;
    call.orch.stop_transcription(tid).await.unwrap();
    drain(&mut events, &mut log);
    let segs = segments(&log);
    assert_eq!(
        segs.iter()
            .map(|s| (s.seq, s.segment_id, s.revision, s.text.as_str()))
            .collect::<Vec<_>>(),
        vec![(1, 1, 0, "hello"), (2, 2, 0, "bye")],
        "the partial is not numbered, so the first final is revision 0"
    );
    assert!(segs.iter().all(|s| s.is_final));
}

#[tokio::test]
async fn the_older_starts_emit_turns_and_never_segments() {
    let call = Call::new().await;
    let c = call.join().await;
    let feed = feed_provider(&call, Duration::ZERO);
    let mut events = call.orch.subscribe_events();
    let mut log = Vec::new();
    let tid = call
        .orch
        .start_transcription(RecordingTarget::Connection(c.clone()), "feed")
        .await
        .unwrap();
    feed.feed(&c, "legacy", true);
    receive_until(&mut events, &mut log, "a turn", |log| {
        count_kind(log, |e| matches!(e, Event::TranscriptTurn { .. })) == 1
    })
    .await;
    call.orch.stop_transcription(tid).await.unwrap();
    drain(&mut events, &mut log);
    assert_eq!(
        count_kind(&log, |e| matches!(e, Event::TranscriptTurn { .. })),
        1
    );
    assert!(segments(&log).is_empty(), "no segment from an older start");
    assert_eq!(
        count_kind(&log, |e| matches!(
            e,
            Event::TranscriptionStarted { .. }
                | Event::TranscriptionLegEnded { .. }
                | Event::TranscriptionEnded { .. }
        )),
        0,
        "an older start has no run events"
    );
}

#[tokio::test]
async fn a_result_produced_during_a_push_is_emitted_during_it() {
    let call = Call::new().await;
    let c = call.join().await;
    let feed = feed_provider(&call, Duration::from_millis(600));
    let mut events = call.orch.subscribe_events();
    let mut log = Vec::new();
    let tid = call
        .orch
        .start_transcription_with(
            RecordingTarget::Connection(c.clone()),
            "feed",
            TranscriptionOptions::new(),
        )
        .await
        .unwrap();
    eventually(
        || feed.opened.load(Ordering::SeqCst) == 1,
        "the stream to open",
    )
    .await;
    call.send(&c, 1).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    feed.feed(&c, "during", true);
    receive_until(&mut events, &mut log, "a segment during the push", |log| {
        segments(log).len() == 1
    })
    .await;
    assert_eq!(
        feed.pushes_finished.load(Ordering::SeqCst),
        0,
        "the result arrived while the 600 ms push was still running"
    );
    call.orch.stop_transcription(tid).await.unwrap();
}

#[tokio::test]
async fn results_are_not_lost_when_pending_reads_are_dropped_by_pushes() {
    let call = Call::new().await;
    let c = call.join().await;
    let feed = feed_provider(&call, Duration::from_millis(15));
    let mut events = call.orch.subscribe_events();
    let mut log = Vec::new();
    let tid = call
        .orch
        .start_transcription_with(
            RecordingTarget::Connection(c.clone()),
            "feed",
            TranscriptionOptions::new(),
        )
        .await
        .unwrap();
    // Every push drops the pending read in progress. The results still come
    // out whole, in order.
    for i in 0..20u8 {
        call.send(&c, i).await;
        feed.feed(&c, &format!("t{i}"), true);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    receive_until(&mut events, &mut log, "twenty segments", |log| {
        segments(log).len() == 20
    })
    .await;
    call.orch.stop_transcription(tid).await.unwrap();
    drain(&mut events, &mut log);
    let segs = segments(&log);
    assert_eq!(
        segs.iter().map(|s| s.seq).collect::<Vec<_>>(),
        (1..=20).collect::<Vec<u64>>()
    );
    assert_eq!(
        segs.iter().map(|s| s.text.clone()).collect::<Vec<_>>(),
        (0..20).map(|i| format!("t{i}")).collect::<Vec<_>>()
    );
    assert_eq!(run_ends(&log), vec![(TranscriptionEndReason::Stopped, 20)]);
}

#[tokio::test]
async fn a_leg_joins_and_leaves_a_live_segment_run() {
    let call = Call::new().await;
    let a = call.join().await;
    let feed = feed_provider(&call, Duration::ZERO);
    let mut events = call.orch.subscribe_events();
    let mut log = Vec::new();
    let tid = call
        .orch
        .start_transcription_with(
            RecordingTarget::Session(call.session_id.clone()),
            "feed",
            TranscriptionOptions::new(),
        )
        .await
        .unwrap();
    feed.feed(&a, "from a", true);
    receive_until(&mut events, &mut log, "a's segment", |log| {
        segments(log).len() == 1
    })
    .await;

    let b = call.join().await;
    eventually(|| feed.opened.load(Ordering::SeqCst) == 2, "b's stream").await;
    feed.feed(&b, "from b", true);
    receive_until(&mut events, &mut log, "b's segment", |log| {
        segments(log).len() == 2
    })
    .await;

    call.leave(&a).await;
    receive_until(&mut events, &mut log, "a's leg to end", |log| {
        leg_ends(log).iter().any(|(c, _)| c == &a)
    })
    .await;
    feed.feed(&b, "still b", true);
    receive_until(&mut events, &mut log, "b's third segment", |log| {
        segments(log).len() == 3
    })
    .await;
    assert!(
        run_ends(&log).is_empty(),
        "the run goes on while a member leaves"
    );

    call.orch.stop_transcription(tid).await.unwrap();
    drain(&mut events, &mut log);
    let segs = segments(&log);
    assert_eq!(
        segs.iter().map(|s| s.seq).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_ne!(
        segs[0].participant_id, segs[1].participant_id,
        "a late joiner is a participant of its own"
    );
    assert_eq!(segs[1].participant_id, segs[2].participant_id);
    assert_eq!(
        leg_ends(&log),
        vec![
            (a.clone(), TranscriptionEndReason::AudioEnded),
            (b.clone(), TranscriptionEndReason::Stopped),
        ],
        "each leg ends once: a's when it hung up, b's when the run stopped"
    );
    assert_eq!(run_ends(&log), vec![(TranscriptionEndReason::Stopped, 3)]);
}

#[tokio::test]
async fn a_failing_leg_ends_only_its_own_leg() {
    let call = Call::new().await;
    let a = call.join().await;
    let b = call.join().await;
    let feed = feed_provider(&call, Duration::ZERO);
    feed.reject_push.lock().unwrap().insert(a.clone());
    let mut events = call.orch.subscribe_events();
    let mut log = Vec::new();
    let tid = call
        .orch
        .start_transcription_with(
            RecordingTarget::Session(call.session_id.clone()),
            "feed",
            TranscriptionOptions::new(),
        )
        .await
        .unwrap();
    eventually(|| feed.opened.load(Ordering::SeqCst) == 2, "both streams").await;
    call.send(&a, 1).await;
    receive_until(&mut events, &mut log, "a's leg to fail", |log| {
        leg_ends(log).iter().any(|(c, _)| c == &a)
    })
    .await;
    feed.feed(&b, "b still", true);
    receive_until(&mut events, &mut log, "b's segment", |log| {
        segments(log).len() == 1
    })
    .await;
    assert!(
        run_ends(&log).is_empty(),
        "one failed leg does not end the run"
    );
    call.orch.stop_transcription(tid).await.unwrap();
    drain(&mut events, &mut log);

    assert_eq!(
        leg_ends(&log),
        vec![
            (
                a.clone(),
                TranscriptionEndReason::Failed(TranscriptionFailure::PushFailed)
            ),
            (b.clone(), TranscriptionEndReason::Stopped),
        ]
    );
    assert_eq!(
        run_ends(&log),
        vec![(TranscriptionEndReason::Stopped, 1)],
        "a leg that failed earlier does not change why the run was stopped"
    );
    assert_eq!(
        count_kind(&log, |e| matches!(e, Event::TranscriptionFailed { .. })),
        0,
        "a segment run reports failures on its legs, not as TranscriptionFailed"
    );
}

#[tokio::test]
async fn stop_and_drain_end_a_run_exactly_once() {
    let call = Call::new().await;
    let c = call.join().await;
    let feed = feed_provider(&call, Duration::ZERO);
    let mut events = call.orch.subscribe_events();
    let mut log = Vec::new();
    let tid = call
        .orch
        .start_transcription_with(
            RecordingTarget::Connection(c.clone()),
            "feed",
            TranscriptionOptions::new(),
        )
        .await
        .unwrap();
    feed.feed(&c, "once", true);
    receive_until(&mut events, &mut log, "a segment", |log| {
        segments(log).len() == 1
    })
    .await;
    let (stopped, _drained) = tokio::join!(
        call.orch.stop_transcription(tid.clone()),
        call.orch.drain_transcriptions()
    );
    stopped.unwrap();
    assert!(
        call.orch.stop_transcription(tid).await.is_err(),
        "the run is already gone"
    );
    drain(&mut events, &mut log);
    assert_eq!(run_ends(&log).len(), 1, "one end event for the run");
    assert_eq!(leg_ends(&log).len(), 1, "one end event for its leg");
}

#[tokio::test]
async fn a_hung_open_is_bounded_and_announces_nothing() {
    let call = Call::new().await;
    let c = call.join().await;
    let feed = feed_provider(&call, Duration::ZERO);
    feed.hang_open.store(true, Ordering::SeqCst);
    call.orch
        .set_provider_teardown_timeout(Duration::from_millis(300));
    let mut events = call.orch.subscribe_events();
    let started = tokio::time::Instant::now();
    let result = call
        .orch
        .start_transcription_with(
            RecordingTarget::Connection(c),
            "feed",
            TranscriptionOptions::new(),
        )
        .await;
    assert!(result.is_err(), "a stream that never opens fails the start");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the open is bounded by the teardown timeout"
    );
    let drain_started = tokio::time::Instant::now();
    call.orch.drain_transcriptions().await;
    assert!(drain_started.elapsed() < Duration::from_secs(2));
    let mut log = Vec::new();
    drain(&mut events, &mut log);
    assert!(
        log.iter().all(|e| !matches!(
            e,
            Event::TranscriptionStarted { .. }
                | Event::TranscriptSegment(_)
                | Event::TranscriptionLegEnded { .. }
                | Event::TranscriptionEnded { .. }
        )),
        "a start that fails emits no run events: {log:?}"
    );
}

#[tokio::test]
async fn a_hung_close_is_bounded_and_the_run_still_ends_once() {
    let call = Call::new().await;
    let c = call.join().await;
    let feed = feed_provider(&call, Duration::ZERO);
    feed.hang_close.store(true, Ordering::SeqCst);
    call.orch
        .set_provider_teardown_timeout(Duration::from_millis(300));
    let mut events = call.orch.subscribe_events();
    let mut log = Vec::new();
    let tid = call
        .orch
        .start_transcription_with(
            RecordingTarget::Connection(c.clone()),
            "feed",
            TranscriptionOptions::new(),
        )
        .await
        .unwrap();
    feed.feed(&c, "last", true);
    receive_until(&mut events, &mut log, "a segment", |log| {
        segments(log).len() == 1
    })
    .await;
    let started = tokio::time::Instant::now();
    call.orch.stop_transcription(tid).await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "a close that never returns is bounded"
    );
    drain(&mut events, &mut log);
    assert_eq!(
        leg_ends(&log),
        vec![(
            c.clone(),
            TranscriptionEndReason::Failed(TranscriptionFailure::TeardownTimedOut)
        )]
    );
    assert_eq!(
        run_ends(&log),
        vec![(
            TranscriptionEndReason::Failed(TranscriptionFailure::TeardownTimedOut),
            1
        )]
    );
    assert!(
        matches!(log.last(), Some(Event::TranscriptionEnded { .. })),
        "the run's end follows its leg's"
    );
}

#[tokio::test]
async fn a_connection_run_ends_when_its_only_leg_ends() {
    let call = Call::new().await;
    let c = call.join().await;
    let feed = feed_provider(&call, Duration::ZERO);
    let mut events = call.orch.subscribe_events();
    let mut log = Vec::new();
    let tid = call
        .orch
        .start_transcription_with(
            RecordingTarget::Connection(c.clone()),
            "feed",
            TranscriptionOptions::new(),
        )
        .await
        .unwrap();
    feed.feed(&c, "bye", true);
    receive_until(&mut events, &mut log, "a segment", |log| {
        segments(log).len() == 1
    })
    .await;
    call.leave(&c).await;
    receive_until(&mut events, &mut log, "the run to end", |log| {
        !run_ends(log).is_empty()
    })
    .await;
    assert_eq!(
        leg_ends(&log),
        vec![(c.clone(), TranscriptionEndReason::AudioEnded)]
    );
    assert_eq!(
        run_ends(&log),
        vec![(TranscriptionEndReason::AudioEnded, 1)]
    );
    assert!(
        call.orch.stop_transcription(tid).await.is_err(),
        "the run is no longer live"
    );
}

#[tokio::test]
async fn segment_text_is_redacted_in_debug_output() {
    let call = Call::new().await;
    let c = call.join().await;
    let feed = feed_provider(&call, Duration::ZERO);
    let mut events = call.orch.subscribe_events();
    let mut log = Vec::new();
    let tid = call
        .orch
        .start_transcription_with(
            RecordingTarget::Connection(c.clone()),
            "feed",
            TranscriptionOptions::new(),
        )
        .await
        .unwrap();
    feed.feed(&c, "very secret words", true);
    receive_until(&mut events, &mut log, "a segment", |log| {
        segments(log).len() == 1
    })
    .await;
    call.orch.stop_transcription(tid).await.unwrap();
    drain(&mut events, &mut log);
    let segment = segments(&log).remove(0);
    let debug_segment = format!("{segment:?}");
    let debug_event = format!(
        "{:?}",
        log.iter()
            .find(|e| matches!(e, Event::TranscriptSegment(_)))
            .unwrap()
    );
    for debug in [debug_segment, debug_event] {
        assert!(
            !debug.contains("secret"),
            "transcript text in Debug: {debug}"
        );
        assert!(debug.contains("text_bytes"));
    }
}

#[tokio::test]
async fn the_provider_gets_the_options_and_reported_timing_is_kept() {
    let call = Call::new().await;
    let c = call.join().await;
    let feed = feed_provider(&call, Duration::ZERO);
    let mut events = call.orch.subscribe_events();
    let mut log = Vec::new();
    let tid = call
        .orch
        .start_transcription_with(
            RecordingTarget::Connection(c.clone()),
            "feed",
            TranscriptionOptions::new()
                .with_language("it")
                .with_model("m1")
                .with_partial_results(true),
        )
        .await
        .unwrap();
    {
        let configs = feed.configs.lock().unwrap();
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].language.as_deref(), Some("it"));
        assert_eq!(configs[0].model.as_deref(), Some("m1"));
        assert!(configs[0].partial_results);
    }
    feed.feed(&c, "ciao", true);
    let reported_start = chrono::Utc::now() - chrono::Duration::seconds(2);
    feed.feed_segment(
        &c,
        AsrSegment::new(feed_result("reported", true))
            .with_started_at(reported_start)
            .with_duration(Duration::from_millis(900))
            .with_language("en")
            .with_model("provider-model"),
    );
    receive_until(&mut events, &mut log, "two segments", |log| {
        segments(log).len() == 2
    })
    .await;
    call.orch.stop_transcription(tid).await.unwrap();
    drain(&mut events, &mut log);
    let segs = segments(&log);
    assert_eq!(
        segs[0].language.as_deref(),
        Some("it"),
        "the requested language fills in"
    );
    assert_eq!(segs[0].model.as_deref(), Some("m1"));
    assert!(segs[0].start_is_estimated);
    assert_eq!(
        segs[1].language.as_deref(),
        Some("en"),
        "the provider's language wins"
    );
    assert_eq!(segs[1].model.as_deref(), Some("provider-model"));
    assert!(!segs[1].start_is_estimated);
    assert_eq!(segs[1].started_at, reported_start);
    assert_eq!(segs[1].duration, Some(Duration::from_millis(900)));
}

#[tokio::test]
async fn a_stop_right_after_start_still_ends_its_leg_and_the_run() {
    // The stop runs before the leg task is first polled, when its gate and
    // its stop are both ready. Repeated, so the scheduler's choice is hit.
    for _ in 0..25 {
        let call = Call::new().await;
        let c = call.join().await;
        let _feed = feed_provider(&call, Duration::ZERO);
        let mut events = call.orch.subscribe_events();
        let mut log = Vec::new();
        let tid = call
            .orch
            .start_transcription_with(
                RecordingTarget::Connection(c.clone()),
                "feed",
                TranscriptionOptions::new(),
            )
            .await
            .unwrap();
        call.orch.stop_transcription(tid).await.unwrap();
        receive_until(&mut events, &mut log, "the run to end", |log| {
            !run_ends(log).is_empty()
        })
        .await;
        drain(&mut events, &mut log);
        assert_eq!(
            leg_ends(&log),
            vec![(c.clone(), TranscriptionEndReason::Stopped)],
            "an announced leg ends once, even when stopped at once"
        );
        assert_eq!(run_ends(&log), vec![(TranscriptionEndReason::Stopped, 0)]);
        assert!(matches!(log.last(), Some(Event::TranscriptionEnded { .. })));
    }
}

#[tokio::test]
async fn a_late_joiner_whose_stream_opens_after_the_run_ends_emits_nothing() {
    let call = Call::new().await;
    let a = call.join().await;
    let feed = feed_provider(&call, Duration::ZERO);
    let mut events = call.orch.subscribe_events();
    let mut log = Vec::new();
    let tid = call
        .orch
        .start_transcription_with(
            RecordingTarget::Session(call.session_id.clone()),
            "feed",
            TranscriptionOptions::new(),
        )
        .await
        .unwrap();
    eventually(|| feed.opened.load(Ordering::SeqCst) == 1, "a's stream").await;
    feed.open_delay_ms.store(400, Ordering::SeqCst);
    let b = call.join().await;
    eventually(
        || feed.opening.load(Ordering::SeqCst) == 2,
        "b's stream to begin opening",
    )
    .await;
    call.orch.stop_transcription(tid).await.unwrap();
    // b's open finishes after the run has ended.
    tokio::time::sleep(Duration::from_millis(800)).await;
    drain(&mut events, &mut log);
    let end = log
        .iter()
        .position(|e| matches!(e, Event::TranscriptionEnded { .. }))
        .expect("the run ended");
    assert_eq!(end, log.len() - 1, "the run's end is its last event");
    assert!(
        leg_ends(&log)
            .iter()
            .all(|(connection, _)| connection != &b),
        "a late stream that opens after the end runs no leg: {:?}",
        leg_ends(&log)
    );
    assert_eq!(
        leg_ends(&log).len(),
        1,
        "only a's leg ran: {:?}",
        leg_ends(&log)
    );
    assert!(
        feed.closed.lock().unwrap().contains(&b),
        "the refused stream is closed"
    );
    assert!(segments(&log).is_empty());
    let _ = a;
}

#[tokio::test]
async fn a_connection_run_ends_when_its_only_leg_fails() {
    let call = Call::new().await;
    let c = call.join().await;
    let feed = feed_provider(&call, Duration::ZERO);
    feed.reject_push.lock().unwrap().insert(c.clone());
    let mut events = call.orch.subscribe_events();
    let mut log = Vec::new();
    let tid = call
        .orch
        .start_transcription_with(
            RecordingTarget::Connection(c.clone()),
            "feed",
            TranscriptionOptions::new(),
        )
        .await
        .unwrap();
    eventually(|| feed.opened.load(Ordering::SeqCst) == 1, "the stream").await;
    call.send(&c, 1).await;
    receive_until(&mut events, &mut log, "the run to end", |log| {
        !run_ends(log).is_empty()
    })
    .await;
    drain(&mut events, &mut log);
    assert_eq!(
        leg_ends(&log),
        vec![(
            c.clone(),
            TranscriptionEndReason::Failed(TranscriptionFailure::PushFailed)
        )]
    );
    assert_eq!(
        run_ends(&log),
        vec![(
            TranscriptionEndReason::Failed(TranscriptionFailure::PushFailed),
            0
        )],
        "the failure of a Connection run's only leg is what ends it"
    );
    assert!(
        call.orch.stop_transcription(tid).await.is_err(),
        "the run is no longer live"
    );
}

#[tokio::test]
async fn a_late_joiner_whose_stream_does_not_open_is_reported_once_and_the_run_goes_on() {
    let call = Call::new().await;
    let a = call.join().await;
    let feed = feed_provider(&call, Duration::ZERO);
    let mut events = call.orch.subscribe_events();
    let mut log = Vec::new();
    let tid = call
        .orch
        .start_transcription_with(
            RecordingTarget::Session(call.session_id.clone()),
            "feed",
            TranscriptionOptions::new(),
        )
        .await
        .unwrap();
    eventually(|| feed.opened.load(Ordering::SeqCst) == 1, "a's stream").await;
    feed.fail_opens.store(true, Ordering::SeqCst);
    let b = call.join().await;
    eventually(
        || feed.opening.load(Ordering::SeqCst) == 2,
        "b's open to be attempted",
    )
    .await;
    receive_until(&mut events, &mut log, "b's failed leg", |log| {
        leg_ends(log).iter().any(|(c, _)| c == &b)
    })
    .await;
    // Give coverage time to retry, and check that the retry reports nothing.
    tokio::time::sleep(Duration::from_millis(300)).await;
    feed.fail_opens.store(false, Ordering::SeqCst);
    feed.feed(&a, "still here", true);
    receive_until(&mut events, &mut log, "a's segment", |log| {
        segments(log).len() == 1
    })
    .await;
    call.orch.stop_transcription(tid).await.unwrap();
    drain(&mut events, &mut log);
    assert_eq!(
        leg_ends(&log)
            .into_iter()
            .filter(|(c, _)| c == &b)
            .collect::<Vec<_>>(),
        vec![(
            b.clone(),
            TranscriptionEndReason::Failed(TranscriptionFailure::OpenFailed)
        )],
        "b's failed open is reported once"
    );
    assert_eq!(
        run_ends(&log),
        vec![(TranscriptionEndReason::Stopped, 1)],
        "the run goes on past one member's failed open"
    );
}
