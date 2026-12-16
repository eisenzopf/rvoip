//! Caller speech interrupts the reply of an `attach_ai` attachment: playback
//! stops, `Event::BargeInDetected` is emitted once, and no transcript is lost.

use async_trait::async_trait;
use bytes::Bytes;
use rvoip_core::adapter::{AdapterEvent, EndReason};
use rvoip_core::commands::{AiAttachOptions, AttachmentRef};
use rvoip_core::error::{Result as RvResult, RvoipError};
use rvoip_core::events::{AiTerminalFailure, AiTerminalOutcome, Event};
use rvoip_core::harness::{
    AsrConfig, AsrProvider, AsrResult, AsrStream, DialogAction, DialogContext, DialogProvider,
    DialogSession, TtsAudioFormat, TtsPlayback, TtsProvider, TtsRequest,
};
use rvoip_core::ids::{AiAttachmentId, ConnectionId, StreamId};
use rvoip_core::stream::{MediaFrame, StreamKind};
use rvoip_testkit::{accepted_inbound_call, AcceptedCall};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, Semaphore};

const DEADLINE: Duration = Duration::from_secs(5);
/// Room for something that must not happen to happen.
const SETTLE: Duration = Duration::from_millis(60);

/// What the providers saw, in order.
#[derive(Clone, Debug, PartialEq)]
enum Step {
    TurnStarted(String),
    TurnFinished,
    Synthesize,
    Playing,
    PlaybackCancelled,
    PlaybackCompleted,
}

/// ASR, dialog and TTS for one attachment, driven by the test. Each gate
/// starts open and holds its stage while `close`d.
struct Script {
    steps: Mutex<Vec<Step>>,
    results: tokio::sync::Mutex<mpsc::UnboundedReceiver<AsrResult>>,
    /// `AsrStream::next` futures dropped before they returned. A provider may
    /// lose speech that way: `next` is not documented as cancel safe.
    abandoned_waits: AtomicUsize,
    push_fails: AtomicBool,
    turn_gate: Semaphore,
    synthesis_gate: Semaphore,
    /// Held after the first frame of every reply.
    playback_gate: Semaphore,
}

const OPEN: usize = 1_000;

fn close(gate: &Semaphore) {
    gate.forget_permits(OPEN);
}

async fn pass(gate: &Semaphore) {
    gate.acquire().await.expect("gate").forget();
}

impl Script {
    fn step(&self, step: Step) {
        self.steps.lock().unwrap().push(step);
    }
    fn steps(&self) -> Vec<Step> {
        self.steps.lock().unwrap().clone()
    }
    async fn wait_for(&self, step: Step, count: usize) {
        tokio::time::timeout(DEADLINE, async {
            while self.steps().iter().filter(|seen| **seen == step).count() < count {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "timed out waiting for {count} x {step:?}: {:?}",
                self.steps()
            )
        });
    }
}

struct Providers(Arc<Script>);

#[async_trait]
impl AsrProvider for Providers {
    async fn open_stream(&self, _: ConnectionId, _: AsrConfig) -> RvResult<Box<dyn AsrStream>> {
        Ok(Box::new(Providers(self.0.clone())))
    }
}

struct Wait<'a>(Option<&'a Script>);

