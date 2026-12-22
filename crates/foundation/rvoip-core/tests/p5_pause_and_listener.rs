//! P5 round-2 — pause/resume recording + listener channel tap.

use bytes::Bytes;
use chrono::Utc;
use rvoip_core::adapter::{
    AdapterEvent, AdapterKind, ConnectionAdapter, ConnectionHandle, EndReason, OriginateRequest,
    RejectReason, SignatureHeaders, TransferTarget,
};
use rvoip_core::capability::{CapabilityDescriptor, CodecInfo, NegotiatedCodecs};
use rvoip_core::commands::{
    AiAttachOptions, AttachmentRef, InboundAction, ListenerSink, ListenerTarget, RecordingTarget,
};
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
use rvoip_harness::{
    ListenOnlyDialog, NoOpAsrProvider, NoOpTtsProvider, RecordingArtifact, RecordingSink,
    VecRecordingSink,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

struct TestStream {
    id: StreamId,
    inbound_tx: mpsc::Sender<MediaFrame>,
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

struct OneStreamAdapter {
    inbound: Mutex<Option<mpsc::Receiver<AdapterEvent>>>,
    stream: Arc<TestStream>,
    stream_gate: Option<Arc<StreamGate>>,
}

#[derive(Default)]
struct StreamGate {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl OneStreamAdapter {
    fn new() -> (Arc<Self>, mpsc::Sender<AdapterEvent>, Arc<TestStream>) {
        Self::with_gate(None)
    }

    fn new_gated() -> (
        Arc<Self>,
        mpsc::Sender<AdapterEvent>,
        Arc<TestStream>,
        Arc<StreamGate>,
    ) {
        let gate = Arc::new(StreamGate::default());
        let (adapter, events, stream) = Self::with_gate(Some(Arc::clone(&gate)));
        (adapter, events, stream, gate)
    }

    fn with_gate(
        stream_gate: Option<Arc<StreamGate>>,
    ) -> (Arc<Self>, mpsc::Sender<AdapterEvent>, Arc<TestStream>) {
        let (tx, rx) = mpsc::channel(16);
        let (in_tx, in_rx) = mpsc::channel(64);
        let (out_tx, out_rx) = mpsc::channel(64);
        let stream = Arc::new(TestStream {
            id: StreamId::new(),
            inbound_tx: in_tx,
            inbound_rx: Mutex::new(Some(in_rx)),
            outbound_tx: out_tx,
            _outbound_rx: Mutex::new(Some(out_rx)),
        });
        (
            Arc::new(Self {
                inbound: Mutex::new(Some(rx)),
                stream: stream.clone(),
                stream_gate,
            }),
            tx,
            stream,
        )
    }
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
        if let Some(gate) = &self.stream_gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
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
    let (adapter, tx, stream) = OneStreamAdapter::new();
    setup_with_adapter(adapter, tx, stream).await
}

async fn setup_with_adapter(
    adapter: Arc<OneStreamAdapter>,
    tx: mpsc::Sender<AdapterEvent>,
    stream: Arc<TestStream>,
) -> (
    Arc<Orchestrator>,
    mpsc::Sender<AdapterEvent>,
    Arc<TestStream>,
    ConnectionId,
) {
    let orch = Orchestrator::new(Config::default());
    orch.register(adapter).unwrap();
    let cid = orch
        .open_conversation(
            TenantId::new(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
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

fn frame(stream_id: StreamId, byte: u8) -> MediaFrame {
    MediaFrame {
        stream_id,
        kind: StreamKind::Audio,
        payload: Bytes::from(vec![byte; 4]),
        timestamp_rtp: 0,
        captured_at: Utc::now(),
        payload_type: Some(111),
    }
}

struct FailingRecordingSink;

#[async_trait::async_trait]
impl RecordingSink for FailingRecordingSink {
    fn try_write_now(&self, frame: MediaFrame) -> rvoip_core::harness::RecordingWrite {
        // Every frame goes through `write`.
        rvoip_core::harness::RecordingWrite::Pending(frame)
    }

    async fn write(&self, _frame: MediaFrame) -> RvResult<()> {
        Err(RvoipError::InvalidState("synthetic recording failure"))
    }

    async fn close(&self) -> RvResult<RecordingArtifact> {
        Ok(RecordingArtifact::new("memory:rec/failed"))
    }
}

#[tokio::test]
async fn pause_drops_frames_resume_writes_again() {
    let (orch, _tx, stream, connid) = setup().await;
    let sink = Arc::new(VecRecordingSink::new("memory:rec/test"));
    orch.register_recording_sink("test", sink.clone());

    let rid = orch
        .start_recording(RecordingTarget::Connection(connid), "test")
        .await
        .unwrap();

    stream
        .inbound_tx
        .send(frame(stream.id.clone(), 1))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(sink.bytes().len(), 4);

    orch.pause_recording(rid.clone()).await.unwrap();
    stream
        .inbound_tx
        .send(frame(stream.id.clone(), 2))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(sink.bytes().len(), 4, "paused recording must drop frames");

    orch.resume_recording(rid.clone()).await.unwrap();
    stream
        .inbound_tx
        .send(frame(stream.id.clone(), 3))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(sink.bytes().len(), 8, "resumed recording writes again");

    let artifact = orch.stop_recording(rid).await.unwrap();
    assert_eq!(artifact.bytes_written, 8);
}

#[tokio::test]
async fn detach_listener_aborts_task_and_drops_receiver() {
    // Bug-fix regression — `attach_listener` registered no abort
    // handle before the bug-fix sweep, so listener tasks leaked when
    // the source connection ended. This test exercises the abort
    // path via explicit `detach`.
    use rvoip_core::commands::AttachmentRef;
    let (orch, _tx, _stream, connid) = setup().await;
    let lid = orch
        .attach_listener(ListenerTarget::Connection(connid), ListenerSink::Channel)
        .unwrap();
    assert!(
        orch.listener_channel(&lid).is_some(),
        "channel taken first time"
    );
    orch.detach(AttachmentRef::Listener(lid.clone()))
        .await
        .unwrap();
    // After detach, channel registry is cleaned up — second take
    // returns None (no leaked entry).
    assert!(
        orch.listener_channel(&lid).is_none(),
        "listener_channel registry must be cleaned on detach"
    );
}

#[tokio::test]
async fn attach_listener_channel_forwards_frames() {
    let (orch, _tx, stream, connid) = setup().await;
    let lid = orch
        .attach_listener(ListenerTarget::Connection(connid), ListenerSink::Channel)
        .unwrap();
    let mut rx = orch.listener_channel(&lid).expect("channel taken");

    for i in 0..3 {
        stream
            .inbound_tx
            .send(frame(stream.id.clone(), i))
            .await
            .unwrap();
    }
    let mut got = 0;
    for _ in 0..3 {
        match tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
            Ok(Some(_)) => got += 1,
            _ => break,
        }
    }
    assert_eq!(got, 3, "listener channel must forward all 3 frames");
}

#[tokio::test]
async fn terminal_recording_route_removes_registry_owner() {
    let (orch, _events, stream, connid) = setup().await;
    orch.register_recording_sink("fail", Arc::new(FailingRecordingSink));
    let mut normalized = orch.subscribe_events();
    let recording_id = orch
        .start_recording(RecordingTarget::Connection(connid), "fail")
        .await
        .expect("recording starts");

    for value in 0..8 {
        stream
            .inbound_tx
            .send(frame(stream.id.clone(), value))
            .await
            .unwrap();
        tokio::task::yield_now().await;
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match normalized.recv().await {
                Ok(Event::RecordingStopped {
                    recording_id: id, ..
                }) if id == recording_id => return,
                Ok(_) => continue,
                Err(error) => panic!("event stream closed: {error}"),
            }
        }
    })
    .await
    .expect("terminal media route did not remove recording owner");
    assert!(orch.stop_recording(recording_id).await.is_err());
}

#[tokio::test]
async fn closed_listener_consumer_removes_listener_owner() {
    let (orch, _events, stream, connid) = setup().await;
    let mut normalized = orch.subscribe_events();
    let listener_id = orch
        .attach_listener(ListenerTarget::Connection(connid), ListenerSink::Channel)
        .expect("listener");
    let listener = orch
        .listener_channel(&listener_id)
        .expect("listener channel");
    drop(listener);

    for value in 0..8 {
        stream
            .inbound_tx
            .send(frame(stream.id.clone(), value))
            .await
            .unwrap();
        tokio::task::yield_now().await;
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match normalized.recv().await {
                Ok(Event::ListenerDetached {
                    listener_id: id, ..
                }) if id == listener_id => return,
                Ok(_) => continue,
                Err(error) => panic!("event stream closed: {error}"),
            }
        }
    })
    .await
    .expect("terminal listener route did not remove owner");
    assert!(orch.listener_channel(&listener_id).is_none());
}

#[tokio::test]
async fn terminal_ai_route_removes_attachment_owner() {
    let (orch, _events, stream, connid) = setup().await;
    orch.register_asr_provider("terminal-ai", Arc::new(NoOpAsrProvider));
    orch.register_tts_provider("terminal-ai", Arc::new(NoOpTtsProvider));
    orch.register_dialog_provider("terminal-ai", Arc::new(ListenOnlyDialog));
    let mut normalized = orch.subscribe_events();
    let attachment_id = orch
        .attach_ai(connid, AiAttachOptions::new("terminal-ai"))
        .await
        .expect("AI attachment");

    for value in 0..8 {
        stream
            .inbound_tx
            .send(frame(stream.id.clone(), value))
            .await
            .unwrap();
        tokio::task::yield_now().await;
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match normalized.recv().await {
                Ok(Event::AiDetached {
                    attachment_id: id, ..
                }) if id == attachment_id => return,
                Ok(_) => continue,
                Err(error) => panic!("event stream closed: {error}"),
            }
        }
    })
    .await
    .expect("terminal media route did not remove AI owner");
    assert!(orch.detach(AttachmentRef::Ai(attachment_id)).await.is_err());
}

