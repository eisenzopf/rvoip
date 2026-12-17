//! Tools an `attach_ai` agent asks for: each call gets one result, within its
//! limits, whatever the caller, the tool or the application does meanwhile.

use async_trait::async_trait;
use bytes::Bytes;
use metrics::{Counter, Gauge, Histogram, Key, KeyName, Metadata, SharedString, Unit};
use rvoip_core::adapter::{AdapterEvent, EndReason};
use rvoip_core::commands::{AiAttachOptions, AttachmentRef};
use rvoip_core::error::Result as RvResult;
use rvoip_core::events::{AiTerminalFailure, AiTerminalOutcome, Event};
use rvoip_core::harness::{
    AsrConfig, AsrProvider, AsrResult, AsrStream, DialogAction, DialogContext, DialogInput,
    DialogInputKind, DialogProvider, DialogSession, InterruptedReply, Speech, ToolCall,
    ToolContext, ToolExecutor, ToolFailure, ToolOutcome, ToolOutcomeKind, ToolResult,
    TtsAudioFormat, TtsPlayback, TtsProvider, TtsRequest, MAX_TOOL_CALLS, MAX_TOOL_PAYLOAD_BYTES,
    MAX_TOOL_ROUNDS,
};
use rvoip_core::ids::{AiAttachmentId, ConnectionId, StreamId};
use rvoip_core::stream::{MediaFrame, StreamKind};
use rvoip_testkit::{accepted_inbound_call, AcceptedCall};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, Notify};

const DEADLINE: Duration = Duration::from_secs(5);
/// Room for something that must not happen to happen.
const SETTLE: Duration = Duration::from_millis(60);

