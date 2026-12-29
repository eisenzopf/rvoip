//! P5 — recording + AI attach acceptance.
//! Bridge / adapter integration: minimal stub adapter that returns a
//! single MediaStream so the recording pump has something to consume.

use bytes::Bytes;
use chrono::Utc;
use rvoip_core::adapter::{
    AdapterEvent, AdapterKind, ConnectionAdapter, ConnectionHandle, EndReason, OriginateRequest,
    RejectReason, SignatureHeaders, TransferTarget,
};
use rvoip_core::capability::{CapabilityDescriptor, CodecInfo, NegotiatedCodecs};
use rvoip_core::commands::{AiAttachOptions, InboundAction, RecordingTarget};
use rvoip_core::config::Config;
use rvoip_core::connection::{Connection, ConnectionState, Direction, Transport, TransportHandle};
use rvoip_core::conversation::ConversationPolicy;
use rvoip_core::error::{Result as RvResult, RvoipError};
use rvoip_core::events::Event;
use rvoip_core::identity::IdentityAssurance;
use rvoip_core::ids::{ConnectionId, ParticipantId, StreamId, TenantId};
use rvoip_core::message::Message;
use rvoip_core::orchestrator::Orchestrator;
use rvoip_core::session::SessionMedium;
use rvoip_core::stream::{MediaFrame, MediaStream, QualitySnapshot, StreamKind};
use rvoip_harness::{ListenOnlyDialog, NoOpAsrProvider, NoOpTtsProvider, VecRecordingSink};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

struct OneStreamAdapter {
    inbound: Mutex<Option<mpsc::Receiver<AdapterEvent>>>,
    stream: Arc<TestStream>,
    transport: Transport,
    snapshot_mode: std::sync::atomic::AtomicUsize,
    snapshot_calls: std::sync::atomic::AtomicUsize,
    snapshot_inflight: std::sync::atomic::AtomicUsize,
}

struct TestStream {
    id: StreamId,
    /// Taken by [`TestStream::close_inbound`] to end the source.
    inbound_tx: Mutex<Option<mpsc::Sender<MediaFrame>>>,
    inbound_rx: Mutex<Option<mpsc::Receiver<MediaFrame>>>,
    outbound_tx: mpsc::Sender<MediaFrame>,

    outbound_rx: Mutex<Option<mpsc::Receiver<MediaFrame>>>,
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
        QualitySnapshot {
            jitter_ms: 0.0,
            packet_loss_pct: 0.0,
            mos: None,
            ..Default::default()
        }
    }
    async fn close(self: Arc<Self>) -> RvResult<()> {
        Ok(())
    }
}

impl TestStream {
    fn inbound(&self) -> mpsc::Sender<MediaFrame> {
        self.inbound_tx
            .lock()
            .unwrap()
            .clone()
            .expect("inbound source already closed")
    }

    /// Drop the stream's own inbound sender. Once no other sender is held,
    /// the media graph sees the source end and terminates its routes.
    fn close_inbound(&self) {
        self.inbound_tx.lock().unwrap().take();
    }
}

impl OneStreamAdapter {
    fn new() -> (Arc<Self>, mpsc::Sender<AdapterEvent>, Arc<TestStream>) {
        let (tx, rx) = mpsc::channel(16);
        let (in_tx, in_rx) = mpsc::channel::<MediaFrame>(64);
        let (out_tx, out_rx) = mpsc::channel::<MediaFrame>(64);
        let stream = Arc::new(TestStream {
            id: StreamId::new(),
            inbound_tx: Mutex::new(Some(in_tx)),
            inbound_rx: Mutex::new(Some(in_rx)),
            outbound_tx: out_tx,
            outbound_rx: Mutex::new(Some(out_rx)),
        });
        let a = Arc::new(Self {
            inbound: Mutex::new(Some(rx)),
            stream: stream.clone(),
            transport: Transport::Sip,
            snapshot_mode: std::sync::atomic::AtomicUsize::new(0),
            snapshot_calls: std::sync::atomic::AtomicUsize::new(0),
            snapshot_inflight: std::sync::atomic::AtomicUsize::new(0),
        });
        (a, tx, stream)
    }
}

#[async_trait::async_trait]
impl ConnectionAdapter for OneStreamAdapter {
    fn transport(&self) -> Transport {
        self.transport
    }
    async fn resource_snapshot(
        &self,
    ) -> RvResult<Option<rvoip_core::resources::AdapterResourceCounts>> {
        use std::sync::atomic::Ordering;
        self.snapshot_calls.fetch_add(1, Ordering::SeqCst);
        match self.snapshot_mode.load(Ordering::SeqCst) {
            1 => {
                let mut counts = rvoip_core::resources::AdapterResourceCounts::default();
                counts.registered_connections = Some(0);
                Ok(Some(counts))
            }
            2 => {
                struct Inflight<'a>(&'a std::sync::atomic::AtomicUsize);
                impl Drop for Inflight<'_> {
                    fn drop(&mut self) {
                        self.0.fetch_sub(1, Ordering::SeqCst);
                    }
                }
                self.snapshot_inflight.fetch_add(1, Ordering::SeqCst);
                let _guard = Inflight(&self.snapshot_inflight);
                std::future::pending().await
            }
            3 => Err(RvoipError::InvalidState("private adapter failure detail")),
            _ => Ok(None),
        }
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

async fn setup() -> (
    Arc<Orchestrator>,
    mpsc::Sender<AdapterEvent>,
    Arc<TestStream>,
    ConnectionId,
) {
    setup_with_quotas(None).await
}

async fn setup_with_quotas(
    quotas: Option<rvoip_core::config::TenantQuotas>,
) -> (
    Arc<Orchestrator>,
    mpsc::Sender<AdapterEvent>,
    Arc<TestStream>,
    ConnectionId,
) {
    setup_with_config(Config::default(), quotas).await
}

async fn setup_with_config(
    config: Config,
    quotas: Option<rvoip_core::config::TenantQuotas>,
) -> (
    Arc<Orchestrator>,
    mpsc::Sender<AdapterEvent>,
    Arc<TestStream>,
    ConnectionId,
) {
    let orch = Orchestrator::new(config);
    let (adapter, tx, stream) = OneStreamAdapter::new();
    orch.register(adapter).unwrap();
    let tenant = TenantId::new();
    if let Some(quotas) = quotas {
        orch.set_tenant_quotas(tenant.clone(), quotas).unwrap();
    }
    let cid = orch
        .open_conversation(tenant, ConversationPolicy::default(), HashMap::new())
        .await
        .unwrap();
    let sid = orch
        .start_session(cid, SessionMedium::Voice, vec![])
        .await
        .unwrap();
    let connid = ConnectionId::new();
    tx.send(AdapterEvent::InboundConnection {
        connection: Connection {
            id: connid.clone(),
            session_id: sid.clone(),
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
        },
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    orch.route_inbound_connection(
        connid.clone(),
        InboundAction::Accept {
            session_id: sid,
            participant_id: ParticipantId::new(),
        },
    )
    .await
    .unwrap();
    (orch, tx, stream, connid)
}

/// Without a Session vCon there is nothing to refer to.
#[tokio::test]
async fn recording_complete_has_no_vcon_ref_without_a_session_vcon() {
    let mut config = Config::default();
    config.capture_session_vcon = false;
    let (orch, _tx, _stream, connid) = setup_with_config(config, None).await;
    orch.register_recording_sink("plain", Arc::new(VecRecordingSink::new("memory:rec/plain")));
    let mut events = orch.subscribe_events();
    let recording = orch
        .start_recording(RecordingTarget::Connection(connid), "plain")
        .await
        .unwrap();
    orch.stop_recording(recording.clone()).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("RecordingComplete arrives")
            .expect("event channel open");
        if let Event::RecordingComplete {
            recording_id,
            vcon_ref,
            ..
        } = event
        {
            assert_eq!(recording_id, recording);
            assert!(vcon_ref.is_none());
            break;
        }
    }
}

#[tokio::test]
async fn recording_collects_frames_and_stop_produces_artifact() {
    let (orch, _tx, stream, connid) = setup().await;
    let sink = Arc::new(VecRecordingSink::new("memory:rec/test"));
    orch.register_recording_sink("test", sink.clone());

    let rid = orch
        .start_recording(RecordingTarget::Connection(connid), "test")
        .await
        .unwrap();
    // Push two frames in.
    for i in 0..2 {
        stream
            .inbound()
            .send(MediaFrame {
                stream_id: stream.id.clone(),
                kind: StreamKind::Audio,
                payload: Bytes::from(vec![i as u8; 4]),
                timestamp_rtp: 0,
                captured_at: Utc::now(),
                payload_type: Some(111),
            })
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(80)).await;
    let artifact = orch.stop_recording(rid).await.unwrap();
    assert_eq!(artifact.bytes_written, 8);
    assert_eq!(sink.bytes().len(), 8);
}

/// TTS provider emitting a fixed number of destination-encoded frames, so a
/// test can assert exactly what `play_audio` pumped into the stream. It
/// records the request so tests can check what the provider was told.
struct CountedTts {
    frames: usize,
    request_seen: Arc<Mutex<Option<rvoip_harness::TtsRequest>>>,
}

impl CountedTts {
    fn new(frames: usize) -> Self {
        Self {
            frames,
            request_seen: Arc::default(),
        }
    }
}

struct CountedPlayback {
    remaining: Mutex<usize>,
    codec: CodecInfo,
}

#[async_trait::async_trait]
impl rvoip_harness::TtsPlayback for CountedPlayback {
    fn audio_format(&self) -> rvoip_harness::TtsAudioFormat {
        rvoip_harness::TtsAudioFormat::Encoded {
            codec: self.codec.clone(),
        }
    }
    async fn next_frame(&self) -> Option<MediaFrame> {
        let mut remaining = self.remaining.lock().unwrap();
        if *remaining == 0 {
            return None;
        }
        *remaining -= 1;
        Some(MediaFrame {
            stream_id: StreamId::new(),
            kind: StreamKind::Audio,
            payload: Bytes::from(vec![0x7f]),
            timestamp_rtp: 0,
            captured_at: Utc::now(),
            payload_type: Some(0),
        })
    }
    async fn cancel(&self) -> RvResult<()> {
        Ok(())
    }
}

#[async_trait::async_trait]
impl rvoip_harness::TtsProvider for CountedTts {
    async fn synthesize(
        &self,
        request: rvoip_harness::TtsRequest,
    ) -> RvResult<Box<dyn rvoip_harness::TtsPlayback>> {
        let codec = request
            .destination_codec
            .clone()
            .expect("play_audio names the destination codec");
        *self.request_seen.lock().unwrap() = Some(request);
        Ok(Box::new(CountedPlayback {
            remaining: Mutex::new(self.frames),
            codec,
        }))
    }
}

/// A spoken prompt must reach the connection's audio stream through the
/// orchestrator's own TTS registry — the adapter contributes only the
/// stream, never a TTS stack. This is the path call-control PlayPrompt
/// rides on transports whose adapters do not implement `play_audio`.
#[tokio::test]
async fn play_audio_tts_pumps_synthesized_frames_into_the_stream() {
    let (orch, _tx, stream, connid) = setup().await;
    let tts = Arc::new(CountedTts::new(5));
    let request_seen = Arc::clone(&tts.request_seen);
    orch.register_tts_provider("counted", tts);

    let _handle = orch
        .play_audio(
            connid,
            rvoip_core::commands::AudioSource::TtsRequest {
                provider_ref: "counted".into(),
                text: "prompt under test".into(),
                voice: None,
            },
        )
        .await
        .unwrap();

    let mut outbound = stream.outbound_rx.lock().unwrap().take().unwrap();
    let mut received = 0_usize;
    while received < 5 {
        match tokio::time::timeout(Duration::from_millis(500), outbound.recv()).await {
            Ok(Some(_)) => received += 1,
            _ => break,
        }
    }
    assert_eq!(received, 5, "all synthesized frames reach the stream");
    let request = request_seen.lock().unwrap().take().expect("synthesized");
    let codec = request.destination_codec.expect("destination codec");
    assert_eq!(codec.name, "PCMU");
    assert_eq!(codec.clock_rate_hz, 8_000);
    assert_eq!(codec.channels, 1);
    assert_eq!(
        request.sample_rate_hz, None,
        "an RTP clock rate is never passed off as a PCM rate"
    );
}

#[tokio::test]
async fn attach_ai_emits_ai_attached_and_detach_cleanly() {
    let (orch, _tx, _stream, connid) = setup().await;
    orch.register_asr_provider("noop", Arc::new(NoOpAsrProvider));
    orch.register_tts_provider("noop", Arc::new(NoOpTtsProvider));
    orch.register_dialog_provider("noop", Arc::new(ListenOnlyDialog));

    let mut events = orch.subscribe_events();
    let aid = orch
        .attach_ai(connid, AiAttachOptions::new("noop"))
        .await
        .unwrap();
    let mut saw = false;
    for _ in 0..5 {
        match tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
            Ok(Ok(Event::AiAttached { attachment_id, .. })) if attachment_id == aid => {
                saw = true;
                break;
            }
            Ok(Ok(_)) => continue,
            _ => break,
        }
    }
    assert!(saw, "AiAttached emitted");

    orch.detach(rvoip_core::commands::AttachmentRef::Ai(aid))
        .await
        .unwrap();
}