#[tokio::test]
async fn abrupt_connection_end_removes_every_observer_registry_entry() {
    let (orch, events, _stream, connid) = setup().await;
    orch.register_recording_sink(
        "cleanup",
        Arc::new(VecRecordingSink::new("memory:rec/cleanup")),
    );
    orch.register_asr_provider("cleanup", Arc::new(NoOpAsrProvider));
    orch.register_tts_provider("cleanup", Arc::new(NoOpTtsProvider));
    orch.register_dialog_provider("cleanup", Arc::new(ListenOnlyDialog));

    let recording_id = orch
        .start_recording(RecordingTarget::Connection(connid.clone()), "cleanup")
        .await
        .expect("recording");
    let transcription_id = orch
        .start_transcription(RecordingTarget::Connection(connid.clone()), "cleanup")
        .await
        .expect("transcription");
    let ai_id = orch
        .attach_ai(connid.clone(), AiAttachOptions::new("cleanup"))
        .await
        .expect("AI");
    let listener_id = orch
        .attach_listener(
            ListenerTarget::Connection(connid.clone()),
            ListenerSink::Channel,
        )
        .expect("listener");
    let mut listener = orch
        .listener_channel(&listener_id)
        .expect("listener channel");
    let graph = orch
        .media_graph_for_connection(connid.clone())
        .await
        .expect("graph");

    events
        .send(AdapterEvent::Ended {
            connection_id: connid,
            reason: EndReason::Normal,
        })
        .await
        .expect("end event");

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if graph.latest_snapshot().source_state
                == rvoip_core::media_graph::MediaGraphSourceState::Shutdown
            {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("graph shutdown");

    assert!(orch.stop_recording(recording_id).await.is_err());
    assert!(orch.stop_transcription(transcription_id).await.is_err());
    assert!(orch.detach(AttachmentRef::Ai(ai_id)).await.is_err());
    assert!(orch.listener_channel(&listener_id).is_none());
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), listener.recv()).await,
        Ok(None)
    ));
}