async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(DEADLINE, async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

/// What the session was told.
#[derive(Clone, Debug, PartialEq)]
enum Heard {
    Turn(String),
    Key,
    Results(Vec<ToolResult>),
    Interrupted(InterruptedReply),
    Closed(AiTerminalOutcome),
}

/// One agent, for one call. It answers each turn and each set of results with
/// the next action of its script, then listens.
#[derive(Default)]
struct Agent {
    script: Mutex<VecDeque<DialogAction>>,
    /// Ask for a tool again whenever results arrive.
    relentless: AtomicBool,
    heard: Mutex<Vec<Heard>>,
}

impl Agent {
    fn next(&self, heard: Heard) -> DialogAction {
        self.heard.lock().unwrap().push(heard);
        let next = self.script.lock().unwrap().pop_front();
        next.unwrap_or(DialogAction::Listen)
    }
    fn heard(&self) -> Vec<Heard> {
        self.heard.lock().unwrap().clone()
    }
    fn results(&self) -> Vec<Vec<ToolResult>> {
        self.heard()
            .into_iter()
            .filter_map(|heard| match heard {
                Heard::Results(results) => Some(results),
                _ => None,
            })
            .collect()
    }
}

struct Opens(Arc<Agent>);
struct Session(Arc<Agent>);

#[async_trait]
impl DialogProvider for Opens {
    async fn open(&self, _: DialogContext) -> RvResult<Box<dyn DialogSession>> {
        Ok(Box::new(Session(self.0.clone())))
    }
    fn supports_input(&self, _: DialogInputKind) -> bool {
        true
    }
}

#[async_trait]
impl DialogSession for Session {
    async fn turn(&mut self, transcript: &AsrResult) -> RvResult<DialogAction> {
        Ok(self.0.next(Heard::Turn(transcript.text.clone())))
    }
    async fn on_input(&mut self, _: &DialogInput) -> RvResult<DialogAction> {
        Ok(self.0.next(Heard::Key))
    }
    async fn on_tool_results(&mut self, results: Vec<ToolResult>) -> RvResult<DialogAction> {
        let next = self.0.next(Heard::Results(results));
        if self.0.relentless.load(Ordering::SeqCst) {
            return Ok(ask([call("again", "echo")]));
        }
        Ok(next)
    }
    fn reply_interrupted(&mut self, reply: InterruptedReply) {
        self.0.next(Heard::Interrupted(reply));
    }
    async fn close(&mut self, outcome: AiTerminalOutcome) {
        self.0.next(Heard::Closed(outcome));
    }
}

fn call(id: &str, name: &str) -> ToolCall {
    ToolCall::new(id, name, json!({ "for": id }))
}

fn ask(calls: impl IntoIterator<Item = ToolCall>) -> DialogAction {
    DialogAction::CallTools {
        calls: calls.into_iter().collect(),
        say: None,
    }
}

fn say(text: &str) -> DialogAction {
    DialogAction::Say {
        text: text.into(),
        voice: None,
    }
}

/// Tools by name: `echo` returns its arguments, `wait` returns once released,
/// and so on.
#[derive(Default)]
struct Tools {
    started: Mutex<Vec<String>>,
    contexts: Mutex<Vec<ToolContext>>,
    release: Notify,
    running: AtomicUsize,
    most_running: AtomicUsize,
}

impl Tools {
    fn started(&self) -> usize {
        self.started.lock().unwrap().len()
    }
}

/// A tool future, until it returns or is dropped.
struct Running<'a>(&'a Tools);
impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.running.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl ToolExecutor for Tools {
    async fn call(&self, context: &ToolContext, call: &ToolCall) -> ToolOutcome {
        let running = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_running.fetch_max(running, Ordering::SeqCst);
        let _running = Running(self);
        self.contexts.lock().unwrap().push(context.clone());
        self.started.lock().unwrap().push(call.id.clone());
        match call.name.as_str() {
            "echo" => ToolOutcome::Completed(call.arguments.clone()),
            "wait" => {
                self.release.notified().await;
                ToolOutcome::Completed("released".into())
            }
            "hang" => std::future::pending().await,
            "block" => {
                std::thread::sleep(Duration::from_millis(300));
                ToolOutcome::Completed("too late".into())
            }
            "fail" => ToolOutcome::failed("no such order"),
            "panic" => panic!("scripted tool panic"),
            "flood" => ToolOutcome::Completed("x".repeat(MAX_TOOL_PAYLOAD_BYTES).into()),
            other => panic!("unexpected tool {other}"),
        }
    }
}

/// ASR and TTS for the call. A reply is one frame and then silence, until it
/// is interrupted or `finish` is set.
#[derive(Clone)]
struct Voice {
    results: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<AsrResult>>>,
    spoken: Arc<Mutex<Vec<String>>>,
    playing: Arc<AtomicUsize>,
    finish: Arc<AtomicBool>,
}

#[async_trait]
impl AsrProvider for Voice {
    async fn open_stream(&self, _: ConnectionId, _: AsrConfig) -> RvResult<Box<dyn AsrStream>> {
        Ok(Box::new(self.clone()))
    }
}

#[async_trait]
impl AsrStream for Voice {
    async fn push(&self, _: MediaFrame) -> RvResult<()> {
        Ok(())
    }
    async fn next(&self) -> Option<AsrResult> {
        self.results.lock().await.recv().await
    }
    async fn close(&self) -> RvResult<()> {
        Ok(())
    }
}

#[async_trait]
impl TtsProvider for Voice {
    async fn synthesize(&self, request: TtsRequest) -> RvResult<Box<dyn TtsPlayback>> {
        self.spoken.lock().unwrap().push(request.text);
        Ok(Box::new(Playback {
            voice: self.clone(),
            sent: AtomicBool::new(false),
        }))
    }
}

struct Playback {
    voice: Voice,
    sent: AtomicBool,
}