struct ObservedTts {
    requested: Arc<tokio::sync::Notify>,
    cancelled: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl rvoip_harness::TtsProvider for ObservedTts {
    async fn synthesize(
        &self,
        _: rvoip_harness::TtsRequest,
    ) -> RvResult<Box<dyn rvoip_harness::TtsPlayback>> {
        Ok(Box::new(ObservedPlayback {
            requested: self.requested.clone(),
            cancelled: self.cancelled.clone(),
        }))
    }
}
struct ObservedPlayback {
    requested: Arc<tokio::sync::Notify>,
    cancelled: Arc<tokio::sync::Notify>,
}
#[async_trait::async_trait]
impl rvoip_harness::TtsPlayback for ObservedPlayback {
    fn audio_format(&self) -> rvoip_harness::TtsAudioFormat {
        rvoip_harness::TtsAudioFormat::Encoded {
            codec: CodecInfo {
                name: "PCMU".into(),
                clock_rate_hz: 8_000,
                channels: 1,
                fmtp: None,
                payload_type: None,
            },
        }
    }
    async fn next_frame(&self) -> Option<MediaFrame> {
        self.requested.notify_one();
        Some(playback_test_frame())
    }
    async fn cancel(&self) -> RvResult<()> {
        self.cancelled.notify_one();
        Ok(())
    }
}
fn playback_test_frame() -> MediaFrame {
    MediaFrame {
        stream_id: StreamId::new(),
        kind: StreamKind::Audio,
        payload: Bytes::from_static(&[0xff]),
        timestamp_rtp: 0,
        captured_at: Utc::now(),
        payload_type: Some(0),
    }
}
async fn blocked_playback(
    orch: &Orchestrator,
    stream: &TestStream,
    conn: ConnectionId,
) -> (
    rvoip_core::adapter::PlaybackHandle,
    Arc<tokio::sync::Notify>,
) {
    // Fill the bounded queue before starting the provider: its first frame
    // must block on output, rather than relying on a timing-sensitive sleep.
    for _ in 0..stream.outbound_tx.max_capacity() {
        stream.outbound_tx.try_send(playback_test_frame()).unwrap();
    }
    let requested = Arc::new(tokio::sync::Notify::new());
    let cancelled = Arc::new(tokio::sync::Notify::new());
    orch.register_tts_provider(
        "observed",
        Arc::new(ObservedTts {
            requested: requested.clone(),
            cancelled: cancelled.clone(),
        }),
    );
    let handle = orch
        .play_audio(
            conn,
            rvoip_core::commands::AudioSource::TtsRequest {
                provider_ref: "observed".into(),
                text: "test".into(),
                voice: None,
            },
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), requested.notified())
        .await
        .unwrap();
    (handle, cancelled)
}
#[tokio::test]
async fn playback_cancel_interrupts_a_full_output_queue() {
    let (orch, _tx, stream, conn) = setup().await;
    let (handle, cancelled) = blocked_playback(&orch, &stream, conn).await;
    handle.cancel().unwrap();
    tokio::time::timeout(Duration::from_secs(1), cancelled.notified())
        .await
        .unwrap();
    orch.drain_playback_tasks().await;
    assert_eq!(orch.playback_task_count(), 0);
}
#[tokio::test]
async fn playback_terminal_connection_cancels_blocked_output() {
    let (orch, tx, stream, conn) = setup().await;
    let (handle, cancelled) = blocked_playback(&orch, &stream, conn.clone()).await;
    tx.send(AdapterEvent::Ended {
        connection_id: conn,
        reason: EndReason::Normal,
    })
    .await
    .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), handle.wait())
            .await
            .unwrap()
            .unwrap(),
        rvoip_core::adapter::PlaybackOutcome::Cancelled
    );
    tokio::time::timeout(Duration::from_secs(1), cancelled.notified())
        .await
        .unwrap();
    orch.drain_playback_tasks().await;
    assert_eq!(orch.playback_task_count(), 0);
}
#[tokio::test]
async fn playback_drain_joins_workers_and_rejects_restart() {
    let (orch, _tx, stream, conn) = setup().await;
    let (handle, cancelled) = blocked_playback(&orch, &stream, conn.clone()).await;
    orch.drain_playback_tasks().await;
    assert_eq!(
        handle.wait().await.unwrap(),
        rvoip_core::adapter::PlaybackOutcome::Cancelled
    );
    tokio::time::timeout(Duration::from_secs(1), cancelled.notified())
        .await
        .unwrap();
    assert_eq!(orch.playback_task_count(), 0);
    assert!(orch
        .play_audio(
            conn,
            rvoip_core::commands::AudioSource::TtsRequest {
                provider_ref: "observed".into(),
                text: "test".into(),
                voice: None,
            }
        )
        .await
        .is_err());
}
#[tokio::test]
async fn playback_reports_completion_and_delivery_failure() {
    let (orch, _tx, stream, conn) = setup().await;
    orch.register_tts_provider("counted", Arc::new(CountedTts::new(5)));
    let source = || rvoip_core::commands::AudioSource::TtsRequest {
        provider_ref: "counted".into(),
        text: "test".into(),
        voice: None,
    };
    assert_eq!(
        orch.play_audio(conn.clone(), source())
            .await
            .unwrap()
            .wait()
            .await
            .unwrap(),
        rvoip_core::adapter::PlaybackOutcome::Completed
    );
    drop(stream.outbound_rx.lock().unwrap().take());
    assert_eq!(
        orch.play_audio(conn, source())
            .await
            .unwrap()
            .wait()
            .await
            .unwrap(),
        rvoip_core::adapter::PlaybackOutcome::Failed
    );
    orch.drain_playback_tasks().await;
}

#[tokio::test(start_paused = true)]
async fn pcm_playback_paces_wire_frames_and_completes() {
    let (orch, _tx, stream, conn) = setup().await;
    let (mut input, source) = rvoip_core::playback::PcmPlaybackSource::channel(8_000, 2).unwrap();
    let handle = orch.play_pcm(conn, source).await.unwrap();
    input.send(&[1000; 160]).await.unwrap();
    input.finish(&[1000; 160]).await.unwrap();
    let mut output = stream.outbound_rx.lock().unwrap().take().unwrap();
    let a = tokio::time::timeout(Duration::from_secs(1), output.recv())
        .await
        .unwrap()
        .unwrap();
    let a_at = tokio::time::Instant::now();
    let b = tokio::time::timeout(Duration::from_secs(1), output.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(a.payload.as_ref(), &[0xce; 160]);
    assert_eq!(a.stream_id, stream.id);
    assert_eq!(a.payload_type, Some(0));
    assert_eq!(b.timestamp_rtp.wrapping_sub(a.timestamp_rtp), 160);
    assert_eq!(a_at.elapsed(), Duration::from_millis(20), "paced delivery");
    assert_eq!(
        handle.wait().await.unwrap(),
        rvoip_core::adapter::PlaybackOutcome::Completed
    );
    orch.drain_playback_tasks().await;
    assert_eq!(orch.playback_task_count(), 0);
}

#[tokio::test]
async fn pcm_playback_teardown_cancels_an_idle_source_and_closes_its_producer() {
    let (orch, tx, _stream, conn) = setup().await;
    let (mut input, source) = rvoip_core::playback::PcmPlaybackSource::channel(8_000, 1).unwrap();
    let handle = orch.play_pcm(conn.clone(), source).await.unwrap();
    tx.send(AdapterEvent::Ended {
        connection_id: conn,
        reason: EndReason::Normal,
    })
    .await
    .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), handle.wait())
            .await
            .unwrap()
            .unwrap(),
        rvoip_core::adapter::PlaybackOutcome::Cancelled
    );
    assert!(input.send(&[0; 160]).await.is_err());
    orch.drain_playback_tasks().await;
}