#[tokio::test]
async fn disconnect_during_stream_lookup_cannot_install_a_stale_recording() {
    let (adapter, adapter_events, stream, gate) = OneStreamAdapter::new_gated();
    let (orch, adapter_events, _stream, connid) =
        setup_with_adapter(adapter, adapter_events, stream).await;
    orch.register_recording_sink("race", Arc::new(VecRecordingSink::new("memory:rec/race")));
    let mut normalized_events = orch.subscribe_events();

    let recording = {
        let orch = Arc::clone(&orch);
        let connid = connid.clone();
        tokio::spawn(async move {
            orch.start_recording(RecordingTarget::Connection(connid), "race")
                .await
        })
    };
    gate.entered.notified().await;

    adapter_events
        .send(AdapterEvent::Ended {
            connection_id: connid.clone(),
            reason: EndReason::Normal,
        })
        .await
        .expect("end event");
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match normalized_events.recv().await {
                Ok(rvoip_core::events::Event::ConnectionEnded { connection_id, .. })
                    if connection_id == connid =>
                {
                    return
                }
                Ok(_) => continue,
                Err(error) => panic!("normalized event stream closed: {error}"),
            }
        }
    })
    .await
    .expect("connection teardown");

    gate.release.notify_one();
    assert!(matches!(
        recording.await.expect("recording task"),
        Err(RvoipError::ConnectionNotFound(id)) if id == connid
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), async {
            loop {
                match normalized_events.recv().await {
                    Ok(Event::RecordingStarted { .. }) => return true,
                    Ok(_) => continue,
                    Err(_) => return false,
                }
            }
        })
        .await
        .is_err(),
        "a stale RecordingStarted event followed ConnectionEnded"
    );
}