impl Drop for Wait<'_> {
    fn drop(&mut self) {
        if let Some(script) = self.0 {
            script.abandoned_waits.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[async_trait]
impl AsrStream for Providers {
    async fn push(&self, _: MediaFrame) -> RvResult<()> {
        if self.0.push_fails.load(Ordering::SeqCst) {
            return Err(RvoipError::InvalidState("ASR failure"));
        }
        Ok(())
    }
    async fn next(&self) -> Option<AsrResult> {
        let mut wait = Wait(Some(&*self.0));
        let result = self.0.results.lock().await.recv().await;
        wait.0 = None;
        result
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
    async fn turn(&mut self, transcript: &AsrResult) -> RvResult<DialogAction> {
        self.0.step(Step::TurnStarted(transcript.text.clone()));
        pass(&self.0.turn_gate).await;
        self.0.step(Step::TurnFinished);
        Ok(DialogAction::Say {
            text: "reply".into(),
            voice: None,
        })
    }
}

#[async_trait]
impl TtsProvider for Providers {
    async fn synthesize(&self, _: TtsRequest) -> RvResult<Box<dyn TtsPlayback>> {
        self.0.step(Step::Synthesize);
        pass(&self.0.synthesis_gate).await;
        Ok(Box::new(Playback {
            script: self.0.clone(),
            frames: AtomicUsize::new(0),
        }))
    }
}

/// Two 20 ms PCM frames.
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
        match self.frames.fetch_add(1, Ordering::SeqCst) {
            0 => self.script.step(Step::Playing),
            1 => pass(&self.script.playback_gate).await,
            _ => {
                self.script.step(Step::PlaybackCompleted);
                return None;
            }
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

struct Fixture {
    call: AcceptedCall,
    script: Arc<Script>,
    events: broadcast::Receiver<Event>,
    /// Dropping it ends the ASR stream.
    speech: Option<mpsc::UnboundedSender<AsrResult>>,
    spoken: mpsc::Receiver<MediaFrame>,
    attachment: AiAttachmentId,
}

impl Fixture {
    async fn attach() -> Self {
        let call = accepted_inbound_call(None).await;
        let (speech, results) = mpsc::unbounded_channel();
        let script = Arc::new(Script {
            steps: Mutex::default(),
            results: tokio::sync::Mutex::new(results),
            abandoned_waits: AtomicUsize::new(0),
            push_fails: AtomicBool::new(false),
            turn_gate: Semaphore::new(OPEN),
            synthesis_gate: Semaphore::new(OPEN),
            playback_gate: Semaphore::new(OPEN),
        });
        let providers = Arc::new(Providers(script.clone()));
        call.orch.register_asr_provider("ai", providers.clone());
        call.orch.register_dialog_provider("ai", providers.clone());
        call.orch.register_tts_provider("ai", providers);
        let spoken = call.stream.take_outbound().expect("outbound audio");
        let events = call.orch.subscribe_events();
        let attachment = call
            .orch
            .attach_ai(call.connection_id.clone(), AiAttachOptions::new("ai"))
            .await
            .expect("attach AI");
        Self {
            call,
            script,
            events,
            speech: Some(speech),
            spoken,
            attachment,
        }
    }

    /// Attached, with the caller hearing a reply to "first" that does not end.
    async fn replying() -> Self {
        let mut fixture = Self::attach().await;
        close(&fixture.script.playback_gate);
        fixture.say("first", true);
        fixture.hear_frame().await;
        fixture
    }

    fn say(&self, text: &str, is_final: bool) {
        self.speech
            .as_ref()
            .expect("ASR stream open")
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
            .expect("timed out waiting for reply audio")
            .expect("outbound open");
    }

    /// Barge-ins reported since the last call. Checks whom they name.
    fn barge_ins(&mut self) -> usize {
        let mut count = 0;
        while let Ok(event) = self.events.try_recv() {
            if let Event::BargeInDetected {
                connection_id,
                ai_attachment_id,
                ..
            } = event
            {
                assert_eq!(connection_id, self.call.connection_id);
                assert_eq!(ai_attachment_id, self.attachment);
                count += 1;
            }
        }
        count
    }

    /// The attachment's outcome, and the barge-ins reported before it.
    async fn outcome(&mut self) -> (AiTerminalOutcome, usize) {
        tokio::time::timeout(DEADLINE, async {
            let mut barge_ins = 0;
            loop {
                match self.events.recv().await.expect("event channel open") {
                    Event::BargeInDetected { .. } => barge_ins += 1,
                    Event::AiTerminated { outcome, .. } => return (outcome, barge_ins),
                    _ => {}
                }
            }
        })
        .await
        .expect("timed out waiting for the attachment to end")
    }

    /// Caller audio until the attachment is gone, as on a live call: it is
    /// what the ASR stream is pushed, and the media graph notices a closed tap
    /// when it next has a frame for it.
    fn caller_audio(&self) -> tokio::task::JoinHandle<()> {
        let stream = self.call.stream.clone();
        tokio::spawn(async move {
            while stream
                .push_inbound(stream.frame(vec![0xff; 160], 0))
                .await
                .is_ok()
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
    }

    fn abandoned_waits(&self) -> usize {
        self.script.abandoned_waits.load(Ordering::SeqCst)
    }
}

fn turn(text: &str) -> Step {
    Step::TurnStarted(text.into())
}

/// The steps of a reply to `text` that started playing.
fn reply_to(text: &str) -> Vec<Step> {
    vec![
        turn(text),
        Step::TurnFinished,
        Step::Synthesize,
        Step::Playing,
    ]
}

#[tokio::test]
async fn a_partial_result_stops_playback_and_the_final_one_gets_its_turn() {
    let mut fixture = Fixture::replying().await;

    fixture.say("sec", false);
    fixture.script.wait_for(Step::PlaybackCancelled, 1).await;
    // The caller keeps talking: still one interruption, and no turn yet.
    fixture.say("secon", false);
    tokio::time::sleep(SETTLE).await;
    assert_eq!(fixture.barge_ins(), 1);
    let mut expected = reply_to("first");
    expected.push(Step::PlaybackCancelled);
    assert_eq!(fixture.script.steps(), expected);
    assert!(fixture.spoken.try_recv().is_err(), "the reply went on");

    fixture.say("second", true);
    fixture.hear_frame().await;
    tokio::time::sleep(SETTLE).await;
    expected.extend(reply_to("second"));
    assert_eq!(fixture.script.steps(), expected);
    assert_eq!(fixture.barge_ins(), 0);
    assert_eq!(fixture.abandoned_waits(), 0);
}

#[tokio::test]
async fn a_final_result_stops_playback_and_gets_its_turn_once() {
    let mut fixture = Fixture::replying().await;

    fixture.say("second", true);
    fixture.script.wait_for(Step::PlaybackCancelled, 1).await;
    fixture.hear_frame().await;
    fixture.say("third", true);
    fixture.hear_frame().await;
    tokio::time::sleep(SETTLE).await;

    let mut expected = reply_to("first");
    for text in ["second", "third"] {
        expected.push(Step::PlaybackCancelled);
        expected.extend(reply_to(text));
    }
    assert_eq!(fixture.script.steps(), expected);
    assert_eq!(fixture.barge_ins(), 2, "one per interrupted reply");
    assert_eq!(fixture.abandoned_waits(), 0);
}

/// Nothing is playing yet, so the reply is dropped without a barge-in.
#[tokio::test]
async fn speech_during_synthesis_drops_the_reply_without_a_barge_in() {
    for is_final in [false, true] {
        let mut fixture = Fixture::attach().await;
        close(&fixture.script.synthesis_gate);
        fixture.say("first", true);
        fixture.script.wait_for(Step::Synthesize, 1).await;

        fixture.say("second", is_final);
        if !is_final {
            fixture.say("second", true);
        }
        fixture.script.wait_for(Step::Synthesize, 2).await;
        fixture.script.synthesis_gate.add_permits(OPEN);
        fixture.script.wait_for(Step::PlaybackCompleted, 1).await;
        tokio::time::sleep(SETTLE).await;
        assert_eq!(
            fixture.script.steps(),
            [
                turn("first"),
                Step::TurnFinished,
                Step::Synthesize,
                turn("second"),
                Step::TurnFinished,
                Step::Synthesize,
                Step::Playing,
                Step::PlaybackCompleted,
            ]
        );
        assert_eq!(fixture.barge_ins(), 0);
        assert_eq!(fixture.abandoned_waits(), 0);
    }
}

#[tokio::test]
async fn speech_during_a_turn_waits_for_it_and_replaces_its_reply() {
    let mut fixture = Fixture::attach().await;
    close(&fixture.script.turn_gate);
    fixture.say("first", true);
    fixture.script.wait_for(turn("first"), 1).await;
    fixture.say("second", true);
    tokio::time::sleep(SETTLE).await;
    assert_eq!(fixture.script.steps(), [turn("first")]);

    fixture.script.turn_gate.add_permits(OPEN);
    fixture.script.wait_for(Step::PlaybackCompleted, 1).await;
    tokio::time::sleep(SETTLE).await;
    let mut expected = vec![turn("first"), Step::TurnFinished];
    expected.extend(reply_to("second"));
    expected.push(Step::PlaybackCompleted);
    assert_eq!(fixture.script.steps(), expected);
    assert_eq!(fixture.barge_ins(), 0);
}

#[tokio::test]
async fn speech_after_a_finished_reply_is_not_a_barge_in() {
    let mut fixture = Fixture::attach().await;
    for (count, text) in [(1, "first"), (2, "second")] {
        fixture.say(text, true);
        fixture
            .script
            .wait_for(Step::PlaybackCompleted, count)
            .await;
        tokio::time::sleep(SETTLE).await;
    }
    assert!(!fixture.script.steps().contains(&Step::PlaybackCancelled));
    assert_eq!(fixture.barge_ins(), 0);
    assert_eq!(fixture.abandoned_waits(), 0);
}

/// Where a result finds the attachment busy with the reply to "first".
#[derive(Clone, Copy, Debug, PartialEq)]
enum Stage {
    Turn,
    Synthesis,
    Playback,
}

const STAGES: [Stage; 3] = [Stage::Turn, Stage::Synthesis, Stage::Playback];

impl Fixture {
    /// Attached and held at `stage` until its gate opens.
    async fn held_at(stage: Stage) -> Self {
        let fixture = Self::attach().await;
        close(fixture.gate(stage));
        fixture.say("first", true);
        let reached = match stage {
            Stage::Turn => turn("first"),
            Stage::Synthesis => Step::Synthesize,
            Stage::Playback => Step::Playing,
        };
        fixture.script.wait_for(reached, 1).await;
        fixture
    }

    fn gate(&self, stage: Stage) -> &Semaphore {
        match stage {
            Stage::Turn => &self.script.turn_gate,
            Stage::Synthesis => &self.script.synthesis_gate,
            Stage::Playback => &self.script.playback_gate,
        }
    }
}

/// Some providers report silence as results without text.
#[tokio::test]
async fn an_empty_result_leaves_the_reply_alone() {
    for stage in STAGES {
        for (text, is_final) in [("", false), (" \n", false), ("", true), (" \n", true)] {
            let mut fixture = Fixture::held_at(stage).await;
            fixture.say(text, is_final);
            tokio::time::sleep(SETTLE).await;
            fixture.gate(stage).add_permits(OPEN);

            let mut expected = reply_to("first");
            expected.push(Step::PlaybackCompleted);
            if is_final {
                // Its turn comes after the reply, as it did before.
                expected.extend(reply_to(text));
                expected.push(Step::PlaybackCompleted);
            }
            let replies = 1 + usize::from(is_final);
            fixture
                .script
                .wait_for(Step::PlaybackCompleted, replies)
                .await;
            tokio::time::sleep(SETTLE).await;
            assert_eq!(fixture.script.steps(), expected, "{stage:?} {is_final}");
            assert_eq!(fixture.barge_ins(), 0);
            assert_eq!(fixture.abandoned_waits(), 0);
        }
    }
}

#[tokio::test]
async fn speech_after_empty_results_interrupts_once_with_every_turn_in_order() {
    for stage in STAGES {
        let mut fixture = Fixture::held_at(stage).await;
        fixture.say("", true);
        fixture.say("", false);
        fixture.say(" ", true);
        tokio::time::sleep(SETTLE).await;
        fixture.say("second", true);
        if stage == Stage::Playback {
            fixture.script.wait_for(Step::PlaybackCancelled, 1).await;
        } else {
            tokio::time::sleep(SETTLE).await;
        }
        fixture.gate(stage).add_permits(OPEN);
        fixture.script.wait_for(Step::PlaybackCompleted, 1).await;
        tokio::time::sleep(SETTLE).await;

        let mut expected = match stage {
            Stage::Turn => reply_to("first")[..2].to_vec(),
            Stage::Synthesis => reply_to("first")[..3].to_vec(),
            Stage::Playback => [reply_to("first"), vec![Step::PlaybackCancelled]].concat(),
        };
        // Replies to the empty results are dropped: the caller has spoken.
        for text in ["", " "] {
            expected.extend([turn(text), Step::TurnFinished]);
        }
        expected.extend(reply_to("second"));
        expected.push(Step::PlaybackCompleted);
        assert_eq!(fixture.script.steps(), expected, "{stage:?}");
        assert_eq!(
            fixture.barge_ins(),
            usize::from(stage == Stage::Playback),
            "{stage:?}"
        );
        assert_eq!(fixture.abandoned_waits(), 0);
    }
}

/// The reply being prepared or played is heard in full, then the attachment
/// ends.
#[tokio::test]
async fn the_end_of_the_asr_stream_does_not_cut_off_the_reply() {
    for during_synthesis in [false, true] {
        let mut fixture = Fixture::attach().await;
        let script = fixture.script.clone();
        let (held, reached) = if during_synthesis {
            (&script.synthesis_gate, Step::Synthesize)
        } else {
            (&script.playback_gate, Step::Playing)
        };
        close(held);
        let audio = fixture.caller_audio();
        fixture.say("first", true);
        script.wait_for(reached, 1).await;
        fixture.speech = None;
        tokio::time::sleep(SETTLE).await;
        assert_eq!(fixture.call.orch.ai_attachment_count(), 1);

        held.add_permits(OPEN);
        assert_eq!(fixture.outcome().await, (AiTerminalOutcome::Ended, 0));
        fixture.hear_frame().await;
        fixture.hear_frame().await;
        let mut expected = reply_to("first");
        expected.push(Step::PlaybackCompleted);
        assert_eq!(script.steps(), expected);
        audio.abort();
    }
}

#[tokio::test]
async fn an_asr_error_during_playback_ends_the_attachment_at_once() {
    let mut fixture = Fixture::replying().await;
    fixture.script.push_fails.store(true, Ordering::SeqCst);
    let audio = fixture.caller_audio();
    assert_eq!(
        fixture.outcome().await,
        (AiTerminalOutcome::Failed(AiTerminalFailure::Provider), 0)
    );
    let mut expected = reply_to("first");
    expected.push(Step::PlaybackCancelled);
    assert_eq!(fixture.script.steps(), expected);
    audio.abort();
}

#[tokio::test]
async fn teardown_stops_playback_promptly() {
    for how in ["detach", "connection end", "drain"] {
        let mut fixture = Fixture::replying().await;
        let orch = fixture.call.orch.clone();
        // Well inside the provider teardown budget, which would hide a
        // playback that ignores the stop.
        tokio::time::timeout(Duration::from_secs(1), async {
            match how {
                "detach" => orch
                    .detach(AttachmentRef::Ai(fixture.attachment.clone()))
                    .await
                    .unwrap(),
                "drain" => {
                    orch.drain_ai_attachments().await;
                }
                _ => fixture
                    .call
                    .events
                    .send(AdapterEvent::Ended {
                        connection_id: fixture.call.connection_id.clone(),
                        reason: EndReason::Normal,
                    })
                    .await
                    .unwrap(),
            }
            fixture.script.wait_for(Step::PlaybackCancelled, 1).await;
            let outcome = match how {
                "detach" => AiTerminalOutcome::Cancelled,
                _ => AiTerminalOutcome::Ended,
            };
            assert_eq!(fixture.outcome().await, (outcome, 0));
        })
        .await
        .unwrap_or_else(|_| panic!("{how} did not stop playback promptly"));
    }
}