#[async_trait]
impl TtsPlayback for Playback {
    fn audio_format(&self) -> TtsAudioFormat {
        TtsAudioFormat::PcmS16Le {
            sample_rate_hz: 8_000,
        }
    }
    async fn next_frame(&self) -> Option<MediaFrame> {
        if self.sent.swap(true, Ordering::SeqCst) {
            self.voice.playing.fetch_add(1, Ordering::SeqCst);
            while !self.voice.finish.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            return None;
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
        Ok(())
    }
}

struct Fixture {
    call: AcceptedCall,
    agent: Arc<Agent>,
    tools: Arc<Tools>,
    voice: Voice,
    speech: mpsc::UnboundedSender<AsrResult>,
    events: broadcast::Receiver<Event>,
    attachment: AiAttachmentId,
}

impl Fixture {
    async fn new(script: impl IntoIterator<Item = DialogAction>) -> Self {
        Self::with(script, false, |options| options).await
    }

    async fn with(
        script: impl IntoIterator<Item = DialogAction>,
        content: bool,
        configure: impl FnOnce(AiAttachOptions) -> AiAttachOptions,
    ) -> Self {
        let call = accepted_inbound_call(None).await;
        let (speech, results) = mpsc::unbounded_channel();
        let voice = Voice {
            results: Arc::new(tokio::sync::Mutex::new(results)),
            spoken: Arc::default(),
            playing: Arc::default(),
            finish: Arc::default(),
        };
        let agent = Arc::new(Agent {
            script: Mutex::new(script.into_iter().collect()),
            ..Agent::default()
        });
        let tools = Arc::new(Tools::default());
        call.orch.set_ai_activity_content(content);
        call.orch
            .register_asr_provider("agent", Arc::new(voice.clone()));
        call.orch
            .register_tts_provider("agent", Arc::new(voice.clone()));
        call.orch
            .register_dialog_provider("agent", Arc::new(Opens(agent.clone())));
        let events = call.orch.subscribe_events();
        let options = configure(AiAttachOptions::new("agent").with_tools(tools.clone()));
        let attachment = call
            .orch
            .attach_ai(call.connection_id.clone(), options)
            .await
            .expect("attach");
        Self {
            call,
            agent,
            tools,
            voice,
            speech,
            events,
            attachment,
        }
    }

    fn say(&self, text: &str) {
        let _ = self.speech.send(AsrResult {
            stream_id: StreamId::new(),
            speaker: None,
            text: text.into(),
            confidence: 1.0,
            is_final: true,
        });
    }

    fn spoken(&self) -> Vec<String> {
        self.voice.spoken.lock().unwrap().clone()
    }

    async fn tools_started(&self, count: usize) {
        wait_until("tools to start", || self.tools.started() == count).await;
    }

    async fn heard(&self, count: usize) -> Vec<Heard> {
        wait_until("the session to be told", || {
            self.agent.heard().len() >= count
        })
        .await;
        self.agent.heard()
    }

    async fn first_results(&self) -> Vec<ToolResult> {
        wait_until("tool results", || !self.agent.results().is_empty()).await;
        self.agent.results().remove(0)
    }

    async fn detach(&self) {
        let attachment = AttachmentRef::Ai(self.attachment.clone());
        self.call.orch.detach(attachment).await.expect("detach");
    }

    /// Every event up to the end of the attachment.
    async fn events_to_the_end(&mut self) -> Vec<Event> {
        let mut seen = Vec::new();
        loop {
            let event = tokio::time::timeout(DEADLINE, self.events.recv())
                .await
                .expect("the attachment ends")
                .expect("event channel open");
            let ended = matches!(event, Event::AiTerminated { .. });
            seen.push(event);
            if ended {
                return seen;
            }
        }
    }
}

fn outcomes(results: &[ToolResult]) -> Vec<(&str, ToolOutcomeKind)> {
    results
        .iter()
        .map(|result| (result.call_id.as_str(), result.outcome.kind()))
        .collect()
}

/// Outcomes by call ID, as the events report them.
fn completed(events: &[Event]) -> Vec<(String, ToolOutcomeKind)> {
    let mut completed: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::AiToolCompleted {
                call_id, outcome, ..
            } => Some((call_id.clone().expect("call ID"), *outcome)),
            _ => None,
        })
        .collect();
    completed.sort_by(|a, b| a.0.cmp(&b.0));
    completed
}

