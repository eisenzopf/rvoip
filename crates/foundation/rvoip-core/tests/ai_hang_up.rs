//! `DialogAction::HangUp`: an `attach_ai` agent says goodbye, which the
//! caller cannot cut off, and then its call is hung up, within the
//! attachment's dialog timeout.

use async_trait::async_trait;
use bytes::Bytes;
use rvoip_core::adapter::{AdapterEvent, EndReason};
use rvoip_core::capability::{CapabilityDescriptor, NegotiatedCodecs};
use rvoip_core::commands::{AiAttachOptions, AttachmentRef, InboundAction};
use rvoip_core::connection::{Connection, ConnectionState, Direction, Transport, TransportHandle};
use rvoip_core::error::{Result as RvResult, RvoipError};
use rvoip_core::events::{AiTerminalFailure, AiTerminalOutcome, Event};
use rvoip_core::harness::{
    AsrConfig, AsrProvider, AsrResult, AsrStream, DialogAction, DialogContext, DialogProvider,
    DialogSession, Speech, ToolCall, ToolContext, ToolExecutor, ToolOutcome, ToolResult,
    TtsAudioFormat, TtsPlayback, TtsProvider, TtsRequest,
};
use rvoip_core::ids::{ConnectionId, ParticipantId, StreamId};
use rvoip_core::session::SessionState;
use rvoip_core::stream::{MediaFrame, StreamKind};
use rvoip_testkit::{accepted_inbound_call, AcceptedCall, AdapterCall};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, Semaphore};

const DEADLINE: Duration = Duration::from_secs(5);
/// Room for something that must not happen to happen.
const SETTLE: Duration = Duration::from_millis(80);
/// Frames in every goodbye.
const FRAMES: usize = 3;
const OPEN: usize = 1_000;

#[derive(Clone, Debug, PartialEq)]
enum Step {
    Turn,
    ToolResults(usize),
    Synthesize,
    PlaybackCancelled,
    PlaybackCompleted,
}

/// ASR, dialog, TTS and tools for one attachment, driven by the test.
struct Script {
    steps: Mutex<Vec<Step>>,
    results: tokio::sync::Mutex<mpsc::UnboundedReceiver<AsrResult>>,
    /// What `start` returns.
    first: Mutex<Option<DialogAction>>,
    /// What `on_tool_results` returns.
    after_tools: Mutex<Option<DialogAction>>,
    synthesis_fails: AtomicBool,
    /// Held before every frame after the first while closed.
    playback_gate: Semaphore,
}

impl Script {
    fn step(&self, step: Step) {
        self.steps.lock().unwrap().push(step);
    }

    fn steps(&self) -> Vec<Step> {
        self.steps.lock().unwrap().clone()
    }