#[tokio::test]
async fn disconnect_during_ai_setup_cannot_install_or_emit_stale_attachment() {
    let (adapter, adapter_events, stream, gate) = OneStreamAdapter::new_gated();
    let (orch, adapter_events, _stream, connid) =
        setup_with_adapter(adapter, adapter_events, stream).await;
    orch.register_asr_provider("race-ai", Arc::new(NoOpAsrProvider));
    orch.register_tts_provider("race-ai", Arc::new(NoOpTtsProvider));
    orch.register_dialog_provider("race-ai", Arc::new(ListenOnlyDialog));
    let mut normalized_events = orch.subscribe_events();

    let attachment = {
        let orch = Arc::clone(&orch);
        let connid = connid.clone();
        tokio::spawn(async move {
            orch.attach_ai(connid, AiAttachOptions::new("race-ai"))
                .await
        })
    };
    gate.entered.notified().await;
    adapter_events
        .send(AdapterEvent::Ended {
            connection_id: connid.clone(),
            reason: EndReason::Normal,
        })
        .await
        .expect("end event");
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match normalized_events.recv().await {
                Ok(Event::ConnectionEnded { connection_id, .. }) if connection_id == connid => {
                    return
                }
                Ok(_) => continue,
                Err(error) => panic!("normalized event stream closed: {error}"),
            }
        }
    })
    .await
    .expect("connection teardown");

    gate.release.notify_one();
    assert!(matches!(
        attachment.await.expect("AI setup task"),
        Err(RvoipError::ConnectionNotFound(id)) if id == connid
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), async {
            loop {
                match normalized_events.recv().await {
                    Ok(Event::AiAttached { .. }) => return true,
                    Ok(_) => continue,
                    Err(_) => return false,
                }
            }
        })
        .await
        .is_err(),
        "a stale AiAttached event followed ConnectionEnded"
    );
}