#[tokio::test]
async fn several_tools_run_at_once_and_each_gets_one_result_in_order() {
    let mut fixture = Fixture::new([
        ask([
            call("a", "wait"),
            call("b", "echo"),
            call("c", "fail"),
            call("d", "panic"),
        ]),
        say("all done"),
    ])
    .await;
    fixture.say("go");
    fixture.tools_started(4).await;
    tokio::time::sleep(SETTLE).await;
    assert!(fixture.agent.results().is_empty(), "one is still running");
    fixture.tools.release.notify_one();

    let results = fixture.first_results().await;
    assert_eq!(
        results,
        [
            ToolResult::new("a", "wait", ToolOutcome::Completed("released".into())),
            ToolResult::new("b", "echo", ToolOutcome::Completed(json!({ "for": "b" }))),
            ToolResult::new("c", "fail", ToolOutcome::failed("no such order")),
            ToolResult::new("d", "panic", ToolFailure::Panicked.into()),
        ]
    );
    wait_until("the reply", || fixture.spoken() == ["all done"]).await;

    let context = fixture.tools.contexts.lock().unwrap()[0].clone();
    let orch = &fixture.call.orch;
    assert_eq!(context.connection_id, fixture.call.connection_id);
    assert_eq!(context.attachment_id.as_ref(), Some(&fixture.attachment));
    assert_eq!(context.session_id.as_ref(), Some(&fixture.call.session_id));
    assert_eq!(
        context.conversation_id.as_ref(),
        Some(&fixture.call.conversation_id)
    );
    assert!(context.agent.is_some());
    assert_eq!(
        context.agent,
        orch.ai_attachment_participant(&fixture.attachment)
    );

    fixture.detach().await;
    let events = fixture.events_to_the_end().await;
    assert_eq!(completed(&events).len(), 4, "one event for each");
    assert_eq!(fixture.agent.results().len(), 1);
}

/// `ToolExecutor::call` written without `async`, which panics before there is
/// a future to poll.
struct PanicsDirectly;

impl ToolExecutor for PanicsDirectly {
    fn call<'a, 'b, 'c, 'd>(
        &'a self,
        _: &'b ToolContext,
        _: &'c ToolCall,
    ) -> Pin<Box<dyn Future<Output = ToolOutcome> + Send + 'd>>
    where
        'a: 'd,
        'b: 'd,
        'c: 'd,
        Self: 'd,
    {
        panic!("scripted panic before the future")
    }
}

#[tokio::test]
async fn an_executor_that_panics_directly_fails_the_call_at_once() {
    let fixture = Fixture::with([ask([call("a", "echo")])], false, |options| {
        // Far beyond what the test waits for.
        options
            .with_tools(Arc::new(PanicsDirectly))
            .with_tool_timeout(Duration::from_secs(600))
    })
    .await;
    fixture.say("go");
    let failed = ToolOutcomeKind::Failed(ToolFailure::Panicked);
    assert_eq!(outcomes(&fixture.first_results().await), [("a", failed)]);
}

#[tokio::test]
async fn a_tool_that_runs_out_of_time_is_dropped_and_the_others_keep_their_results() {
    let fixture = Fixture::with(
        [ask([call("a", "hang"), call("b", "echo")])],
        false,
        |options| options.with_tool_timeout(Duration::from_millis(80)),
    )
    .await;
    fixture.say("go");
    let results = fixture.first_results().await;
    assert_eq!(
        outcomes(&results),
        [
            ("a", ToolOutcomeKind::TimedOut),
            ("b", ToolOutcomeKind::Completed)
        ]
    );
    wait_until("the tool to be dropped", || {
        fixture.tools.running.load(Ordering::SeqCst) == 0
    })
    .await;
    // The agent carries on.
    fixture.say("next");
    assert_eq!(
        fixture.heard(3).await.last(),
        Some(&Heard::Turn("next".into()))
    );
}