    async fn wait_for(&self, step: Step) {
        tokio::time::timeout(DEADLINE, async {
            while !self.steps().contains(&step) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {step:?}: {:?}", self.steps()));
    }
}

struct Providers(Arc<Script>);

#[async_trait]
impl AsrProvider for Providers {
    async fn open_stream(&self, _: ConnectionId, _: AsrConfig) -> RvResult<Box<dyn AsrStream>> {
        Ok(Box::new(Providers(self.0.clone())))
    }
}

#[async_trait]
impl AsrStream for Providers {
    async fn push(&self, _: MediaFrame) -> RvResult<()> {
        Ok(())
    }
    async fn next(&self) -> Option<AsrResult> {
        self.0.results.lock().await.recv().await
    }
    async fn close(&self) -> RvResult<()> {
        Ok(())
    }
}

#[async_trait]
impl DialogProvider for Providers {
    async fn open(&self, _: DialogContext) -> RvResult<Box<dyn DialogSession>> {
        Ok(Box::new(Providers(self.0.clone())))
    }
}

#[async_trait]
impl DialogSession for Providers {
    async fn start(&mut self) -> RvResult<DialogAction> {
        Ok(self
            .0
            .first
            .lock()
            .unwrap()
            .take()
            .unwrap_or(DialogAction::Listen))
    }

    async fn turn(&mut self, _: &AsrResult) -> RvResult<DialogAction> {
        self.0.step(Step::Turn);
        Ok(DialogAction::Say {
            text: "reply".into(),
            voice: None,
        })
    }

    async fn on_tool_results(&mut self, results: Vec<ToolResult>) -> RvResult<DialogAction> {
        self.0.step(Step::ToolResults(results.len()));
        Ok(self
            .0
            .after_tools
            .lock()
            .unwrap()
            .take()
            .unwrap_or(DialogAction::Listen))
    }
}

#[async_trait]
impl TtsProvider for Providers {
    async fn synthesize(&self, _: TtsRequest) -> RvResult<Box<dyn TtsPlayback>> {
        self.0.step(Step::Synthesize);
        if self.0.synthesis_fails.load(Ordering::SeqCst) {
            return Err(RvoipError::InvalidState("synthesis failed"));
        }
        Ok(Box::new(Playback {
            script: self.0.clone(),
            frames: AtomicUsize::new(0),
        }))
    }
}

#[async_trait]
impl ToolExecutor for Providers {
    async fn call(&self, _: &ToolContext, call: &ToolCall) -> ToolOutcome {
        ToolOutcome::Completed(call.arguments.clone())
    }
}

/// [`FRAMES`] 20 ms PCM frames.
struct Playback {
    script: Arc<Script>,
    frames: AtomicUsize,
}

#[async_trait]
impl TtsPlayback for Playback {
    fn audio_format(&self) -> TtsAudioFormat {
        TtsAudioFormat::PcmS16Le {
            sample_rate_hz: 8_000,
        }
    }
    async fn next_frame(&self) -> Option<MediaFrame> {
        let index = self.frames.fetch_add(1, Ordering::SeqCst);
        if index == FRAMES {
            self.script.step(Step::PlaybackCompleted);
            return None;
        }
        if index > 0 {
            self.script
                .playback_gate
                .acquire()
                .await
                .expect("gate")
                .forget();
        }
        Some(MediaFrame {
            stream_id: StreamId::new(),
            kind: StreamKind::Audio,
            payload: Bytes::from(vec![0u8; 320]),
            timestamp_rtp: 0,
            captured_at: chrono::Utc::now(),
            payload_type: None,
        })
    }
    async fn cancel(&self) -> RvResult<()> {
        self.script.step(Step::PlaybackCancelled);
        Ok(())
    }
}

fn goodbye() -> DialogAction {
    DialogAction::HangUp {
        say: Some(Speech::new("Thanks for calling. Goodbye.")),
    }
}

struct Fixture {
    call: AcceptedCall,
    script: Arc<Script>,
    events: broadcast::Receiver<Event>,
    speech: mpsc::UnboundedSender<AsrResult>,
    spoken: mpsc::Receiver<MediaFrame>,
    attachment: rvoip_core::ids::AiAttachmentId,
}

/// How the test sets up the attachment.
#[derive(Default)]
struct Setup {
    after_tools: Option<DialogAction>,
    playback_held: bool,
    synthesis_fails: bool,
    dialog_timeout: Option<Duration>,
}

impl Fixture {
    async fn attach(first: DialogAction, setup: Setup) -> Self {
        let call = accepted_inbound_call(None).await;
        Self::attach_to(call, first, setup).await
    }

    async fn attach_to(call: AcceptedCall, first: DialogAction, setup: Setup) -> Self {
        let (speech, results) = mpsc::unbounded_channel();
        let script = Arc::new(Script {
            steps: Mutex::default(),
            results: tokio::sync::Mutex::new(results),
            first: Mutex::new(Some(first)),
            after_tools: Mutex::new(setup.after_tools),
            synthesis_fails: AtomicBool::new(setup.synthesis_fails),
            playback_gate: Semaphore::new(if setup.playback_held { 0 } else { OPEN }),
        });
        let providers = Arc::new(Providers(script.clone()));
        call.orch.register_asr_provider("ai", providers.clone());
        call.orch.register_dialog_provider("ai", providers.clone());
        call.orch.register_tts_provider("ai", providers.clone());
        let spoken = call.stream.take_outbound().expect("outbound audio");
        let events = call.orch.subscribe_events();
        let mut options = AiAttachOptions::new("ai").with_tools(providers);
        if let Some(timeout) = setup.dialog_timeout {
            options = options.with_dialog_timeout(timeout);
        }
        let attachment = call
            .orch
            .attach_ai(call.connection_id.clone(), options)
            .await
            .expect("attach AI");
        Self {
            call,
            script,
            events,
            speech,
            spoken,
            attachment,
        }
    }

    fn say(&self, text: &str, is_final: bool) {
        self.speech
            .send(AsrResult {
                stream_id: StreamId::new(),
                speaker: None,
                text: text.into(),
                confidence: 1.0,
                is_final,
            })
            .expect("attachment alive");
    }

    async fn hear_frame(&mut self) {
        tokio::time::timeout(DEADLINE, self.spoken.recv())
            .await
            .expect("timed out waiting for the goodbye")
            .expect("outbound open");
    }

    fn release_playback(&self) {
        self.script.playback_gate.add_permits(OPEN);
    }

    /// How often the adapter was told to end `connection`, with which reasons.
    fn ends_of(&self, connection: &ConnectionId) -> Vec<EndReason> {
        self.call
            .adapter
            .calls()
            .into_iter()
            .filter_map(|call| match call {
                AdapterCall::End(id, reason) if &id == connection => Some(reason),
                _ => None,
            })
            .collect()
    }

    fn hang_ups(&self) -> usize {
        self.ends_of(&self.call.connection_id).len()
    }

    async fn hung_up(&self) {
        tokio::time::timeout(DEADLINE, async {
            while self.hang_ups() == 0 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("timed out waiting for the hang-up");
        // Once, as a normal end, and no more after a pause.
        tokio::time::sleep(SETTLE).await;
        assert!(matches!(
            self.ends_of(&self.call.connection_id).as_slice(),
            [EndReason::Normal]
        ));
        // The fake adapter only records the hang-up. A real one reports the
        // call over once the far end has it.
        self.call
            .events
            .send(AdapterEvent::Ended {
                connection_id: self.call.connection_id.clone(),
                reason: EndReason::Normal,
            })
            .await
            .expect("adapter events open");
    }

    /// The attachment's outcome, and the barge-ins reported before it.
    async fn outcome(&mut self) -> (AiTerminalOutcome, usize) {
        tokio::time::timeout(DEADLINE, async {
            let mut barge_ins = 0;
            loop {
                match self.events.recv().await.expect("event channel open") {
                    Event::BargeInDetected { .. } => barge_ins += 1,
                    Event::AiTerminated {
                        attachment_id,
                        outcome,
                        ..
                    } if attachment_id == self.attachment => return (outcome, barge_ins),
                    _ => {}
                }
            }
        })
        .await
        .expect("timed out waiting for the attachment to end")
    }
}

#[tokio::test]
async fn a_goodbye_plays_to_the_end_then_the_call_is_hung_up() {
    let mut fixture = Fixture::attach(goodbye(), Setup::default()).await;
    for _ in 0..FRAMES {
        fixture.hear_frame().await;
    }
    // The last frame is still playing.
    assert_eq!(fixture.hang_ups(), 0);
    fixture.hung_up().await;
    assert_eq!(fixture.outcome().await, (AiTerminalOutcome::Ended, 0));
    let steps = fixture.script.steps();
    assert!(steps.contains(&Step::PlaybackCompleted), "{steps:?}");
    assert!(!steps.contains(&Step::PlaybackCancelled), "{steps:?}");
}

#[tokio::test]
async fn the_caller_cannot_cut_the_goodbye_off_and_gets_no_more_turns() {
    let mut fixture = Fixture::attach(
        goodbye(),
        Setup {
            playback_held: true,
            ..Setup::default()
        },
    )
    .await;
    fixture.hear_frame().await;
    fixture.say("wait", false);
    fixture.say("wait, one more thing", true);
    tokio::time::sleep(SETTLE).await;
    assert_eq!(fixture.hang_ups(), 0);
    fixture.release_playback();
    for _ in 1..FRAMES {
        fixture.hear_frame().await;
    }
    fixture.hung_up().await;
    assert_eq!(fixture.outcome().await, (AiTerminalOutcome::Ended, 0));
    let steps = fixture.script.steps();
    assert!(!steps.contains(&Step::Turn), "{steps:?}");
    assert!(!steps.contains(&Step::PlaybackCancelled), "{steps:?}");
}

#[tokio::test]
async fn a_stuck_goodbye_is_cut_off_at_the_dialog_timeout_and_still_hangs_up() {
    let limit = Duration::from_millis(300);
    let mut fixture = Fixture::attach(
        goodbye(),
        Setup {
            playback_held: true,
            dialog_timeout: Some(limit),
            ..Setup::default()
        },
    )
    .await;
    let begun = tokio::time::Instant::now();
    fixture.hear_frame().await;
    fixture.hung_up().await;
    assert!(begun.elapsed() >= limit - Duration::from_millis(50));
    fixture.script.wait_for(Step::PlaybackCancelled).await;
    assert_eq!(fixture.outcome().await, (AiTerminalOutcome::TimedOut, 0));
}

#[tokio::test]
async fn a_goodbye_that_cannot_be_synthesized_still_hangs_up() {
    let mut fixture = Fixture::attach(
        goodbye(),
        Setup {
            synthesis_fails: true,
            ..Setup::default()
        },
    )
    .await;
    fixture.hung_up().await;
    assert_eq!(
        fixture.outcome().await,
        (AiTerminalOutcome::Failed(AiTerminalFailure::Provider), 0)
    );
}

#[tokio::test]
async fn a_silent_hang_up_ends_the_call_at_once() {
    let mut fixture = Fixture::attach(DialogAction::HangUp { say: None }, Setup::default()).await;
    fixture.hung_up().await;
    assert_eq!(fixture.outcome().await, (AiTerminalOutcome::Ended, 0));
    assert!(fixture.script.steps().is_empty());
}

#[tokio::test]
async fn a_tool_result_can_lead_to_the_goodbye() {
    let mut fixture = Fixture::attach(
        DialogAction::CallTools {
            calls: vec![ToolCall::new(
                "close-1",
                "close_ticket",
                serde_json::json!({}),
            )],
            say: None,
        },
        Setup {
            after_tools: Some(goodbye()),
            ..Setup::default()
        },
    )
    .await;
    for _ in 0..FRAMES {
        fixture.hear_frame().await;
    }
    fixture.hung_up().await;
    assert_eq!(fixture.outcome().await, (AiTerminalOutcome::Ended, 0));
    assert_eq!(fixture.script.steps()[0], Step::ToolResults(1));
}

#[tokio::test]
async fn a_caller_who_hangs_up_during_the_goodbye_is_not_hung_up_again() {
    let mut fixture = Fixture::attach(
        goodbye(),
        Setup {
            playback_held: true,
            ..Setup::default()
        },
    )
    .await;
    fixture.hear_frame().await;
    fixture
        .call
        .events
        .send(AdapterEvent::Ended {
            connection_id: fixture.call.connection_id.clone(),
            reason: EndReason::Normal,
        })
        .await
        .expect("adapter events open");
    fixture.script.wait_for(Step::PlaybackCancelled).await;
    assert_eq!(fixture.outcome().await, (AiTerminalOutcome::Ended, 0));
    tokio::time::sleep(SETTLE).await;
    assert_eq!(fixture.hang_ups(), 0);
}

#[tokio::test]
async fn detaching_the_agent_during_the_goodbye_leaves_the_call_up() {
    let mut fixture = Fixture::attach(
        goodbye(),
        Setup {
            playback_held: true,
            ..Setup::default()
        },
    )
    .await;
    fixture.hear_frame().await;
    fixture
        .call
        .orch
        .detach(AttachmentRef::Ai(fixture.attachment.clone()))
        .await
        .expect("detach");
    fixture.script.wait_for(Step::PlaybackCancelled).await;
    assert_eq!(fixture.outcome().await, (AiTerminalOutcome::Cancelled, 0));
    tokio::time::sleep(SETTLE).await;
    assert_eq!(fixture.hang_ups(), 0);
    assert!(fixture
        .call
        .orch
        .connection_transport(&fixture.call.connection_id)
        .is_ok());
}

/// A second caller in the same Session, accepted through the same adapter.
async fn second_caller(call: &AcceptedCall) -> ConnectionId {
    let id = ConnectionId::new();
    let participant = ParticipantId::new();
    call.events
        .send(AdapterEvent::InboundConnection {
            connection: Connection {
                id: id.clone(),
                session_id: call.session_id.clone(),
                participant_id: participant.clone(),
                transport: Transport::Sip,
                direction: Direction::Inbound,
                state: ConnectionState::Connecting,
                capabilities: CapabilityDescriptor::default(),
                negotiated_codecs: NegotiatedCodecs::default(),
                streams: vec![],
                messaging_enabled: false,
                transport_handle: TransportHandle(Arc::new(())),
                opened_at: chrono::Utc::now(),
                closed_at: None,
            },
        })
        .await
        .expect("adapter events open");
    tokio::time::timeout(DEADLINE, async {
        while call
            .orch
            .route_inbound_connection(
                id.clone(),
                InboundAction::Accept {
                    session_id: call.session_id.clone(),
                    participant_id: participant.clone(),
                },
            )
            .await
            .is_err()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("second caller routed");
    id
}

#[tokio::test]
async fn only_the_agents_own_call_is_hung_up() {
    let call = accepted_inbound_call(None).await;
    let other = second_caller(&call).await;
    let mut fixture = Fixture::attach_to(call, goodbye(), Setup::default()).await;
    for _ in 0..FRAMES {
        fixture.hear_frame().await;
    }
    fixture.hung_up().await;
    assert_eq!(fixture.outcome().await, (AiTerminalOutcome::Ended, 0));
    assert!(fixture.ends_of(&other).is_empty());
    assert!(fixture.call.orch.connection_transport(&other).is_ok());
    let session = fixture
        .call
        .orch
        .session(&fixture.call.session_id)
        .expect("session kept");
    assert_ne!(session.read().unwrap().state, SessionState::Ended);
}