/// A factory hands every recording its own sink, so concurrent recordings
/// neither mix frames nor close each other out.
struct CountingSinkFactory {
    opened: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl rvoip_core::harness::RecordingSinkFactory for CountingSinkFactory {
    async fn open(
        &self,
        recording_id: &rvoip_core::ids::RecordingId,
    ) -> RvResult<Arc<dyn RecordingSink>> {
        self.opened.lock().unwrap().push(recording_id.to_string());
        Ok(Arc::new(VecRecordingSink::new(format!(
            "memory:rec/{recording_id}"
        ))))
    }
}

#[tokio::test]
async fn a_sink_factory_gives_each_recording_its_own_sink() {
    let (orch, _tx, stream, connid) = setup().await;
    let opened = Arc::new(Mutex::new(Vec::new()));
    orch.register_recording_sink_factory(
        "per-recording",
        Arc::new(CountingSinkFactory {
            opened: Arc::clone(&opened),
        }),
    );

    let first = orch
        .start_recording(RecordingTarget::Connection(connid.clone()), "per-recording")
        .await
        .expect("first recording");
    let second = orch
        .start_recording(RecordingTarget::Connection(connid), "per-recording")
        .await
        .expect("second recording");
    assert_ne!(first, second);
    assert_eq!(
        opened.lock().unwrap().len(),
        2,
        "each recording opens its own sink rather than sharing one"
    );

    stream
        .inbound_tx
        .send(frame(stream.id.clone(), 1))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Stopping the first must not close the second out from under it: the
    // shared-sink shape closed whichever recording stopped first.
    let first_artifact = orch.stop_recording(first).await.expect("stop first");
    assert!(first_artifact.url.contains("memory:rec/"));
    let second_artifact = orch.stop_recording(second).await.expect("stop second");
    assert_ne!(
        first_artifact.url, second_artifact.url,
        "two recordings must produce two distinct artifacts"
    );
}

#[tokio::test]
async fn an_unregistered_sink_name_is_still_refused() {
    let (orch, _tx, _stream, connid) = setup().await;
    assert!(
        orch.start_recording(RecordingTarget::Connection(connid), "absent")
            .await
            .is_err(),
        "resolving neither a factory nor a sink must fail closed"
    );
}

#[tokio::test]
async fn a_conference_admits_a_member_and_reports_it() {
    let (orch, _tx, _stream, connid) = setup().await;
    let conference = orch.conference_create(8_000);

    orch.conference_join(&conference, connid.clone())
        .await
        .expect("a live connection with an audio stream joins");
    assert_eq!(
        orch.conference_members(&conference).await.expect("members"),
        vec![connid.clone()]
    );

    // Joining twice would double this member's voice in the mix.
    assert!(
        orch.conference_join(&conference, connid.clone())
            .await
            .is_err(),
        "a connection cannot join the same conference twice"
    );

    orch.conference_leave(&conference, &connid)
        .await
        .expect("leave");
    assert!(orch
        .conference_members(&conference)
        .await
        .expect("members")
        .is_empty());

    // Leaving again is the same requested end state, not a failure.
    orch.conference_leave(&conference, &connid)
        .await
        .expect("leaving twice is idempotent");

    orch.conference_end(&conference).await.expect("end");
    assert!(
        orch.conference_members(&conference).await.is_err(),
        "an ended conference is gone, not empty"
    );
}

#[tokio::test]
async fn an_unknown_conference_is_refused_rather_than_created() {
    let (orch, _tx, _stream, connid) = setup().await;
    let absent = rvoip_core::conference::ConferenceId::new();
    assert!(orch.conference_join(&absent, connid).await.is_err());
    assert!(orch.conference_end(&absent).await.is_err());
}

#[tokio::test]
async fn a_silenced_member_hears_without_being_heard() {
    let (orch, _tx, _stream, connid) = setup().await;
    let conference = orch.conference_create(8_000);
    orch.conference_join(&conference, connid.clone())
        .await
        .expect("join");

    orch.conference_set_contribution(&conference, &connid, false)
        .await
        .expect("a member can be silenced without leaving");
    orch.conference_set_contribution(&conference, &connid, true)
        .await
        .expect("and unsilenced again");

    let stranger = ConnectionId::new();
    assert!(
        orch.conference_set_contribution(&conference, &stranger, false)
            .await
            .is_err(),
        "silencing a connection that is not a member is refused"
    );
}

/// A publisher that records what the conference mix hands it.
struct MixPublisher {
    codec: CodecInfo,
    frames_tx: mpsc::Sender<MediaFrame>,
}

impl MixPublisher {
    fn new(name: &str) -> (Arc<Self>, mpsc::Receiver<MediaFrame>) {
        let (frames_tx, frames_rx) = mpsc::channel(256);
        (
            Arc::new(Self {
                codec: CodecInfo {
                    name: name.into(),
                    clock_rate_hz: 8_000,
                    channels: 1,
                    fmtp: None,
                    payload_type: None,
                },
                frames_tx,
            }),
            frames_rx,
        )
    }
}

#[async_trait::async_trait]
impl rvoip_core::broadcast::BroadcastPublisher for MixPublisher {
    fn descriptor(&self) -> rvoip_core::broadcast::BroadcastDescriptor {
        rvoip_core::broadcast::BroadcastDescriptor {
            transport: rvoip_core::broadcast::BroadcastTransport::UctpQuic,
            namespace: "conference-mix".into(),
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
    async fn close(self: Arc<Self>) -> RvResult<()> {
        Ok(())
    }
}

/// 20 ms of loud µ-law (code 0x00 is near full scale).
fn loud_pcmu(stream_id: StreamId) -> MediaFrame {
    MediaFrame {
        stream_id,
        kind: StreamKind::Audio,
        payload: Bytes::from(vec![0x00; 160]),
        timestamp_rtp: 0,
        captured_at: Utc::now(),
        payload_type: Some(0),
    }
}

#[tokio::test]
async fn a_conference_mix_feeds_a_broadcast_publisher_as_one_source() {
    let (orch, _tx, stream, connid) = setup().await;
    let conference = orch.conference_create(8_000);
    orch.conference_join(&conference, connid.clone())
        .await
        .expect("join");
    let (publisher, mut mix) = MixPublisher::new("PCMA");
    let broadcast = orch
        .conference_attach_broadcast_publisher(&conference, publisher.clone())
        .await
        .expect("attach the mix to a publisher");
    assert_eq!(broadcast.conference_id(), &conference);
    assert!(broadcast.is_attached().await);
    assert_eq!(
        orch.conference_members(&conference).await.expect("members"),
        vec![connid.clone()],
        "the broadcast tap is not a member"
    );

    // The member speaks; the publisher hears it in its own codec (A-law
    // silence is 0xD5, so anything else is the member's voice in the mix).
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let _ = stream.inbound_tx.try_send(loud_pcmu(stream.id.clone()));
            let frame = mix.recv().await.expect("publisher input open");
            assert_eq!(frame.payload.len(), 160, "one 20 ms A-law frame per tick");
            if frame.payload.iter().any(|byte| *byte != 0xD5) {
                return;
            }
        }
    })
    .await
    .expect("the member's voice reaches the broadcast");