/// Counts late tool results, the only metric these tests look at.
struct LateResults(Arc<AtomicU64>);

impl metrics::Recorder for LateResults {
    fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
    fn register_counter(&self, key: &Key, _: &Metadata<'_>) -> Counter {
        if key.name() == "rvoip_ai_tool_late_results_total" {
            Counter::from_arc(self.0.clone())
        } else {
            Counter::noop()
        }
    }
    fn register_gauge(&self, _: &Key, _: &Metadata<'_>) -> Gauge {
        Gauge::noop()
    }
    fn register_histogram(&self, _: &Key, _: &Metadata<'_>) -> Histogram {
        Histogram::noop()
    }
}

/// A tool that blocks its thread cannot be dropped, so it does return, late.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_result_is_counted_and_discarded() {
    let late = Arc::new(AtomicU64::new(0));
    metrics::set_global_recorder(LateResults(late.clone()))
        .unwrap_or_else(|_| panic!("another test installed a recorder"));
    let mut fixture = Fixture::with([ask([call("a", "block")])], false, |options| {
        options.with_tool_timeout(Duration::from_millis(50))
    })
    .await;
    fixture.say("go");
    let results = fixture.first_results().await;
    assert_eq!(outcomes(&results), [("a", ToolOutcomeKind::TimedOut)]);
    wait_until("the tool to return", || {
        fixture.tools.running.load(Ordering::SeqCst) == 0
    })
    .await;
    wait_until("the late result", || late.load(Ordering::SeqCst) == 1).await;
    fixture.detach().await;
    assert_eq!(fixture.agent.results().len(), 1);
    let events = fixture.events_to_the_end().await;
    assert_eq!(
        completed(&events),
        [("a".to_string(), ToolOutcomeKind::TimedOut)]
    );
}

#[tokio::test]
async fn without_an_executor_each_call_fails_and_the_agent_goes_on() {
    let fixture = Fixture::with(
        [ask([call("a", "echo"), call("b", "echo")]), say("sorry")],
        false,
        |mut options| {
            options.tools = None;
            options
        },
    )
    .await;
    fixture.say("go");
    let failed = ToolOutcomeKind::Failed(ToolFailure::NoExecutor);
    let results = fixture.first_results().await;
    assert_eq!(outcomes(&results), [("a", failed), ("b", failed)]);
    wait_until("the reply", || fixture.spoken() == ["sorry"]).await;
    assert_eq!(fixture.tools.started(), 0);
    assert_eq!(fixture.call.orch.ai_attachment_count(), 1);
}

#[tokio::test]
async fn calls_arguments_and_results_past_a_limit_fail_with_their_reason() {
    let too_many: Vec<_> = (0..MAX_TOOL_CALLS + 2)
        .map(|n| call(&format!("c{n:02}"), "echo"))
        .collect();
    let long = "x".repeat(MAX_TOOL_PAYLOAD_BYTES);
    let fixture = Fixture::new([
        ask(too_many),
        ask([
            ToolCall::new("arguments", "echo", json!(long)),
            call("result", "flood"),
        ]),
        ask([]),
    ])
    .await;
    fixture.say("go");
    wait_until("three rounds", || fixture.agent.results().len() == 3).await;
    let rounds = fixture.agent.results();
    for (n, result) in rounds[0].iter().enumerate() {
        let expected = if n < MAX_TOOL_CALLS {
            ToolOutcomeKind::Completed
        } else {
            ToolOutcomeKind::Failed(ToolFailure::TooManyCalls)
        };
        assert_eq!(result.outcome.kind(), expected, "call {n}");
    }
    assert_eq!(rounds[0].len(), MAX_TOOL_CALLS + 2);
    assert_eq!(
        outcomes(&rounds[1]),
        [
            (
                "arguments",
                ToolOutcomeKind::Failed(ToolFailure::ArgumentsTooLarge)
            ),
            (
                "result",
                ToolOutcomeKind::Failed(ToolFailure::ResultTooLarge)
            ),
        ]
    );
    assert!(rounds[2].is_empty());
    // The sixteen calls and the flood; nothing over a limit.
    assert_eq!(fixture.tools.started(), MAX_TOOL_CALLS + 1);
    assert!(fixture.tools.most_running.load(Ordering::SeqCst) <= MAX_TOOL_CALLS);
}