#[tokio::test]
async fn pcm_playback_cancel_interrupts_blocked_delivery() {
    let (orch, _tx, stream, conn) = setup().await;
    for _ in 0..stream.outbound_tx.max_capacity() {
        stream.outbound_tx.try_send(playback_test_frame()).unwrap();
    }
    let (mut input, source) = rvoip_core::playback::PcmPlaybackSource::channel(8_000, 1).unwrap();
    input.send(&[0; 160]).await.unwrap();
    let handle = orch.play_pcm(conn, source).await.unwrap();
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    handle.cancel().unwrap();
    // Admission of a new chunk may race cancellation, so wait for receiver
    // closure rather than assuming the cancellation send joins the task.
    tokio::time::timeout(Duration::from_secs(1), async {
        while input.send(&[0; 160]).await.is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    orch.drain_playback_tasks().await;
    assert_eq!(orch.playback_task_count(), 0);
}

#[tokio::test]
async fn resource_snapshot_separates_live_objects_from_retained_terminal_state() {
    use rvoip_core::resources::AdapterResourceObservation;
    let (orch, tx, _stream, conn) = setup().await;
    let session = orch.session_of(&conn).unwrap();
    let conversation = orch
        .session(&session)
        .unwrap()
        .read()
        .unwrap()
        .conversation_id
        .clone();
    let before = orch
        .resource_snapshot(Duration::from_millis(50))
        .await
        .unwrap();
    assert_eq!(before.core.conversations.live, 1);
    assert_eq!(before.core.sessions.live, 1);
    assert_eq!(before.core.connection_routes, 1);
    assert_eq!(before.core.retained_connection_ids, 1);
    assert_eq!(before.core.retired_connection_ids, 0);
    assert_eq!(
        before.adapters[0].observation,
        AdapterResourceObservation::Unsupported
    );
    tx.send(AdapterEvent::Ended {
        connection_id: conn.clone(),
        reason: EndReason::Normal,
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while orch
            .resource_snapshot(Duration::ZERO)
            .await
            .unwrap()
            .core
            .connection_routes
            != 0
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    orch.end_session(session.clone(), EndReason::Normal)
        .await
        .unwrap();
    orch.close_conversation(conversation.clone(), false)
        .await
        .unwrap();
    orch.spawn_media_quality_sampler(Duration::from_secs(60));
    let after = orch
        .resource_snapshot(Duration::from_millis(50))
        .await
        .unwrap();
    assert_eq!(after.core.conversations.live, 0);
    assert_eq!(after.core.conversations.retained_terminal, 1);
    assert_eq!(after.core.sessions.live, 0);
    assert_eq!(after.core.sessions.retained_terminal, 1);
    assert_eq!(after.core.retained_connection_ids, 1);
    assert_eq!(after.core.retired_connection_ids, 1);
    assert_eq!(after.core.periodic_workers, 1);
    let json = serde_json::to_string(&after).unwrap();
    for id in [
        conn.to_string(),
        session.to_string(),
        conversation.to_string(),
    ] {
        assert!(!json.contains(&id));
    }
    orch.drain_connection_lifecycle_tasks().await;
    assert_eq!(
        orch.resource_snapshot(Duration::ZERO)
            .await
            .unwrap()
            .core
            .periodic_workers,
        0
    );
}

#[tokio::test]
async fn resource_snapshot_collects_concurrently_and_drops_timed_out_hooks() {
    use rvoip_core::resources::AdapterResourceObservation;
    use std::sync::atomic::Ordering;
    let orch = Orchestrator::new(Config::default());
    let mut adapters = Vec::new();
    for (transport, mode) in [
        (Transport::Sip, 1),
        (Transport::WebRtc, 2),
        (Transport::Vapi, 3),
    ] {
        let (mut adapter, _events, _stream) = OneStreamAdapter::new();
        Arc::get_mut(&mut adapter).unwrap().transport = transport;
        adapter.snapshot_mode.store(mode, Ordering::SeqCst);
        orch.register(adapter.clone()).unwrap();
        adapters.push(adapter);
    }
    let snapshot = tokio::time::timeout(
        Duration::from_secs(1),
        orch.resource_snapshot(Duration::from_millis(30)),
    )
    .await
    .unwrap()
    .unwrap();
    let observation = |transport| {
        &snapshot
            .adapters
            .iter()
            .find(|item| item.transport == transport)
            .unwrap()
            .observation
    };
    let AdapterResourceObservation::Reported(counts) = observation(Transport::Sip) else {
        panic!("fast hook must complete despite another pending hook");
    };
    assert_eq!(counts.registered_connections, Some(0));
    assert_eq!(counts.allocated_media_ports, None);
    assert_eq!(
        observation(Transport::WebRtc),
        &AdapterResourceObservation::TimedOut
    );
    assert_eq!(
        observation(Transport::Vapi),
        &AdapterResourceObservation::Failed
    );
    assert_eq!(adapters[1].snapshot_inflight.load(Ordering::SeqCst), 0);
    assert!(!serde_json::to_string(&snapshot)
        .unwrap()
        .contains("private adapter failure detail"));
    orch.drain_connection_lifecycle_tasks().await;
}

#[tokio::test]
async fn resource_snapshot_zero_budget_skips_hooks() {
    use std::sync::atomic::Ordering;
    let orch = Orchestrator::new(Config::default());
    let (adapter, _events, _stream) = OneStreamAdapter::new();
    adapter.snapshot_mode.store(2, Ordering::SeqCst);
    orch.register(adapter.clone()).unwrap();
    let snapshot = orch.resource_snapshot(Duration::ZERO).await.unwrap();
    assert_eq!(
        snapshot.adapters[0].observation,
        rvoip_core::resources::AdapterResourceObservation::TimedOut
    );
    assert_eq!(adapter.snapshot_calls.load(Ordering::SeqCst), 0);
    orch.drain_connection_lifecycle_tasks().await;
}

#[tokio::test]
async fn resource_snapshot_zero_admission_capacity_has_zero_reservations() {
    let mut config = Config::default();
    config.max_concurrent_setups = 0;
    let orch = Orchestrator::new(config);
    let snapshot = orch.resource_snapshot(Duration::ZERO).await.unwrap();
    assert_eq!(snapshot.core.prepared_outbound_reservations, 0);
    assert_eq!(snapshot.core.connection_routes, 0);
    assert_eq!(snapshot.core.retired_connection_ids, 0);
    assert!(snapshot.adapters.is_empty());
}

// --- AI provider teardown -------------------------------------------------

/// Where a fake provider blocks forever.
#[derive(Clone, Copy, Debug, PartialEq)]
enum BlockAt {
    Push,
    Next,
    Dialog,
    Tts,
    /// The dialog session returns an error on the first turn.
    DialogFails,
    /// The dialog session ends the dialog on the first turn.
    DialogEnds,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum CloseMode {
    Ok,
    Fail,
    Hang,
}

#[derive(Default)]
struct TeardownProbe {
    opened: std::sync::atomic::AtomicUsize,
    closed: std::sync::atomic::AtomicUsize,
    sessions_closed: std::sync::atomic::AtomicUsize,
    blocked: std::sync::atomic::AtomicUsize,
    tts_cancelled: std::sync::atomic::AtomicUsize,
}

impl TeardownProbe {
    fn get(counter: &std::sync::atomic::AtomicUsize) -> usize {
        counter.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn bump(counter: &std::sync::atomic::AtomicUsize) {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    async fn block(&self) -> ! {
        Self::bump(&self.blocked);
        std::future::pending().await
    }
}

struct BlockingAsr {
    probe: Arc<TeardownProbe>,
    block: BlockAt,
    close: CloseMode,
}

struct BlockingAsrStream {
    probe: Arc<TeardownProbe>,
    block: BlockAt,
    close: CloseMode,
    yielded: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl rvoip_harness::AsrProvider for BlockingAsr {
    async fn open_stream(
        &self,
        _: ConnectionId,
        _: rvoip_harness::AsrConfig,
    ) -> RvResult<Box<dyn rvoip_harness::AsrStream>> {
        TeardownProbe::bump(&self.probe.opened);
        Ok(Box::new(BlockingAsrStream {
            probe: self.probe.clone(),
            block: self.block,
            close: self.close,
            yielded: std::sync::atomic::AtomicBool::new(false),
        }))
    }
}

#[async_trait::async_trait]
impl rvoip_harness::AsrStream for BlockingAsrStream {
    async fn push(&self, _: MediaFrame) -> RvResult<()> {
        if self.block == BlockAt::Push {
            self.probe.block().await;
        }
        Ok(())
    }
    async fn next(&self) -> Option<rvoip_harness::AsrResult> {
        let yields_once = matches!(
            self.block,
            BlockAt::Dialog | BlockAt::Tts | BlockAt::DialogFails | BlockAt::DialogEnds
        );
        if yields_once && !self.yielded.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return Some(rvoip_harness::AsrResult {
                stream_id: StreamId::new(),
                speaker: None,
                text: "hello".into(),
                confidence: 1.0,
                is_final: true,
            });
        }
        if self.block == BlockAt::Next {
            self.probe.block().await;
        }
        std::future::pending().await
    }
    async fn close(&self) -> RvResult<()> {
        TeardownProbe::bump(&self.probe.closed);
        match self.close {
            CloseMode::Ok => Ok(()),
            CloseMode::Fail => Err(RvoipError::InvalidState("fake close failure")),
            CloseMode::Hang => std::future::pending().await,
        }
    }
}

struct BlockingDialog {
    probe: Arc<TeardownProbe>,
    block: BlockAt,
}

#[async_trait::async_trait]
impl rvoip_harness::DialogProvider for BlockingDialog {
    async fn open(
        &self,
        _: rvoip_harness::DialogContext,
    ) -> RvResult<Box<dyn rvoip_harness::DialogSession>> {
        Ok(Box::new(BlockingSession {
            probe: self.probe.clone(),
            block: self.block,
        }))
    }
}

struct BlockingSession {
    probe: Arc<TeardownProbe>,
    block: BlockAt,
}

#[async_trait::async_trait]
impl rvoip_harness::DialogSession for BlockingSession {
    async fn close(&mut self, _: rvoip_core::AiTerminalOutcome) {
        TeardownProbe::bump(&self.probe.sessions_closed);
    }
    async fn turn(
        &mut self,
        _: &rvoip_harness::AsrResult,
    ) -> RvResult<rvoip_harness::DialogAction> {
        match self.block {
            BlockAt::Dialog => self.probe.block().await,
            BlockAt::Tts => Ok(rvoip_harness::DialogAction::Say {
                text: "hi".into(),
                voice: None,
            }),
            BlockAt::DialogFails => Err(RvoipError::InvalidState("dialog-failure-canary")),
            BlockAt::DialogEnds => Ok(rvoip_harness::DialogAction::End),
            _ => Ok(rvoip_harness::DialogAction::Listen),
        }
    }
}

struct BlockingTts {
    probe: Arc<TeardownProbe>,
}

struct BlockingPlayback {
    probe: Arc<TeardownProbe>,
}

#[async_trait::async_trait]
impl rvoip_harness::TtsProvider for BlockingTts {
    async fn synthesize(
        &self,
        _: rvoip_harness::TtsRequest,
    ) -> RvResult<Box<dyn rvoip_harness::TtsPlayback>> {
        Ok(Box::new(BlockingPlayback {
            probe: self.probe.clone(),
        }))
    }
}

#[async_trait::async_trait]
impl rvoip_harness::TtsPlayback for BlockingPlayback {
    fn audio_format(&self) -> rvoip_harness::TtsAudioFormat {
        rvoip_harness::TtsAudioFormat::Encoded {
            codec: CodecInfo {
                name: "PCMU".into(),
                clock_rate_hz: 8_000,
                channels: 1,
                fmtp: None,
                payload_type: None,
            },
        }
    }
    async fn next_frame(&self) -> Option<MediaFrame> {
        self.probe.block().await
    }
    async fn cancel(&self) -> RvResult<()> {
        TeardownProbe::bump(&self.probe.tts_cancelled);
        Ok(())
    }
}

struct AiFixture {
    orch: Arc<Orchestrator>,
    tx: mpsc::Sender<AdapterEvent>,
    connid: ConnectionId,
    stream: Arc<TestStream>,
    probe: Arc<TeardownProbe>,
}

async fn ai_fixture(
    block: BlockAt,
    close: CloseMode,
    quotas: Option<rvoip_core::config::TenantQuotas>,
) -> AiFixture {
    let (orch, tx, stream, connid) = setup_with_quotas(quotas).await;
    let probe = Arc::new(TeardownProbe::default());
    orch.register_asr_provider(
        "blocking",
        Arc::new(BlockingAsr {
            probe: probe.clone(),
            block,
            close,
        }),
    );
    orch.register_dialog_provider(
        "blocking",
        Arc::new(BlockingDialog {
            probe: probe.clone(),
            block,
        }),
    );
    orch.register_tts_provider(
        "blocking",
        Arc::new(BlockingTts {
            probe: probe.clone(),
        }),
    );
    // Keep inbound audio flowing so the push path has frames to block on.
    // The feeder holds only a weak sender, so `close_inbound` still ends the
    // source.
    let inbound = stream.inbound().downgrade();
    tokio::spawn(async move {
        loop {
            let Some(sender) = inbound.upgrade() else {
                break;
            };
            if sender.send(playback_test_frame()).await.is_err() {
                break;
            }
            drop(sender);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    AiFixture {
        orch,
        tx,
        connid,
        stream,
        probe,
    }
}

async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Collect this attachment's teardown events up to and including AiDetached.
async fn teardown_events(
    events: &mut tokio::sync::broadcast::Receiver<Event>,
    aid: &rvoip_core::ids::AiAttachmentId,
) -> Vec<Event> {
    let mut seen = Vec::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("AiDetached within the teardown bound")
            .expect("event channel open");
        match &event {
            Event::AiTeardownFailed { attachment_id, .. } if attachment_id == aid => {
                seen.push(event)
            }
            Event::AiDetached { attachment_id, .. } if attachment_id == aid => {
                seen.push(event);
                return seen;
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum TeardownPath {
    Detach,
    ConnectionEnd,
}

#[tokio::test]
async fn ai_teardown_closes_each_opened_stream_once_wherever_providers_block() {
    for block in [BlockAt::Push, BlockAt::Next, BlockAt::Dialog, BlockAt::Tts] {
        for path in [TeardownPath::Detach, TeardownPath::ConnectionEnd] {
            let fx = ai_fixture(block, CloseMode::Ok, None).await;
            let options = AiAttachOptions::new("blocking");
            let aid = fx.orch.attach_ai(fx.connid.clone(), options).await.unwrap();
            let probe = fx.probe.clone();
            wait_until(&format!("{block:?} to block"), || {
                TeardownProbe::get(&probe.blocked) > 0
            })
            .await;

            let mut events = fx.orch.subscribe_events();
            match path {
                TeardownPath::Detach => fx
                    .orch
                    .detach(rvoip_core::commands::AttachmentRef::Ai(aid.clone()))
                    .await
                    .unwrap(),
                TeardownPath::ConnectionEnd => fx
                    .tx
                    .send(AdapterEvent::Ended {
                        connection_id: fx.connid.clone(),
                        reason: EndReason::Normal,
                    })
                    .await
                    .unwrap(),
            }
            let seen = teardown_events(&mut events, &aid).await;
            assert_eq!(
                seen.len(),
                1,
                "{block:?}/{path:?}: clean teardown emits only AiDetached: {seen:?}"
            );
            assert_eq!(TeardownProbe::get(&fx.probe.opened), 1);
            assert_eq!(
                TeardownProbe::get(&fx.probe.closed),
                1,
                "{block:?}/{path:?}: every opened ASR stream is closed exactly once"
            );
            assert_eq!(
                TeardownProbe::get(&fx.probe.sessions_closed),
                1,
                "{block:?}/{path:?}: every opened dialog session is closed exactly once"
            );
            if block == BlockAt::Tts {
                assert_eq!(
                    TeardownProbe::get(&fx.probe.tts_cancelled),
                    1,
                    "{path:?}: in-flight TTS playback is cancelled through the provider"
                );
            }
        }
    }
}

/// Teardown paths that do not go through `detach` or the Connection's own end
/// event: the attachment's media route failing, and its Conversation closing.
#[derive(Clone, Copy, Debug)]
enum OwnerLossPath {
    /// The Connection's inbound source closes, so the AI tap route reaches
    /// `MediaGraphRouteTerminalReason::SourceClosed`.
    RouteFailure,
    /// `close_conversation(.., force = true)` ends the Session under the AI.
    ConversationClose,
}

async fn lose_ai_owner(fx: &AiFixture, path: OwnerLossPath) {
    match path {
        OwnerLossPath::RouteFailure => fx.stream.close_inbound(),
        OwnerLossPath::ConversationClose => {
            let session_id = fx
                .orch
                .session_of(&fx.connid)
                .expect("AI connection session");
            let conversation_id = fx
                .orch
                .session(&session_id)
                .expect("session handle")
                .read()
                .expect("session lock")
                .conversation_id
                .clone();
            let started = tokio::time::Instant::now();
            fx.orch
                .close_conversation(conversation_id, true)
                .await
                .expect("force-close conversation");
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "closing the conversation does not wait on the provider"
            );
        }
    }
}

#[tokio::test]
async fn route_failure_and_conversation_close_tear_down_ai_providers() {
    for block in [BlockAt::Push, BlockAt::Next, BlockAt::Dialog, BlockAt::Tts] {
        for path in [
            OwnerLossPath::RouteFailure,
            OwnerLossPath::ConversationClose,
        ] {
            let fx = ai_fixture(block, CloseMode::Ok, None).await;
            let options = AiAttachOptions::new("blocking");
            let aid = fx.orch.attach_ai(fx.connid.clone(), options).await.unwrap();
            let probe = fx.probe.clone();
            wait_until(&format!("{block:?} to block"), || {
                TeardownProbe::get(&probe.blocked) > 0
            })
            .await;

            let mut events = fx.orch.subscribe_events();
            lose_ai_owner(&fx, path).await;
            let seen = teardown_events(&mut events, &aid).await;
            assert_eq!(
                seen.len(),
                1,
                "{block:?}/{path:?}: clean teardown emits only AiDetached: {seen:?}"
            );
            assert_eq!(TeardownProbe::get(&fx.probe.opened), 1);
            assert_eq!(
                TeardownProbe::get(&fx.probe.closed),
                1,
                "{block:?}/{path:?}: every opened ASR stream is closed exactly once"
            );
            assert_eq!(
                TeardownProbe::get(&fx.probe.sessions_closed),
                1,
                "{block:?}/{path:?}: every opened dialog session is closed exactly once"
            );
            if block == BlockAt::Tts {
                assert_eq!(
                    TeardownProbe::get(&fx.probe.tts_cancelled),
                    1,
                    "{path:?}: in-flight TTS playback is cancelled through the provider"
                );
            }
            // Nothing reports or closes the attachment a second time.
            tokio::time::sleep(Duration::from_millis(50)).await;
            while let Ok(event) = events.try_recv() {
                assert!(
                    !matches!(&event, Event::AiDetached { attachment_id, .. } if attachment_id == &aid),
                    "{block:?}/{path:?}: AiDetached reported twice"
                );
            }
            assert_eq!(TeardownProbe::get(&fx.probe.closed), 1);
        }
    }
}

#[tokio::test]
async fn route_failure_and_conversation_close_report_slow_or_failed_provider_close() {
    for (close, expected) in [
        (
            CloseMode::Hang,
            rvoip_core::ProviderTeardownFailure::TimedOut,
        ),
        (
            CloseMode::Fail,
            rvoip_core::ProviderTeardownFailure::CloseFailed,
        ),
    ] {
        for path in [
            OwnerLossPath::RouteFailure,
            OwnerLossPath::ConversationClose,
        ] {
            let fx = ai_fixture(BlockAt::Next, close, None).await;
            fx.orch
                .set_provider_teardown_timeout(Duration::from_millis(200));
            let options = AiAttachOptions::new("blocking");
            let aid = fx.orch.attach_ai(fx.connid.clone(), options).await.unwrap();
            let probe = fx.probe.clone();
            wait_until("ASR next to block", || {
                TeardownProbe::get(&probe.blocked) > 0
            })
            .await;

            let mut events = fx.orch.subscribe_events();
            let started = tokio::time::Instant::now();
            lose_ai_owner(&fx, path).await;
            let seen = teardown_events(&mut events, &aid).await;
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "{close:?}/{path:?}: teardown stays bounded"
            );
            assert_eq!(seen.len(), 2, "{close:?}/{path:?}: {seen:?}");
            assert!(
                matches!(&seen[0], Event::AiTeardownFailed { reason, .. } if *reason == expected),
                "{close:?}/{path:?}: {seen:?}"
            );
            assert!(
                matches!(&seen[1], Event::AiDetached { .. }),
                "{close:?}/{path:?}: AiDetached follows the failure: {seen:?}"
            );
            assert_eq!(
                TeardownProbe::get(&fx.probe.closed),
                1,
                "{close:?}/{path:?}: close is attempted exactly once"
            );
            assert_eq!(
                TeardownProbe::get(&fx.probe.sessions_closed),
                1,
                "{close:?}/{path:?}: a bad ASR close does not skip the session's"
            );
        }
    }
}

#[tokio::test]
async fn concurrent_duplicate_ai_teardown_closes_once() {
    let fx = ai_fixture(BlockAt::Next, CloseMode::Ok, None).await;
    let options = AiAttachOptions::new("blocking");
    let aid = fx.orch.attach_ai(fx.connid.clone(), options).await.unwrap();
    let probe = fx.probe.clone();
    wait_until("ASR next to block", || {
        TeardownProbe::get(&probe.blocked) > 0
    })
    .await;
    let mut events = fx.orch.subscribe_events();

    let barrier = Arc::new(tokio::sync::Barrier::new(3));
    let mut tasks = Vec::new();
    for _ in 0..2 {
        let orch = fx.orch.clone();
        let aid = aid.clone();
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            orch.detach(rvoip_core::commands::AttachmentRef::Ai(aid))
                .await
                .is_ok()
        }));
    }
    let tx = fx.tx.clone();
    let connid = fx.connid.clone();
    let end = tokio::spawn(async move {
        barrier.wait().await;
        tx.send(AdapterEvent::Ended {
            connection_id: connid,
            reason: EndReason::Normal,
        })
        .await
        .unwrap();
    });
    let mut detached_ok = 0;
    for task in tasks {
        if task.await.unwrap() {
            detached_ok += 1;
        }
    }
    end.await.unwrap();
    assert!(
        detached_ok <= 1,
        "at most one explicit detach owns teardown"
    );
    let seen = teardown_events(&mut events, &aid).await;
    assert_eq!(seen.len(), 1, "{seen:?}");
    // Nothing else may report or close the attachment afterwards.
    tokio::time::sleep(Duration::from_millis(100)).await;
    while let Ok(event) = events.try_recv() {
        assert!(
            !matches!(&event, Event::AiDetached { attachment_id, .. } if attachment_id == &aid),
            "AiDetached reported twice"
        );
    }
    assert_eq!(TeardownProbe::get(&fx.probe.opened), 1);
    assert_eq!(TeardownProbe::get(&fx.probe.closed), 1);
    assert_eq!(TeardownProbe::get(&fx.probe.sessions_closed), 1);
}

#[tokio::test]
async fn ai_teardown_reports_timeout_and_close_failure_and_releases_the_permit() {
    for (close, expected) in [
        (
            CloseMode::Hang,
            rvoip_core::ProviderTeardownFailure::TimedOut,
        ),
        (
            CloseMode::Fail,
            rvoip_core::ProviderTeardownFailure::CloseFailed,
        ),
    ] {
        let quotas = rvoip_core::config::TenantQuotas::default().with_max_concurrent_ai_sessions(1);
        let fx = ai_fixture(BlockAt::Next, close, Some(quotas)).await;
        fx.orch
            .set_provider_teardown_timeout(Duration::from_millis(200));
        let options = AiAttachOptions::new("blocking");
        let aid = fx
            .orch
            .attach_ai(fx.connid.clone(), options.clone())
            .await
            .unwrap();
        let probe = fx.probe.clone();
        wait_until("ASR next to block", || {
            TeardownProbe::get(&probe.blocked) > 0
        })
        .await;
        let mut events = fx.orch.subscribe_events();

        let started = tokio::time::Instant::now();
        fx.orch
            .detach(rvoip_core::commands::AttachmentRef::Ai(aid.clone()))
            .await
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{close:?}: teardown stays bounded"
        );
        let seen = teardown_events(&mut events, &aid).await;
        assert_eq!(seen.len(), 2, "{close:?}: {seen:?}");
        assert!(
            matches!(&seen[0], Event::AiTeardownFailed { reason, .. } if *reason == expected),
            "{close:?}: {seen:?}"
        );
        assert_eq!(
            TeardownProbe::get(&fx.probe.closed),
            1,
            "{close:?}: close is attempted exactly once"
        );

        // The quota of one was released despite the failed provider cleanup.
        let again = fx
            .orch
            .attach_ai(fx.connid.clone(), options)
            .await
            .expect("admission permit released after failed teardown");
        fx.orch
            .detach(rvoip_core::commands::AttachmentRef::Ai(again))
            .await
            .unwrap();
    }
}

#[cfg(feature = "vcon")]
#[tokio::test]
async fn recordings_are_linked_to_the_session_vcon_when_it_is_ready() {
    let (orch, _tx, _stream, connid) = setup().await;
    let sid = orch
        .session_of(&connid)
        .expect("connection joined a session");
    orch.register_recording_sink("link", Arc::new(VecRecordingSink::new("memory:rec/link")));
    let mut events = orch.subscribe_events();

    // One recording finishes before the Session ends; one is still running.
    let stopped = orch
        .start_recording(RecordingTarget::Connection(connid.clone()), "link")
        .await
        .unwrap();
    orch.stop_recording(stopped.clone()).await.unwrap();
    let running = orch
        .start_recording(RecordingTarget::Session(sid.clone()), "link")
        .await
        .unwrap();

    orch.end_session(sid.clone(), rvoip_core::adapter::EndReason::Normal)
        .await
        .unwrap();

    let mut ready = None;
    let mut ready_uuid = None;
    let mut completed_ref = None;
    let mut linked = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while linked.len() < 2 {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("VconReady and both links arrive")
            .expect("event channel open");
        match event {
            Event::RecordingComplete {
                recording_id,
                vcon_ref,
                ..
            } if recording_id == stopped => completed_ref = vcon_ref,
            Event::VconReady {
                session_id,
                handle,
                uuid,
                ..
            } if session_id == sid => {
                ready = Some(handle);
                ready_uuid = Some(uuid);
            }
            Event::RecordingVconLinked {
                recording_id,
                session_id,
                connection_ids,
                handle,
                uuid,
                ..
            } => {
                let ready = ready.as_ref().expect("links follow VconReady");
                assert_eq!(session_id, sid);
                assert_eq!(connection_ids, vec![connid.clone()]);
                assert_eq!(handle.url, ready.url);
                assert_eq!(handle.content_hash, ready.content_hash);
                assert_eq!(Some(uuid), ready_uuid, "links carry the vCon's uuid");
                linked.push(recording_id);
            }
            _ => {}
        }
    }
    // The recording that finished first already named the vCon it would
    // belong to, and that is the vCon the store now holds.
    let ready_uuid = ready_uuid.expect("VconReady seen");
    assert!(
        matches!(completed_ref, Some(rvoip_core::vcon::VconRef::Local { uuid }) if uuid == ready_uuid),
        "RecordingComplete.vcon_ref names the Session's vCon"
    );
    linked.sort_by_key(|id| id.to_string());
    let mut expected = vec![stopped, running];
    expected.sort_by_key(|id| id.to_string());
    assert_eq!(linked, expected, "each recording is linked exactly once");
    tokio::time::sleep(Duration::from_millis(50)).await;
    while let Ok(event) = events.try_recv() {
        assert!(
            !matches!(event, Event::RecordingVconLinked { .. }),
            "no duplicate links"
        );
    }
}

// --- AI terminal outcome --------------------------------------------------

/// This attachment's `AiTerminated` and `AiDetached`, in emission order.
async fn terminal_events(
    events: &mut tokio::sync::broadcast::Receiver<Event>,
    aid: &rvoip_core::ids::AiAttachmentId,
) -> (Vec<&'static str>, Option<rvoip_core::AiTerminalOutcome>) {
    let mut order = Vec::new();
    let mut outcome = None;
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("AiDetached within the teardown bound")
            .expect("event channel open");
        match &event {
            Event::AiTerminated {
                attachment_id,
                outcome: reported,
                ..
            } if attachment_id == aid => {
                order.push("terminated");
                assert!(outcome.replace(*reported).is_none(), "AiTerminated twice");
            }
            Event::AiTeardownFailed { attachment_id, .. } if attachment_id == aid => {
                order.push("teardown_failed");
            }
            Event::AiDetached { attachment_id, .. } if attachment_id == aid => {
                order.push("detached");
                return (order, outcome);
            }
            _ => {}
        }
    }
}

#[tokio::test]
async fn ai_terminated_reports_cancelled_for_detach_and_ended_for_connection_end() {
    for (path, expected) in [
        (
            TeardownPath::Detach,
            rvoip_core::AiTerminalOutcome::Cancelled,
        ),
        (
            TeardownPath::ConnectionEnd,
            rvoip_core::AiTerminalOutcome::Ended,
        ),
    ] {
        let fx = ai_fixture(BlockAt::Next, CloseMode::Ok, None).await;
        let options = AiAttachOptions::new("blocking");
        let mut events = fx.orch.subscribe_events();
        let aid = fx.orch.attach_ai(fx.connid.clone(), options).await.unwrap();
        match path {
            TeardownPath::Detach => fx
                .orch
                .detach(rvoip_core::commands::AttachmentRef::Ai(aid.clone()))
                .await
                .unwrap(),
            TeardownPath::ConnectionEnd => fx
                .tx
                .send(AdapterEvent::Ended {
                    connection_id: fx.connid.clone(),
                    reason: EndReason::Normal,
                })
                .await
                .unwrap(),
        }
        let (order, outcome) = terminal_events(&mut events, &aid).await;
        assert_eq!(order, ["terminated", "detached"], "{path:?}");
        assert_eq!(outcome, Some(expected), "{path:?}");
    }
}

#[tokio::test]
async fn ai_terminated_reports_a_provider_failure() {
    let fx = ai_fixture(BlockAt::DialogFails, CloseMode::Ok, None).await;
    let options = AiAttachOptions::new("blocking");
    let mut events = fx.orch.subscribe_events();
    let aid = fx.orch.attach_ai(fx.connid.clone(), options).await.unwrap();
    // Nothing else ends the attachment: the dialog failure does.
    let (order, outcome) = terminal_events(&mut events, &aid).await;
    assert_eq!(order, ["terminated", "detached"]);
    let outcome = outcome.expect("AiTerminated");
    assert_eq!(
        outcome,
        rvoip_core::AiTerminalOutcome::Failed(rvoip_core::AiTerminalFailure::Provider)
    );
    assert_eq!(outcome.as_str(), "failed");
    assert_eq!(
        outcome.failure().map(rvoip_core::AiTerminalFailure::as_str),
        Some("provider")
    );
    assert_eq!(TeardownProbe::get(&fx.probe.closed), 1);
}

#[tokio::test]
async fn ai_terminated_reports_ended_when_the_agent_ends_the_dialog() {
    let fx = ai_fixture(BlockAt::DialogEnds, CloseMode::Ok, None).await;
    let options = AiAttachOptions::new("blocking");
    let mut events = fx.orch.subscribe_events();
    let aid = fx.orch.attach_ai(fx.connid.clone(), options).await.unwrap();
    let (order, outcome) = terminal_events(&mut events, &aid).await;
    assert_eq!(order, ["terminated", "detached"]);
    assert_eq!(outcome, Some(rvoip_core::AiTerminalOutcome::Ended));
}

#[tokio::test]
async fn ai_terminated_follows_a_teardown_failure_and_keeps_the_outcome() {
    let fx = ai_fixture(BlockAt::Next, CloseMode::Fail, None).await;
    let options = AiAttachOptions::new("blocking");
    let mut events = fx.orch.subscribe_events();
    let aid = fx.orch.attach_ai(fx.connid.clone(), options).await.unwrap();
    fx.orch
        .detach(rvoip_core::commands::AttachmentRef::Ai(aid.clone()))
        .await
        .unwrap();
    let (order, outcome) = terminal_events(&mut events, &aid).await;
    assert_eq!(order, ["teardown_failed", "terminated", "detached"]);
    assert_eq!(outcome, Some(rvoip_core::AiTerminalOutcome::Cancelled));
}

// --- AI activity events -----------------------------------------------------

/// The next AI activity event on `events`.
async fn next_ai_activity(events: &mut tokio::sync::broadcast::Receiver<Event>) -> Event {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("AI activity event")
            .expect("event channel open");
        if matches!(
            event,
            Event::AiSpeechStarted { .. }
                | Event::AiSpeechStopped { .. }
                | Event::AiTranscript { .. }
                | Event::AiToolIntent { .. }
        ) {
            return event;
        }
    }
}

#[tokio::test]
async fn ai_activity_is_attributed_to_the_speaker_participant() {
    use rvoip_core::AiActivityReport;
    let (orch, _tx, _stream, connid) = setup().await;
    let session_id = orch.session_of(&connid).expect("caller in a Session");
    let participant = orch
        .session(&session_id)
        .unwrap()
        .read()
        .unwrap()
        .connections[&connid]
        .participant_id
        .clone();
    let mut events = orch.subscribe_events();

    orch.report_ai_activity(AiActivityReport::speech_started(
        connid.clone(),
        connid.clone(),
    ))
    .unwrap();
    match next_ai_activity(&mut events).await {
        Event::AiSpeechStarted {
            session_id: sid,
            participant_id,
            connection_id,
            ..
        } => {
            assert_eq!(sid, session_id);
            assert_eq!(participant_id, participant);
            assert_eq!(connection_id, connid);
        }
        other => panic!("unexpected {other:?}"),
    }
    orch.report_ai_activity(AiActivityReport::speech_stopped(
        connid.clone(),
        connid.clone(),
    ))
    .unwrap();
    assert!(matches!(
        next_ai_activity(&mut events).await,
        Event::AiSpeechStopped { participant_id, .. } if participant_id == participant
    ));

    // A speaker outside the source's Session, or a source with no Session,
    // is refused.
    assert!(matches!(
        orch.report_ai_activity(AiActivityReport::speech_started(
            connid.clone(),
            ConnectionId::new()
        )),
        Err(RvoipError::ConnectionNotFound(_))
    ));
    assert!(matches!(
        orch.report_ai_activity(AiActivityReport::speech_started(
            ConnectionId::new(),
            connid.clone()
        )),
        Err(RvoipError::ConnectionNotFound(_))
    ));
}

#[tokio::test]
async fn ai_activity_content_is_carried_only_after_opting_in() {
    use rvoip_core::AiActivityReport;
    let (orch, _tx, _stream, connid) = setup().await;
    let mut events = orch.subscribe_events();
    assert!(!orch.ai_activity_content());

    let report_all = |orch: &Orchestrator| {
        orch.report_ai_activity(AiActivityReport::transcript(
            connid.clone(),
            connid.clone(),
            true,
            "transcript-canary",
        ))
        .unwrap();
        orch.report_ai_activity(AiActivityReport::tool_intent(
            connid.clone(),
            Some("lookup_order".into()),
            Some(r#"{"order":"args-canary"}"#.into()),
        ))
        .unwrap();
    };

    report_all(&orch);
    match next_ai_activity(&mut events).await {
        Event::AiTranscript { is_final, text, .. } => {
            assert!(is_final);
            assert_eq!(text, None, "content is off by default");
        }
        other => panic!("unexpected {other:?}"),
    }
    match next_ai_activity(&mut events).await {
        Event::AiToolIntent {
            tool_name,
            arguments,
            ..
        } => {
            assert_eq!(tool_name.as_deref(), Some("lookup_order"));
            assert_eq!(arguments, None, "content is off by default");
        }
        other => panic!("unexpected {other:?}"),
    }

    orch.set_ai_activity_content(true);
    report_all(&orch);
    let transcript = next_ai_activity(&mut events).await;
    assert!(matches!(
        &transcript,
        Event::AiTranscript { text: Some(text), .. } if text == "transcript-canary"
    ));
    assert!(!format!("{transcript:?}").contains("canary"));
    let intent = next_ai_activity(&mut events).await;
    assert!(matches!(
        &intent,
        Event::AiToolIntent { arguments: Some(args), .. } if args.contains("args-canary")
    ));
    assert!(!format!("{intent:?}").contains("canary"));
    // The cross-crate projection never carries content.
    let projected = format!("{:?}", transcript.to_cross_crate());
    assert!(!projected.contains("canary"));

    // A tool name that is not a plain identifier is dropped.
    orch.report_ai_activity(AiActivityReport::tool_intent(
        connid.clone(),
        Some("bad name\n".into()),
        None,
    ))
    .unwrap();
    assert!(matches!(
        next_ai_activity(&mut events).await,
        Event::AiToolIntent {
            tool_name: None,
            ..
        }
    ));
}

/// Takes even frames on the fast path and sends odd frames through the slow
/// async `write`, which yields before recording, so an out-of-order recorder
/// would let the next even frame overtake.
#[derive(Default)]
struct MixedPathSink {
    order: Mutex<Vec<u8>>,
    slow_writes: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl rvoip_core::harness::RecordingSink for MixedPathSink {
    async fn write(&self, frame: MediaFrame) -> RvResult<()> {
        self.slow_writes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(5)).await;
        self.order.lock().unwrap().push(frame.payload[0]);
        Ok(())
    }

    async fn close(&self) -> RvResult<rvoip_core::harness::RecordingArtifact> {
        Ok(rvoip_core::harness::RecordingArtifact::new("memory:mixed")
            .with_bytes_written(self.order.lock().unwrap().len() as u64))
    }

    fn try_write_now(&self, frame: MediaFrame) -> rvoip_core::harness::RecordingWrite {
        if frame.payload[0] % 2 == 1 {
            return rvoip_core::harness::RecordingWrite::Pending(frame);
        }
        self.order.lock().unwrap().push(frame.payload[0]);
        rvoip_core::harness::RecordingWrite::Done(Ok(()))
    }
}

#[tokio::test]
async fn recording_keeps_frame_order_across_fast_and_pending_writes() {
    let (orch, _tx, stream, connid) = setup().await;
    let sink = Arc::new(MixedPathSink::default());
    orch.register_recording_sink("mixed", sink.clone());
    let rid = orch
        .start_recording(RecordingTarget::Connection(connid), "mixed")
        .await
        .unwrap();
    for i in 0..8u8 {
        stream
            .inbound()
            .send(MediaFrame {
                stream_id: stream.id.clone(),
                kind: StreamKind::Audio,
                payload: Bytes::from(vec![i; 4]),
                timestamp_rtp: u32::from(i) * 160,
                captured_at: Utc::now(),
                payload_type: Some(111),
            })
            .await
            .unwrap();
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while sink.order.lock().unwrap().len() < 8 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("every frame is recorded");
    let artifact = orch.stop_recording(rid).await.unwrap();
    assert_eq!(artifact.bytes_written, 8);
    assert_eq!(*sink.order.lock().unwrap(), (0..8).collect::<Vec<u8>>());
    assert_eq!(
        sink.slow_writes.load(std::sync::atomic::Ordering::Relaxed),
        4,
        "only pending frames take the async path"
    );
}

fn fixture_tenant(fx: &AiFixture) -> TenantId {
    let sid = fx
        .orch
        .session_of(&fx.connid)
        .expect("connection in a session");
    let cid = fx
        .orch
        .session(&sid)
        .expect("session")
        .read()
        .unwrap()
        .conversation_id
        .clone();
    let tenant = fx
        .orch
        .conversation(&cid)
        .expect("conversation")
        .read()
        .unwrap()
        .tenant_id
        .clone();
    tenant
}

#[tokio::test]
async fn ai_drain_tears_down_a_slow_provider_and_returns_the_quota() {
    let quotas = rvoip_core::config::TenantQuotas::default().with_max_concurrent_ai_sessions(1);
    let fx = ai_fixture(BlockAt::Next, CloseMode::Hang, Some(quotas)).await;
    fx.orch
        .set_provider_teardown_timeout(Duration::from_millis(200));
    let tenant = fixture_tenant(&fx);
    let options = AiAttachOptions::new("blocking");
    let aid = fx
        .orch
        .attach_ai(fx.connid.clone(), options.clone())
        .await
        .unwrap();
    let probe = fx.probe.clone();
    wait_until("ASR next to block", || {
        TeardownProbe::get(&probe.blocked) > 0
    })
    .await;
    assert_eq!(fx.orch.ai_attachment_count(), 1);
    assert_eq!(fx.orch.tenant_ai_usage(&tenant).in_use, 1);
    let mut events = fx.orch.subscribe_events();

    let started = tokio::time::Instant::now();
    let remaining = fx.orch.drain_ai_attachments().await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "drain stays bounded"
    );
    assert_eq!(remaining, 0, "every teardown finished inside the drain");
    assert_eq!(fx.orch.ai_attachment_count(), 0);
    assert_eq!(fx.orch.ai_teardown_count(), 0);
    assert_eq!(fx.orch.tenant_ai_usage(&tenant).in_use, 0);

    // The slow close is reported, then the attachment is terminal.
    let seen = teardown_events(&mut events, &aid).await;
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(
        matches!(
            &seen[0],
            Event::AiTeardownFailed { reason, .. }
                if *reason == rvoip_core::ProviderTeardownFailure::TimedOut
        ),
        "{seen:?}"
    );
    assert!(matches!(&seen[1], Event::AiDetached { .. }), "{seen:?}");
    assert_eq!(TeardownProbe::get(&fx.probe.closed), 1);

    // Draining is terminal for new attachments; a second drain is a no-op.
    assert!(matches!(
        fx.orch.attach_ai(fx.connid.clone(), options).await,
        Err(RvoipError::InvalidState(_))
    ));
    assert_eq!(fx.orch.drain_ai_attachments().await, 0);
}

#[tokio::test]
async fn transcription_drain_closes_streams_and_refuses_new_ones() {
    let fx = ai_fixture(BlockAt::Next, CloseMode::Ok, None).await;
    let tid = fx
        .orch
        .start_transcription(RecordingTarget::Connection(fx.connid.clone()), "blocking")
        .await
        .unwrap();
    let probe = fx.probe.clone();
    wait_until("ASR next to block", || {
        TeardownProbe::get(&probe.blocked) > 0
    })
    .await;
    assert_eq!(fx.orch.transcription_count(), 1);

    assert_eq!(fx.orch.drain_transcriptions().await, 0);
    assert_eq!(fx.orch.transcription_count(), 0);
    assert_eq!(fx.orch.transcription_teardown_count(), 0);
    assert_eq!(TeardownProbe::get(&fx.probe.closed), 1);
    assert!(fx.orch.stop_transcription(tid).await.is_err());
    assert!(matches!(
        fx.orch
            .start_transcription(RecordingTarget::Connection(fx.connid.clone()), "blocking")
            .await,
        Err(RvoipError::InvalidState(_))
    ));
}

#[tokio::test]
async fn a_hung_ai_teardown_cannot_leave_transcriptions_open() {
    let fx = ai_fixture(BlockAt::Next, CloseMode::Hang, None).await;
    // Long enough that the caller's budget runs out first.
    fx.orch
        .set_provider_teardown_timeout(Duration::from_secs(2));
    let options = AiAttachOptions::new("blocking");
    let aid = fx
        .orch
        .attach_ai(fx.connid.clone(), options.clone())
        .await
        .unwrap();
    fx.orch
        .start_transcription(RecordingTarget::Connection(fx.connid.clone()), "blocking")
        .await
        .unwrap();
    let probe = fx.probe.clone();
    wait_until("both ASR streams to block", || {
        TeardownProbe::get(&probe.blocked) >= 2
    })
    .await;
    let mut events = fx.orch.subscribe_events();

    // A short budget gives up while the AI close still hangs.
    assert!(tokio::time::timeout(
        Duration::from_millis(50),
        fx.orch.drain_ai_and_transcriptions()
    )
    .await
    .is_err());

    // Both drains had already begun: nothing new starts, nothing stays live.
    assert_eq!(fx.orch.ai_attachment_count(), 0);
    assert_eq!(fx.orch.transcription_count(), 0);
    assert!(matches!(
        fx.orch
            .start_transcription(RecordingTarget::Connection(fx.connid.clone()), "blocking")
            .await,
        Err(RvoipError::InvalidState(_))
    ));
    assert!(matches!(
        fx.orch.attach_ai(fx.connid.clone(), options).await,
        Err(RvoipError::InvalidState(_))
    ));
    // The abandoned AI teardown still finishes and reports.
    let seen = teardown_events(&mut events, &aid).await;
    assert!(
        matches!(seen.last(), Some(Event::AiDetached { .. })),
        "{seen:?}"
    );
}

/// An ASR provider whose `open_stream` waits until the test releases it.
struct GatedAsr {
    probe: Arc<TeardownProbe>,
    release: Arc<tokio::sync::Semaphore>,
}

#[async_trait::async_trait]
impl rvoip_harness::AsrProvider for GatedAsr {
    async fn open_stream(
        &self,
        _: ConnectionId,
        _: rvoip_harness::AsrConfig,
    ) -> RvResult<Box<dyn rvoip_harness::AsrStream>> {
        TeardownProbe::bump(&self.probe.opened);
        self.release.acquire().await.expect("gate open").forget();
        Ok(Box::new(BlockingAsrStream {
            probe: self.probe.clone(),
            block: BlockAt::Next,
            close: CloseMode::Ok,
            yielded: std::sync::atomic::AtomicBool::new(false),
        }))
    }
}

async fn gated_fixture() -> (AiFixture, Arc<tokio::sync::Semaphore>) {
    let fx = ai_fixture(BlockAt::Next, CloseMode::Ok, None).await;
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    fx.orch.register_asr_provider(
        "gated",
        Arc::new(GatedAsr {
            probe: fx.probe.clone(),
            release: release.clone(),
        }),
    );
    (fx, release)
}

#[tokio::test]
async fn ai_drain_waits_for_an_attach_blocked_in_open_stream() {
    let (fx, release) = gated_fixture().await;
    let mut events = fx.orch.subscribe_events();
    let options = AiAttachOptions::new("blocking").with_asr("gated");
    let attach = tokio::spawn({
        let orch = fx.orch.clone();
        let connid = fx.connid.clone();
        async move { orch.attach_ai(connid, options).await }
    });
    let probe = fx.probe.clone();
    wait_until("open_stream to start", || {
        TeardownProbe::get(&probe.opened) == 1
    })
    .await;

    // The drain lists no attachment yet, but must not report completion
    // while the attach is still opening its provider stream.
    let drain = tokio::spawn({
        let orch = fx.orch.clone();
        async move { orch.drain_ai_attachments().await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!drain.is_finished(), "drain waits for the attach in flight");

    release.add_permits(1);
    assert!(matches!(
        attach.await.unwrap(),
        Err(RvoipError::InvalidState(_))
    ));
    assert_eq!(drain.await.unwrap(), 0);
    assert_eq!(fx.orch.ai_attachment_count(), 0);
    assert_eq!(fx.orch.ai_teardown_count(), 0);
    assert_eq!(TeardownProbe::get(&fx.probe.closed), 1, "stream closed");
    while let Ok(event) = events.try_recv() {
        assert!(
            !matches!(event, Event::AiAttached { .. } | Event::AiDetached { .. }),
            "a refused attach is never announced: {event:?}"
        );
    }
}

#[tokio::test]
async fn transcription_drain_waits_for_a_start_blocked_in_open_stream() {
    let (fx, release) = gated_fixture().await;
    let start = tokio::spawn({
        let orch = fx.orch.clone();
        let connid = fx.connid.clone();
        async move {
            orch.start_transcription(RecordingTarget::Connection(connid), "gated")
                .await
        }
    });
    let probe = fx.probe.clone();
    wait_until("open_stream to start", || {
        TeardownProbe::get(&probe.opened) == 1
    })
    .await;

    let drain = tokio::spawn({
        let orch = fx.orch.clone();
        async move { orch.drain_transcriptions().await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!drain.is_finished(), "drain waits for the start in flight");

    release.add_permits(1);
    assert!(matches!(
        start.await.unwrap(),
        Err(RvoipError::InvalidState(_))
    ));
    assert_eq!(drain.await.unwrap(), 0);
    assert_eq!(fx.orch.transcription_count(), 0);
    assert_eq!(fx.orch.transcription_teardown_count(), 0);
    assert_eq!(TeardownProbe::get(&fx.probe.closed), 1, "stream closed");
}

#[cfg(feature = "vcon")]
#[tokio::test]
async fn recording_participant_provenance_follows_each_vcon_link() {
    let (orch, _tx, _stream, connid) = setup().await;
    let sid = orch
        .session_of(&connid)
        .expect("connection joined a session");
    let participant = orch
        .session(&sid)
        .expect("session")
        .read()
        .unwrap()
        .connections
        .get(&connid)
        .expect("connection in session")
        .participant_id
        .clone();
    orch.register_recording_sink(
        "provenance",
        Arc::new(VecRecordingSink::new("memory:rec/provenance")),
    );
    let mut events = orch.subscribe_events();

    let stopped = orch
        .start_recording(RecordingTarget::Connection(connid.clone()), "provenance")
        .await
        .unwrap();
    orch.stop_recording(stopped.clone()).await.unwrap();
    let running = orch
        .start_recording(RecordingTarget::Session(sid.clone()), "provenance")
        .await
        .unwrap();

    orch.end_session(sid.clone(), rvoip_core::adapter::EndReason::Normal)
        .await
        .unwrap();

    let mut linked = Vec::new();
    let mut spans = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while spans.len() < 2 {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("links and provenance arrive")
            .expect("event channel open");
        match event {
            Event::RecordingVconLinked {
                recording_id,
                handle,
                ..
            } => linked.push((recording_id, handle)),
            Event::RecordingParticipantProvenance {
                recording_id,
                session_id,
                handle,
                participant_id,
                connection_id,
                started_at,
                ended_at,
                ..
            } => {
                let (_, link) = linked
                    .iter()
                    .find(|(id, _)| *id == recording_id)
                    .expect("provenance follows its recording's link");
                assert_eq!(session_id, sid);
                assert_eq!(handle.url, link.url);
                assert_eq!(participant_id, participant);
                assert_eq!(connection_id, connid);
                if let Some(ended_at) = ended_at {
                    assert!(ended_at >= started_at);
                }
                spans.push((recording_id, ended_at.is_some()));
            }
            _ => {}
        }
    }
    spans.sort_by_key(|(id, _)| id.to_string());
    let mut expected = vec![(stopped, true), (running, false)];
    expected.sort_by_key(|(id, _)| id.to_string());
    assert_eq!(
        spans, expected,
        "one span per recording; only the stopped one has ended"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    while let Ok(event) = events.try_recv() {
        assert!(
            !matches!(event, Event::RecordingParticipantProvenance { .. }),
            "no duplicate provenance"
        );
    }
}

// --- Transcription leg pump: scripted provider ------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum ScriptPush {
    Accept,
    /// Never finishes a push.
    BlockForever,
    /// Fails a push with an empty payload, as a provider that ends on one would.
    RejectEmpty,
    /// Fails every push, after recording that it did.
    RejectAll,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum ScriptNext {
    /// Never returns.
    Pending,
    /// One result that is only available after a push has failed.
    AfterFailedPush,
    /// One result, available once a push has started (never before).
    AfterPush,
    /// One result that appears only once `close` has been called, then `None`.
    FinalOnClose,
}

#[derive(Clone, Copy, Debug)]
struct Script {
    push: ScriptPush,
    next: ScriptNext,
    /// `open_stream` never returns.
    hang_open: bool,
    /// `open_stream` returns the stream after this delay.
    open_delay: Duration,
    /// `close` takes this long before it returns.
    close_delay: Duration,
    /// `close` never returns.
    close_hang: bool,
    /// `open_stream` fails, after `open_delay`.
    open_error: bool,
    /// `open_stream` panics, after `open_delay`.
    open_panic: bool,
}

impl Script {
    fn new(push: ScriptPush, next: ScriptNext) -> Self {
        Self {
            push,
            next,
            hang_open: false,
            open_delay: Duration::ZERO,
            close_delay: Duration::ZERO,
            close_hang: false,
            open_error: false,
            open_panic: false,
        }
    }
}

#[derive(Default)]
struct ScriptState {
    opened: std::sync::atomic::AtomicUsize,
    close_started: std::sync::atomic::AtomicUsize,
    closed: std::sync::atomic::AtomicUsize,
    closed_flag: std::sync::atomic::AtomicBool,
    failed_push: std::sync::atomic::AtomicBool,
    yielded: std::sync::atomic::AtomicBool,
    pushes: Mutex<Vec<usize>>,
}

struct ScriptedAsr {
    script: Script,
    state: Arc<ScriptState>,
}

struct ScriptedStream {
    script: Script,
    state: Arc<ScriptState>,
}

fn scripted_result(text: &str) -> rvoip_harness::AsrResult {
    rvoip_harness::AsrResult {
        stream_id: StreamId::new(),
        speaker: None,
        text: text.into(),
        confidence: 1.0,
        is_final: true,
    }
}

#[async_trait::async_trait]
impl rvoip_harness::AsrProvider for ScriptedAsr {
    async fn open_stream(
        &self,
        _: ConnectionId,
        _: rvoip_harness::AsrConfig,
    ) -> RvResult<Box<dyn rvoip_harness::AsrStream>> {
        TeardownProbe::bump(&self.state.opened);
        if self.script.hang_open {
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(self.script.open_delay).await;
        if self.script.open_panic {
            panic!("fake open panic");
        }
        if self.script.open_error {
            return Err(RvoipError::InvalidState("fake open failure"));
        }
        Ok(Box::new(ScriptedStream {
            script: self.script,
            state: self.state.clone(),
        }))
    }
}

#[async_trait::async_trait]
impl rvoip_harness::AsrStream for ScriptedStream {
    async fn push(&self, frame: MediaFrame) -> RvResult<()> {
        self.state.pushes.lock().unwrap().push(frame.payload.len());
        match self.script.push {
            ScriptPush::Accept => Ok(()),
            ScriptPush::BlockForever => std::future::pending().await,
            ScriptPush::RejectEmpty if frame.payload.is_empty() => {
                Err(RvoipError::InvalidState("empty payload"))
            }
            ScriptPush::RejectEmpty => Ok(()),
            ScriptPush::RejectAll => {
                self.state
                    .failed_push
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                Err(RvoipError::InvalidState("fake push failure"))
            }
        }
    }
    async fn next(&self) -> Option<rvoip_harness::AsrResult> {
        use std::sync::atomic::Ordering::SeqCst;
        match self.script.next {
            ScriptNext::Pending => std::future::pending().await,
            ScriptNext::AfterPush => loop {
                if !self.state.yielded.load(SeqCst) && !self.state.pushes.lock().unwrap().is_empty()
                {
                    self.state.yielded.store(true, SeqCst);
                    return Some(scripted_result("heard"));
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            },
            ScriptNext::AfterFailedPush => loop {
                if !self.state.yielded.load(SeqCst) && self.state.failed_push.load(SeqCst) {
                    self.state.yielded.store(true, SeqCst);
                    return Some(scripted_result("last"));
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            },
            ScriptNext::FinalOnClose => loop {
                if self.state.closed_flag.load(SeqCst) {
                    if !self.state.yielded.swap(true, SeqCst) {
                        return Some(scripted_result("goodbye"));
                    }
                    return None;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            },
        }
    }
    async fn close(&self) -> RvResult<()> {
        use std::sync::atomic::Ordering::SeqCst;
        TeardownProbe::bump(&self.state.close_started);
        tokio::time::sleep(self.script.close_delay).await;
        if self.script.close_hang {
            std::future::pending::<()>().await;
        }
        TeardownProbe::bump(&self.state.closed);
        self.state.closed_flag.store(true, SeqCst);
        Ok(())
    }
}

/// A fixture whose "scripted" ASR provider behaves as `script` says. The
/// inbound feeder from `ai_fixture` keeps frames coming.
async fn scripted_fixture(script: Script) -> (AiFixture, Arc<ScriptState>) {
    let fx = ai_fixture(BlockAt::Next, CloseMode::Ok, None).await;
    fx.orch
        .set_provider_teardown_timeout(Duration::from_millis(300));
    let state = Arc::new(ScriptState::default());
    fx.orch.register_asr_provider(
        "scripted",
        Arc::new(ScriptedAsr {
            script,
            state: state.clone(),
        }),
    );
    (fx, state)
}

/// Texts of the `TranscriptTurn` events received so far.
fn turn_texts(events: &mut tokio::sync::broadcast::Receiver<Event>) -> Vec<String> {
    let mut texts = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let Event::TranscriptTurn { text, .. } = event {
            texts.push(text);
        }
    }
    texts
}

/// Reasons of the `TranscriptionFailed` events received so far.
fn transcription_failures(
    events: &mut tokio::sync::broadcast::Receiver<Event>,
) -> Vec<rvoip_core::events::TranscriptionFailure> {
    let mut reasons = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let Event::TranscriptionFailed { reason, .. } = event {
            reasons.push(reason);
        }
    }
    reasons
}

#[tokio::test]
async fn stop_reads_the_final_result_a_provider_finalizes_on_close() {
    let (fx, state) =
        scripted_fixture(Script::new(ScriptPush::Accept, ScriptNext::FinalOnClose)).await;
    let mut events = fx.orch.subscribe_events();
    let tid = fx
        .orch
        .start_transcription(RecordingTarget::Connection(fx.connid.clone()), "scripted")
        .await
        .unwrap();
    wait_until("the stream to open", || {
        TeardownProbe::get(&state.opened) == 1
    })
    .await;

    fx.orch.stop_transcription(tid).await.unwrap();
    assert_eq!(turn_texts(&mut events), vec!["goodbye".to_string()]);
    assert_eq!(TeardownProbe::get(&state.closed), 1);
}

#[tokio::test]
async fn end_of_audio_reads_the_final_result_a_provider_finalizes_on_close() {
    let (fx, state) =
        scripted_fixture(Script::new(ScriptPush::Accept, ScriptNext::FinalOnClose)).await;
    let mut events = fx.orch.subscribe_events();
    fx.orch
        .start_transcription(RecordingTarget::Connection(fx.connid.clone()), "scripted")
        .await
        .unwrap();
    wait_until("the stream to open", || {
        TeardownProbe::get(&state.opened) == 1
    })
    .await;

    fx.stream.close_inbound();
    wait_until("the stream to close", || {
        TeardownProbe::get(&state.closed) == 1
    })
    .await;
    wait_until("the final result", || {
        turn_texts(&mut events).contains(&"goodbye".to_string())
    })
    .await;
}

#[tokio::test]
async fn a_stop_returns_within_the_teardown_bound_when_next_never_returns() {
    let (fx, state) = scripted_fixture(Script::new(ScriptPush::Accept, ScriptNext::Pending)).await;
    let tid = fx
        .orch
        .start_transcription(RecordingTarget::Connection(fx.connid.clone()), "scripted")
        .await
        .unwrap();
    wait_until("the stream to open", || {
        TeardownProbe::get(&state.opened) == 1
    })
    .await;

    let started = tokio::time::Instant::now();
    fx.orch.stop_transcription(tid).await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(TeardownProbe::get(&state.closed), 1);
}

#[tokio::test]
async fn results_are_read_while_a_push_is_pending() {
    let (fx, state) =
        scripted_fixture(Script::new(ScriptPush::BlockForever, ScriptNext::AfterPush)).await;
    let mut events = fx.orch.subscribe_events();
    let tid = fx
        .orch
        .start_transcription(RecordingTarget::Connection(fx.connid.clone()), "scripted")
        .await
        .unwrap();
    wait_until("the first push to start", || {
        !state.pushes.lock().unwrap().is_empty()
    })
    .await;

    // The push never finishes, yet the result the provider already has is
    // reported.
    wait_until("the result to arrive during the push", || {
        turn_texts(&mut events).contains(&"heard".to_string())
    })
    .await;
    fx.orch.stop_transcription(tid).await.unwrap();
}

#[tokio::test]
async fn a_hung_open_stream_fails_start_within_the_teardown_bound() {
    let mut script = Script::new(ScriptPush::Accept, ScriptNext::Pending);
    script.hang_open = true;
    let (fx, _state) = scripted_fixture(script).await;
    let started = tokio::time::Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        fx.orch
            .start_transcription(RecordingTarget::Connection(fx.connid.clone()), "scripted"),
    )
    .await
    .expect("start returns within the bound instead of waiting for open_stream");
    assert!(result.is_err());
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(fx.orch.transcription_count(), 0);
}

#[tokio::test]
async fn a_stream_opened_after_the_bound_is_closed_once() {
    // The bound is 300 ms. The start gives up at 300 ms, and the tracked
    // cleanup waits one more bound (to about 600 ms) for the open. A 400 ms
    // open lands after the start gave up and inside that window, with margin
    // on both sides.
    let mut script = Script::new(ScriptPush::Accept, ScriptNext::Pending);
    script.open_delay = Duration::from_millis(400);
    let (fx, state) = scripted_fixture(script).await;
    let result = fx
        .orch
        .start_transcription(RecordingTarget::Connection(fx.connid.clone()), "scripted")
        .await;
    assert!(result.is_err(), "start gives up at the bound: {result:?}");
    assert_eq!(fx.orch.transcription_count(), 0);

    wait_until("the late stream to close", || {
        TeardownProbe::get(&state.closed) == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(TeardownProbe::get(&state.opened), 1);
    assert_eq!(TeardownProbe::get(&state.closed), 1, "closed exactly once");
}

#[tokio::test]
async fn an_empty_payload_is_not_pushed_to_the_provider() {
    let (fx, state) =
        scripted_fixture(Script::new(ScriptPush::RejectEmpty, ScriptNext::Pending)).await;
    let mut events = fx.orch.subscribe_events();
    let tid = fx
        .orch
        .start_transcription(RecordingTarget::Connection(fx.connid.clone()), "scripted")
        .await
        .unwrap();
    wait_until("the first push", || {
        !state.pushes.lock().unwrap().is_empty()
    })
    .await;

    fx.stream
        .inbound()
        .send(MediaFrame {
            payload: Bytes::new(),
            ..playback_test_frame()
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !state.pushes.lock().unwrap().contains(&0),
        "an empty payload reached the provider"
    );
    assert!(transcription_failures(&mut events).is_empty());
    fx.orch.stop_transcription(tid).await.unwrap();
}

#[tokio::test]
async fn results_already_produced_are_read_after_a_push_error() {
    let (fx, _state) = scripted_fixture(Script::new(
        ScriptPush::RejectAll,
        ScriptNext::AfterFailedPush,
    ))
    .await;
    let mut events = fx.orch.subscribe_events();
    fx.orch
        .start_transcription(RecordingTarget::Connection(fx.connid.clone()), "scripted")
        .await
        .unwrap();

    let mut seen = Vec::new();
    wait_until(
        "the push failure and the result produced before the stop",
        || {
            while let Ok(event) = events.try_recv() {
                seen.push(event);
            }
            seen.iter()
                .any(|e| matches!(e, Event::TranscriptionFailed { .. }))
                && seen
                    .iter()
                    .any(|e| matches!(e, Event::TranscriptTurn { text, .. } if text == "last"))
        },
    )
    .await;
}

#[tokio::test]
async fn a_drain_waits_for_a_stop_that_is_still_closing_the_stream() {
    let mut script = Script::new(ScriptPush::Accept, ScriptNext::Pending);
    script.close_delay = Duration::from_millis(150);
    let (fx, state) = scripted_fixture(script).await;
    let tid = fx
        .orch
        .start_transcription(RecordingTarget::Connection(fx.connid.clone()), "scripted")
        .await
        .unwrap();
    wait_until("the stream to open", || {
        TeardownProbe::get(&state.opened) == 1
    })
    .await;

    let stop = tokio::spawn({
        let orch = fx.orch.clone();
        async move { orch.stop_transcription(tid).await }
    });
    wait_until("close to start", || {
        TeardownProbe::get(&state.close_started) == 1
    })
    .await;

    fx.orch.drain_transcriptions().await;
    assert_eq!(
        TeardownProbe::get(&state.closed),
        1,
        "the drain returned before the stop's close finished"
    );
    stop.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_tap_failure_closes_the_stream_within_the_teardown_bound() {
    let mut script = Script::new(ScriptPush::Accept, ScriptNext::Pending);
    script.close_hang = true;
    let (fx, state) = scripted_fixture(script).await;
    // The media route ends before the tap attaches, so start fails after
    // it has opened the stream.
    fx.stream.close_inbound();
    let started = tokio::time::Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        fx.orch
            .start_transcription(RecordingTarget::Connection(fx.connid.clone()), "scripted"),
    )
    .await
    .expect("a failed start does not wait for an unbounded close");
    assert!(result.is_err());
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(
        TeardownProbe::get(&state.opened),
        1,
        "the stream was opened"
    );
}

#[tokio::test]
async fn a_drain_cancels_a_start_blocked_in_open_stream() {
    let (fx, release) = gated_fixture().await;
    let start = tokio::spawn({
        let orch = fx.orch.clone();
        let connid = fx.connid.clone();
        async move {
            orch.start_transcription(RecordingTarget::Connection(connid), "gated")
                .await
        }
    });
    let probe = fx.probe.clone();
    wait_until("open_stream to start", || {
        TeardownProbe::get(&probe.opened) == 1
    })
    .await;

    let drain = tokio::spawn({
        let orch = fx.orch.clone();
        async move { orch.drain_transcriptions().await }
    });
    // The drain does not wait for the provider's open: the start gives up.
    let start_result = tokio::time::timeout(Duration::from_secs(1), start)
        .await
        .expect("the drain cancels the start instead of waiting for open_stream")
        .unwrap();
    assert!(matches!(start_result, Err(RvoipError::InvalidState(_))));

    // The drain still waits for the open that is in flight, then closes the
    // stream it yields, exactly once.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !drain.is_finished(),
        "the drain waits for the open in flight"
    );
    release.add_permits(1);
    assert_eq!(drain.await.unwrap(), 0);
    assert_eq!(
        TeardownProbe::get(&fx.probe.closed),
        1,
        "stream closed once"
    );
}

/// Set when tokio reports a `JoinHandle` polled after its output was taken.
static JOIN_HANDLE_POLLED_AFTER_COMPLETION: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Install (once) a panic hook that records that panic and then runs the
/// previous hook, so the panic is still reported as usual.
fn watch_for_join_handle_reuse() {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let message = info
                .payload()
                .downcast_ref::<&str>()
                .map(|text| text.to_string())
                .or_else(|| info.payload().downcast_ref::<String>().cloned())
                .unwrap_or_default();
            if message.contains("JoinHandle polled after completion") {
                JOIN_HANDLE_POLLED_AFTER_COMPLETION
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            previous(info);
        }));
    });
}

#[tokio::test]
async fn a_failed_open_is_reported_without_polling_its_finished_task_again() {
    watch_for_join_handle_reuse();
    let mut script = Script::new(ScriptPush::Accept, ScriptNext::Pending);
    script.open_error = true;
    let (fx, _state) = scripted_fixture(script).await;

    let result = fx
        .orch
        .start_transcription(RecordingTarget::Connection(fx.connid.clone()), "scripted")
        .await;
    assert!(
        matches!(result, Err(RvoipError::InvalidState("fake open failure"))),
        "{result:?}"
    );
    // The drain waits for the tracked cleanup of the failed open.
    fx.orch.drain_transcriptions().await;
    assert!(
        !JOIN_HANDLE_POLLED_AFTER_COMPLETION.load(std::sync::atomic::Ordering::SeqCst),
        "the finished open task was polled again"
    );
}

#[tokio::test]
async fn a_panicking_open_is_reported_without_polling_its_finished_task_again() {
    watch_for_join_handle_reuse();
    let mut script = Script::new(ScriptPush::Accept, ScriptNext::Pending);
    script.open_panic = true;
    let (fx, _state) = scripted_fixture(script).await;

    let result = fx
        .orch
        .start_transcription(RecordingTarget::Connection(fx.connid.clone()), "scripted")
        .await;
    assert!(
        matches!(
            result,
            Err(RvoipError::AdmissionRejected("ASR stream did not open"))
        ),
        "{result:?}"
    );
    fx.orch.drain_transcriptions().await;
    assert!(
        !JOIN_HANDLE_POLLED_AFTER_COMPLETION.load(std::sync::atomic::Ordering::SeqCst),
        "the finished open task was polled again"
    );
}

#[tokio::test]
async fn a_drain_that_wins_against_an_open_still_closes_the_stream_once() {
    let mut script = Script::new(ScriptPush::Accept, ScriptNext::Pending);
    script.open_delay = Duration::from_millis(150);
    let (fx, state) = scripted_fixture(script).await;
    let start = tokio::spawn({
        let orch = fx.orch.clone();
        let connid = fx.connid.clone();
        async move {
            orch.start_transcription(RecordingTarget::Connection(connid), "scripted")
                .await
        }
    });
    wait_until("open_stream to start", || {
        TeardownProbe::get(&state.opened) == 1
    })
    .await;

    // The drain begins while the open is still in flight, so it wins.
    fx.orch.drain_transcriptions().await;
    assert!(matches!(
        start.await.unwrap(),
        Err(RvoipError::InvalidState(_))
    ));
    assert_eq!(
        TeardownProbe::get(&state.closed),
        1,
        "the stream that opened after the drain began is closed once"
    );
}

#[tokio::test]
async fn a_hangup_reads_the_final_result_a_provider_finalizes_on_close() {
    let (fx, state) =
        scripted_fixture(Script::new(ScriptPush::Accept, ScriptNext::FinalOnClose)).await;
    let mut events = fx.orch.subscribe_events();
    fx.orch
        .start_transcription(RecordingTarget::Connection(fx.connid.clone()), "scripted")
        .await
        .unwrap();
    wait_until("the stream to open", || {
        TeardownProbe::get(&state.opened) == 1
    })
    .await;

    fx.tx
        .send(AdapterEvent::Ended {
            connection_id: fx.connid.clone(),
            reason: EndReason::Normal,
        })
        .await
        .unwrap();
    wait_until("the stream to close", || {
        TeardownProbe::get(&state.closed) == 1
    })
    .await;
    let mut seen = Vec::new();
    wait_until("the final result after the hangup", || {
        while let Ok(event) = events.try_recv() {
            seen.push(event);
        }
        seen.iter()
            .any(|e| matches!(e, Event::TranscriptTurn { text, .. } if text == "goodbye"))
    })
    .await;
}