    broadcast.close().await.expect("close the tap");
    tokio::time::sleep(Duration::from_millis(60)).await;
    while mix.try_recv().is_ok() {}
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        mix.try_recv().is_err(),
        "a closed tap receives nothing more"
    );
    assert_eq!(
        orch.conference_members(&conference).await.expect("members"),
        vec![connid],
        "closing the tap leaves the conference alone"
    );
}

#[tokio::test]
async fn a_conference_broadcast_ends_with_its_publisher_or_conference() {
    let (orch, _tx, _stream, connid) = setup().await;
    let conference = orch.conference_create(8_000);
    orch.conference_join(&conference, connid)
        .await
        .expect("join");

    let (publisher, mix) = MixPublisher::new("PCMU");
    let broadcast = orch
        .conference_attach_broadcast_publisher(&conference, publisher)
        .await
        .expect("attach");
    drop(mix);
    tokio::time::timeout(Duration::from_secs(2), async {
        while broadcast.is_attached().await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the mixer drops a tap whose publisher went away");

    let (publisher, _mix) = MixPublisher::new("PCMU");
    let broadcast = orch
        .conference_attach_broadcast_publisher(&conference, publisher)
        .await
        .expect("attach again");
    orch.conference_end(&conference).await.expect("end");
    assert!(!broadcast.is_attached().await);
    broadcast
        .close()
        .await
        .expect("closing after the conference ended");

    let (closed, frames) = MixPublisher::new("PCMU");
    drop(frames);
    let conference = orch.conference_create(8_000);
    assert!(orch
        .conference_attach_broadcast_publisher(&conference, closed)
        .await
        .is_err());
    let (publisher, _mix) = MixPublisher::new("PCMU");
    assert!(orch
        .conference_attach_broadcast_publisher(
            &rvoip_core::conference::ConferenceId::new(),
            publisher
        )
        .await
        .is_err());
}

async fn wait_for_event<F>(rx: &mut tokio::sync::broadcast::Receiver<Event>, mut f: F) -> Event
where
    F: FnMut(&Event) -> bool,
{
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match rx.recv().await {
                Ok(event) if f(&event) => return event,
                Ok(_) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(error) => panic!("event stream closed: {error}"),
            }
        }
    })
    .await
    .expect("expected event was not emitted")
}