#[tokio::test]
async fn the_round_limit_stops_a_session_that_keeps_asking() {
    let mut fixture = Fixture::new([ask([call("first", "echo")])]).await;
    fixture.agent.relentless.store(true, Ordering::SeqCst);
    // As on a live call: the media graph notices that an attachment ended
    // itself when it next has a frame for it.
    let stream = fixture.call.stream.clone();
    let audio = tokio::spawn(async move {
        let frame = || stream.frame(vec![0xff; 160], 0);
        while stream.push_inbound(frame()).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    });
    fixture.say("go");
    let events = fixture.events_to_the_end().await;
    audio.abort();
    assert!(matches!(
        events.last(),
        Some(Event::AiTerminated {
            outcome: AiTerminalOutcome::Failed(AiTerminalFailure::Provider),
            ..
        })
    ));
    let rounds = fixture.agent.results();
    assert_eq!(rounds.len(), MAX_TOOL_ROUNDS + 1);
    for (n, results) in rounds.iter().enumerate() {
        let expected = if n < MAX_TOOL_ROUNDS {
            ToolOutcomeKind::Completed
        } else {
            ToolOutcomeKind::Failed(ToolFailure::TooManyRounds)
        };
        assert_eq!(results[0].outcome.kind(), expected, "round {n}");
    }
    assert_eq!(fixture.tools.started(), MAX_TOOL_ROUNDS);
}

#[tokio::test]
async fn the_round_limit_starts_again_with_each_turn() {
    let rounds = MAX_TOOL_ROUNDS;
    let mut script: Vec<_> = (0..rounds).map(|_| ask([call("a", "echo")])).collect();
    script.push(DialogAction::Listen);
    script.extend((0..rounds).map(|_| ask([call("b", "echo")])));
    let fixture = Fixture::new(script).await;
    for turn in 1..=2 {
        fixture.say("go");
        wait_until("the rounds", || {
            fixture.agent.results().len() == turn * rounds
        })
        .await;
        tokio::time::sleep(SETTLE).await;
    }
    for results in fixture.agent.results() {
        assert_eq!(results[0].outcome.kind(), ToolOutcomeKind::Completed);
    }
}

/// The filler stops, the tool does not; its results come before the speech.
#[tokio::test]
async fn speech_stops_the_filler_but_not_the_tools() {
    let fixture = Fixture::new([
        DialogAction::CallTools {
            calls: vec![
                call("booking", "wait"),
                call("lookup", "hang").cancel_on_speech(true),
            ],
            say: Some(Speech::new("one moment")),
        },
        say("not spoken, because the caller spoke first"),
    ])
    .await;
    fixture.say("book it");
    fixture.tools_started(2).await;
    wait_until("the filler", || {
        fixture.voice.playing.load(Ordering::SeqCst) == 1
    })
    .await;
    fixture.say("okay");
    wait_until("the lookup to be dropped", || {
        fixture.tools.running.load(Ordering::SeqCst) == 1
    })
    .await;
    tokio::time::sleep(SETTLE).await;
    assert!(fixture.agent.results().is_empty(), "the booking still runs");
    fixture.tools.release.notify_one();

    let heard = fixture.heard(4).await;
    let Heard::Interrupted(filler) = &heard[1] else {
        panic!("expected the filler to be reported, got {heard:?}");
    };
    assert_eq!(*filler, InterruptedReply::new("one moment", 20));
    let Heard::Results(results) = &heard[2] else {
        panic!("expected results, got {heard:?}");
    };
    assert_eq!(
        outcomes(results),
        [
            ("booking", ToolOutcomeKind::Completed),
            ("lookup", ToolOutcomeKind::Cancelled)
        ]
    );
    assert_eq!(heard[3], Heard::Turn("okay".into()));
    assert_eq!(fixture.spoken(), ["one moment"]);
}

#[tokio::test]
async fn speech_without_a_filler_cancels_only_what_opted_in() {
    for opted_in in [false, true] {
        let fixture = Fixture::new([ask([call("a", "wait").cancel_on_speech(opted_in)])]).await;
        fixture.say("look it up");
        fixture.tools_started(1).await;
        fixture.say("never mind");
        tokio::time::sleep(SETTLE).await;
        assert_eq!(fixture.agent.results().len(), usize::from(opted_in));
        fixture.tools.release.notify_one();
        let heard = fixture.heard(3).await;
        let Heard::Results(results) = &heard[1] else {
            panic!("expected results, got {heard:?}");
        };
        let expected = if opted_in {
            ToolOutcomeKind::Cancelled
        } else {
            ToolOutcomeKind::Completed
        };
        assert_eq!(outcomes(results), [("a", expected)]);
        assert_eq!(heard[2], Heard::Turn("never mind".into()));
    }
}

/// A keypress stops the filler, but is not speech.
#[tokio::test]
async fn a_keypress_does_not_cancel_a_tool() {
    let fixture = Fixture::new([DialogAction::CallTools {
        calls: vec![call("a", "wait").cancel_on_speech(true)],
        say: Some(Speech::new("one moment")),
    }])
    .await;
    fixture.say("go");
    wait_until("the filler", || {
        fixture.voice.playing.load(Ordering::SeqCst) == 1
    })
    .await;
    fixture
        .call
        .events
        .send(AdapterEvent::Dtmf {
            connection_id: fixture.call.connection_id.clone(),
            digits: "1".into(),
            duration_ms: 80,
        })
        .await
        .expect("send DTMF event");
    fixture.heard(2).await;
    tokio::time::sleep(SETTLE).await;
    assert_eq!(fixture.tools.running.load(Ordering::SeqCst), 1);
    fixture.tools.release.notify_one();
    let heard = fixture.heard(4).await;
    assert!(
        matches!(
            &heard[1..],
            [Heard::Interrupted(_), Heard::Results(results), Heard::Key]
                if results[0].outcome.kind() == ToolOutcomeKind::Completed
        ),
        "{heard:?}"
    );
}

#[tokio::test]
async fn results_wait_for_the_filler_to_finish() {
    let fixture = Fixture::new([
        DialogAction::CallTools {
            calls: vec![call("a", "echo")],
            say: Some(Speech::new("one moment")),
        },
        say("here it is"),
    ])
    .await;
    fixture.say("go");
    fixture.tools_started(1).await;
    wait_until("the filler", || {
        fixture.voice.playing.load(Ordering::SeqCst) == 1
    })
    .await;
    tokio::time::sleep(SETTLE).await;
    assert!(fixture.agent.results().is_empty());
    fixture.voice.finish.store(true, Ordering::SeqCst);
    let results = fixture.first_results().await;
    assert_eq!(outcomes(&results), [("a", ToolOutcomeKind::Completed)]);
    wait_until("the reply", || {
        fixture.spoken() == ["one moment", "here it is"]
    })
    .await;
}