struct CloseFailingRecordingSink;

#[async_trait::async_trait]
impl RecordingSink for CloseFailingRecordingSink {
    fn try_write_now(&self, frame: MediaFrame) -> rvoip_core::harness::RecordingWrite {
        // Every frame goes through `write`.
        rvoip_core::harness::RecordingWrite::Pending(frame)
    }

    async fn write(&self, _frame: MediaFrame) -> RvResult<()> {
        Ok(())
    }

    async fn close(&self) -> RvResult<RecordingArtifact> {
        Err(RvoipError::InvalidState("synthetic close failure"))
    }
}

#[tokio::test]
async fn a_failing_sink_write_emits_recording_failed_once() {
    use rvoip_core::events::RecordingFailure;
    let (orch, _events, stream, connid) = setup().await;
    orch.register_recording_sink("fail", Arc::new(FailingRecordingSink));
    let mut normalized = orch.subscribe_events();
    let recording_id = orch
        .start_recording(RecordingTarget::Connection(connid), "fail")
        .await
        .expect("recording starts");

    for value in 0..8 {
        stream
            .inbound_tx
            .send(frame(stream.id.clone(), value))
            .await
            .unwrap();
        tokio::task::yield_now().await;
    }
    let failed = wait_for_event(&mut normalized, |event| {
        matches!(event, Event::RecordingFailed { recording_id: id, .. } if id == &recording_id)
    })
    .await;
    let Event::RecordingFailed { reason, .. } = failed else {
        unreachable!()
    };
    assert_eq!(reason, RecordingFailure::SinkWriteFailed);
    // The owner is removed afterwards; the failure is not repeated.
    wait_for_event(&mut normalized, |event| {
        matches!(event, Event::RecordingStopped { recording_id: id, .. } if id == &recording_id)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    while let Ok(event) = normalized.try_recv() {
        assert!(
            !matches!(
                &event,
                Event::RecordingFailed { recording_id: id, reason: RecordingFailure::SinkWriteFailed, .. }
                    if id == &recording_id
            ),
            "write failure must be reported once"
        );
    }
}

/// Fails on the synchronous fast path; `write` would succeed, so a
/// RecordingFailed event can only come from the fast-path error.
struct FastPathFailingRecordingSink;

#[async_trait::async_trait]
impl RecordingSink for FastPathFailingRecordingSink {
    fn try_write_now(&self, _frame: MediaFrame) -> rvoip_core::harness::RecordingWrite {
        rvoip_core::harness::RecordingWrite::Done(Err(RvoipError::InvalidState(
            "synthetic fast-path recording failure",
        )))
    }

    async fn write(&self, _frame: MediaFrame) -> RvResult<()> {
        Ok(())
    }

    async fn close(&self) -> RvResult<RecordingArtifact> {
        Ok(RecordingArtifact::new("memory:rec/fast-path-failed"))
    }
}

#[tokio::test]
async fn a_failing_fast_path_write_emits_recording_failed() {
    use rvoip_core::events::RecordingFailure;
    let (orch, _events, stream, connid) = setup().await;
    orch.register_recording_sink("fast-fail", Arc::new(FastPathFailingRecordingSink));
    let mut normalized = orch.subscribe_events();
    let recording_id = orch
        .start_recording(RecordingTarget::Connection(connid), "fast-fail")
        .await
        .expect("recording starts");

    for value in 0..8 {
        stream
            .inbound_tx
            .send(frame(stream.id.clone(), value))
            .await
            .unwrap();
        tokio::task::yield_now().await;
    }
    let failed = wait_for_event(&mut normalized, |event| {
        matches!(event, Event::RecordingFailed { recording_id: id, .. } if id == &recording_id)
    })
    .await;
    let Event::RecordingFailed { reason, .. } = failed else {
        unreachable!()
    };
    assert_eq!(reason, RecordingFailure::SinkWriteFailed);
}

#[tokio::test]
async fn a_failing_sink_close_emits_recording_failed_on_stop() {
    use rvoip_core::events::RecordingFailure;
    let (orch, _events, _stream, connid) = setup().await;
    orch.register_recording_sink("close-fail", Arc::new(CloseFailingRecordingSink));
    let mut normalized = orch.subscribe_events();
    let recording_id = orch
        .start_recording(RecordingTarget::Connection(connid), "close-fail")
        .await
        .expect("recording starts");

    assert!(orch.stop_recording(recording_id.clone()).await.is_err());
    let failed = wait_for_event(&mut normalized, |event| {
        matches!(event, Event::RecordingFailed { recording_id: id, .. } if id == &recording_id)
    })
    .await;
    let Event::RecordingFailed { reason, .. } = failed else {
        unreachable!()
    };
    assert_eq!(reason, RecordingFailure::SinkCloseFailed);
    assert!(
        !matches!(normalized.try_recv(), Ok(Event::RecordingComplete { .. })),
        "a failed close produces no artifact"
    );
}

#[derive(Clone, Copy)]
enum AsrFault {
    Push,
    Close,
}

struct FaultyAsrStream(AsrFault);

#[async_trait::async_trait]
impl rvoip_harness::AsrStream for FaultyAsrStream {
    async fn push(&self, _frame: MediaFrame) -> RvResult<()> {
        match self.0 {
            AsrFault::Push => Err(RvoipError::InvalidState("synthetic push failure")),
            AsrFault::Close => Ok(()),
        }
    }
    async fn next(&self) -> Option<rvoip_harness::AsrResult> {
        std::future::pending().await
    }
    async fn close(&self) -> RvResult<()> {
        match self.0 {
            AsrFault::Push => Ok(()),
            AsrFault::Close => Err(RvoipError::InvalidState("synthetic close failure")),
        }
    }
}

struct FaultyAsrProvider(AsrFault);

#[async_trait::async_trait]
impl rvoip_harness::AsrProvider for FaultyAsrProvider {
    async fn open_stream(
        &self,
        _connection_id: ConnectionId,
        _config: rvoip_harness::AsrConfig,
    ) -> RvResult<Box<dyn rvoip_harness::AsrStream>> {
        Ok(Box::new(FaultyAsrStream(self.0)))
    }
}

#[tokio::test]
async fn a_failing_asr_push_emits_transcription_failed() {
    use rvoip_core::events::TranscriptionFailure;
    let (orch, _events, stream, connid) = setup().await;
    orch.register_asr_provider("push-fail", Arc::new(FaultyAsrProvider(AsrFault::Push)));
    let mut normalized = orch.subscribe_events();
    let transcription_id = orch
        .start_transcription(RecordingTarget::Connection(connid), "push-fail")
        .await
        .expect("transcription starts");

    stream
        .inbound_tx
        .send(frame(stream.id.clone(), 1))
        .await
        .unwrap();
    let failed = wait_for_event(&mut normalized, |event| {
        matches!(event, Event::TranscriptionFailed { transcription_id: id, .. } if id == &transcription_id)
    })
    .await;
    let Event::TranscriptionFailed { reason, .. } = failed else {
        unreachable!()
    };
    assert_eq!(reason, TranscriptionFailure::PushFailed);
}

#[tokio::test]
async fn a_failing_asr_close_emits_transcription_failed() {
    use rvoip_core::events::TranscriptionFailure;
    let (orch, _events, _stream, connid) = setup().await;
    orch.register_asr_provider("close-fail", Arc::new(FaultyAsrProvider(AsrFault::Close)));
    let mut normalized = orch.subscribe_events();
    let transcription_id = orch
        .start_transcription(RecordingTarget::Connection(connid), "close-fail")
        .await
        .expect("transcription starts");

    orch.stop_transcription(transcription_id.clone())
        .await
        .expect("stop succeeds");
    let failed = wait_for_event(&mut normalized, |event| {
        matches!(event, Event::TranscriptionFailed { transcription_id: id, .. } if id == &transcription_id)
    })
    .await;
    let Event::TranscriptionFailed { reason, .. } = failed else {
        unreachable!()
    };
    assert_eq!(reason, TranscriptionFailure::CloseFailed);
}