#[tokio::test]
async fn ending_the_attachment_drops_running_tools_and_closes_once() {
    for filler in [false, true] {
        for how in ["detach", "hangup", "drain"] {
            let what = format!("{how}, filler: {filler}");
            let mut fixture = Fixture::new([DialogAction::CallTools {
                calls: vec![call("a", "hang"), call("b", "echo")],
                say: filler.then(|| Speech::new("one moment")),
            }])
            .await;
            fixture.say("go");
            fixture.tools_started(2).await;
            if filler {
                wait_until("the filler", || {
                    fixture.voice.playing.load(Ordering::SeqCst) == 1
                })
                .await;
            }
            tokio::time::sleep(SETTLE).await;
            match how {
                "detach" => fixture.detach().await,
                "drain" => assert_eq!(fixture.call.orch.drain_ai_attachments().await, 0),
                _ => fixture
                    .call
                    .events
                    .send(AdapterEvent::Ended {
                        connection_id: fixture.call.connection_id.clone(),
                        reason: EndReason::Normal,
                    })
                    .await
                    .expect("send end event"),
            }
            let outcome = match how {
                "detach" => AiTerminalOutcome::Cancelled,
                _ => AiTerminalOutcome::Ended,
            };
            // Both calls are reported before the end of the attachment.
            let events = fixture.events_to_the_end().await;
            assert_eq!(
                completed(&events),
                [
                    ("a".to_string(), ToolOutcomeKind::Cancelled),
                    ("b".to_string(), ToolOutcomeKind::Completed)
                ],
                "{what}"
            );
            assert_eq!(fixture.tools.running.load(Ordering::SeqCst), 0, "{what}");
            tokio::time::sleep(SETTLE).await;
            assert_eq!(
                fixture.agent.heard(),
                [Heard::Turn("go".into()), Heard::Closed(outcome)],
                "{what}"
            );
            assert_eq!(fixture.call.orch.ai_teardown_count(), 0, "{what}");
        }
    }
}

#[tokio::test]
async fn events_carry_names_and_arguments_only_when_turned_on() {
    for content in [false, true] {
        let secret = format!("secret-{}", uuid::Uuid::new_v4());
        let arguments = json!({ "account": secret });
        let calls = [
            ToolCall::new("call_1", "echo", arguments.clone()),
            // An ID that is not an identifier is left out.
            ToolCall::new(format!("{secret} id"), "echo", Value::Null),
        ];
        let mut fixture = Fixture::with([ask(calls)], content, |options| options).await;
        fixture.say("go");
        let results = fixture.first_results().await;
        assert!(!format!("{results:?}").contains(&secret));
        fixture.detach().await;
        let agent = fixture.tools.contexts.lock().unwrap()[0].agent.clone();

        let mut intents = 0;
        let mut completions = 0;
        for event in fixture.events_to_the_end().await {
            assert!(!format!("{event:?}").contains(&secret));
            match event {
                Event::AiToolIntent {
                    session_id,
                    participant_id,
                    connection_id,
                    call_id,
                    tool_name,
                    arguments: reported,
                    ..
                } => {
                    assert_eq!(session_id, fixture.call.session_id);
                    assert_eq!(Some(participant_id), agent);
                    assert_eq!(connection_id, fixture.call.connection_id);
                    assert_eq!(tool_name.as_deref(), content.then_some("echo"));
                    if intents == 0 {
                        assert_eq!(call_id.as_deref(), Some("call_1"));
                        assert_eq!(reported, content.then(|| arguments.to_string()));
                    } else {
                        assert_eq!(call_id, None);
                    }
                    intents += 1;
                }
                Event::AiToolCompleted {
                    participant_id,
                    tool_name,
                    outcome,
                    duration_ms,
                    ..
                } => {
                    assert_eq!(Some(participant_id), agent);
                    assert_eq!(tool_name.as_deref(), content.then_some("echo"));
                    assert_eq!(outcome, ToolOutcomeKind::Completed);
                    assert!(duration_ms < 5_000);
                    completions += 1;
                }
                _ => {}
            }
        }
        assert_eq!((intents, completions), (2, 2));
    }
}
