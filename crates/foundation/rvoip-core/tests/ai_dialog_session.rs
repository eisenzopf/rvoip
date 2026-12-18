//! One `DialogSession` per `attach_ai` attachment: it keeps its own state, can
//! greet the caller, and is closed exactly once however the attachment ends.

use async_trait::async_trait;
use bytes::Bytes;
use rvoip_core::adapter::{AdapterEvent, EndReason};
use rvoip_core::capability::{CapabilityDescriptor, NegotiatedCodecs};
use rvoip_core::commands::{AiAttachOptions, AttachmentRef};
use rvoip_core::config::TenantQuotas;
use rvoip_core::connection::{Connection, ConnectionState, Direction, Transport, TransportHandle};
use rvoip_core::error::{Result as RvResult, RvoipError};
use rvoip_core::events::{AiTerminalFailure, AiTerminalOutcome, Event, ProviderTeardownFailure};
use rvoip_core::harness::{
    dialog_fn, AsrConfig, AsrProvider, AsrResult, AsrStream, DialogAction, DialogContext,
    DialogInput, DialogInputEvent, DialogInputKind, DialogProvider, DialogSession,
    InterruptedReply, TtsAudioFormat, TtsPlayback, TtsProvider, TtsRequest,
};
use rvoip_core::ids::{AiAttachmentId, ConnectionId, ParticipantId, SessionId, StreamId};
use rvoip_core::stream::{MediaFrame, StreamKind};
use rvoip_testkit::{accepted_inbound_call, AcceptedCall};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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

/// What one session does in a given method.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Behave {
    #[default]
    Normally,
    Hang,
    Fail,
    End,
    Panic,
}

/// A method of the session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Method {
    Start,
    Turn,
    Partial,
    Input,
    Interrupted,
    Close,
}

#[derive(Default)]
struct Script {
    greeting: Option<&'static str>,
    open: Behave,
    /// How the sessions behave in one method; normally in all others.
    session: Option<(Method, Behave)>,
}

/// The provider under test, and what its sessions did.
#[derive(Default)]
struct Agent {
    script: Script,
    /// Releases a `Start`, `Turn` or `Partial` that hangs.
    release: Notify,
    opened: Mutex<Vec<DialogContext>>,
    calls: Mutex<Vec<Method>>,
    partials: Mutex<Vec<String>>,
    turns: Mutex<Vec<String>>,
    interrupted: Mutex<Vec<InterruptedReply>>,
    /// Attachments with a call in progress.
    active: Mutex<HashSet<String>>,
    overlapped: AtomicBool,
    closed: Mutex<Vec<(String, AiTerminalOutcome, Vec<String>)>>,
}

impl Agent {
    fn new(script: Script) -> Arc<Self> {
        Arc::new(Self {
            script,
            ..Self::default()
        })
    }
    fn called(&self, method: Method) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| **seen == method)
            .count()
    }
    fn outcomes(&self) -> Vec<AiTerminalOutcome> {
        let closed = self.closed.lock().unwrap();
        closed.iter().map(|(_, outcome, _)| *outcome).collect()
    }
    /// No session is closed twice, or had two calls in progress at once.
    async fn assert_closed_once(&self, outcome: AiTerminalOutcome, what: &str) {
        wait_until(&format!("{what}: the session to close"), || {
            !self.outcomes().is_empty()
        })
        .await;
        tokio::time::sleep(SETTLE).await;
        assert_eq!(self.outcomes(), [outcome], "{what}");
        assert!(!self.overlapped.load(Ordering::SeqCst), "{what}: overlap");
    }
}

#[derive(Clone)]
struct Opens(Arc<Agent>);

#[async_trait]
impl DialogProvider for Opens {
    async fn open(&self, context: DialogContext) -> RvResult<Box<dyn DialogSession>> {
        let id = context.attachment_id.to_string();
        self.0.opened.lock().unwrap().push(context);
        match self.0.script.open {
            Behave::Hang => std::future::pending().await,
            Behave::Fail => Err(RvoipError::InvalidState("no model")),
            _ => Ok(Box::new(Session {
                agent: self.0.clone(),
                id,
                heard: Vec::new(),
            })),
        }
    }
    fn supports_input(&self, kind: DialogInputKind) -> bool {
        kind == DialogInputKind::Dtmf
    }
}

struct Session {
    agent: Arc<Agent>,
    id: String,
    heard: Vec<String>,
}

/// A call in progress, until it returns or is dropped.
struct Call {
    agent: Arc<Agent>,
    id: String,
}

impl Drop for Call {
    fn drop(&mut self) {
        if let Ok(mut active) = self.agent.active.lock() {
            active.remove(&self.id);
        }
    }
}

impl Session {
    fn enter(&self, method: Method) -> Call {
        if !self.agent.active.lock().unwrap().insert(self.id.clone()) {
            self.agent.overlapped.store(true, Ordering::SeqCst);
        }
        self.agent.calls.lock().unwrap().push(method);
        Call {
            agent: self.agent.clone(),
            id: self.id.clone(),
        }
    }

    async fn behave(&self, method: Method, reply: DialogAction) -> RvResult<DialogAction> {
        match self.agent.script.session {
            Some((scripted, behave)) if scripted == method => match behave {
                Behave::Normally => Ok(reply),
                Behave::Hang => {
                    self.agent.release.notified().await;
                    Ok(reply)
                }
                Behave::Fail => Err(RvoipError::InvalidState("model failure")),
                Behave::End => Ok(DialogAction::End),
                Behave::Panic => panic!("scripted agent panic"),
            },
            _ => Ok(reply),
        }
    }
}

fn say(text: impl Into<String>) -> DialogAction {
    DialogAction::Say {
        text: text.into(),
        voice: None,
    }
}

#[async_trait]
impl DialogSession for Session {
    async fn start(&mut self) -> RvResult<DialogAction> {
        let _call = self.enter(Method::Start);
        let greeting = self.agent.script.greeting.map_or(DialogAction::Listen, say);
        self.behave(Method::Start, greeting).await
    }
    async fn turn(&mut self, transcript: &AsrResult) -> RvResult<DialogAction> {
        let _call = self.enter(Method::Turn);
        self.heard.push(transcript.text.clone());
        let text = transcript.text.clone();
        self.agent.turns.lock().unwrap().push(text);
        self.behave(Method::Turn, say(self.heard.join(" "))).await
    }
    async fn on_partial(&mut self, partial: &AsrResult) {
        let _call = self.enter(Method::Partial);
        assert!(!partial.is_final);
        let text = partial.text.clone();
        self.agent.partials.lock().unwrap().push(text);
        let _ = self.behave(Method::Partial, DialogAction::Listen).await;
    }
    fn reply_interrupted(&mut self, reply: InterruptedReply) {
        let _call = self.enter(Method::Interrupted);
        self.agent.interrupted.lock().unwrap().push(reply);
        let scripted = self.agent.script.session;
        assert_ne!(scripted, Some((Method::Interrupted, Behave::Panic)));
    }
    async fn on_input(&mut self, input: &DialogInput) -> RvResult<DialogAction> {
        let _call = self.enter(Method::Input);
        if let DialogInputEvent::Dtmf { digit, .. } = &input.event {
            self.heard.push(digit.to_string());
        }
        self.behave(Method::Input, DialogAction::Listen).await
    }
    async fn close(&mut self, outcome: AiTerminalOutcome) {
        let _call = self.enter(Method::Close);
        self.agent.closed.lock().unwrap().push((
            self.id.clone(),
            outcome,
            std::mem::take(&mut self.heard),
        ));
        let _ = self.behave(Method::Close, DialogAction::Listen).await;
    }
}

/// ASR and TTS for one call, driven by the test.
struct Voice {
    results: tokio::sync::Mutex<mpsc::UnboundedReceiver<AsrResult>>,
    open: Behave,
    /// `AsrStream::push` hangs.
    stuck: AtomicBool,
    pushes: AtomicUsize,
    streams_opened: AtomicUsize,
    streams_closed: AtomicUsize,
    asked_for_partials: AtomicBool,
    spoken: Mutex<Vec<String>>,
    /// How many 20 ms frames each reply has.
    frames: AtomicUsize,
    /// Whether a reply then ends, rather than going silent until an
    /// interruption ends it.
    ends: AtomicBool,
    cancelled: AtomicUsize,
}

struct Speaks(Arc<Voice>);

#[async_trait]
impl AsrProvider for Speaks {
    async fn open_stream(
        &self,
        _: ConnectionId,
        config: AsrConfig,
    ) -> RvResult<Box<dyn AsrStream>> {
        self.0
            .asked_for_partials
            .store(config.partial_results, Ordering::SeqCst);
        match self.0.open {
            Behave::Fail => return Err(RvoipError::InvalidState("no ASR")),
            Behave::Hang => std::future::pending().await,
            _ => {}
        }
        self.0.streams_opened.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(Speaks(self.0.clone())))
    }
}

#[async_trait]
impl AsrStream for Speaks {
    async fn push(&self, _: MediaFrame) -> RvResult<()> {
        self.0.pushes.fetch_add(1, Ordering::SeqCst);
        if self.0.stuck.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        Ok(())
    }
    async fn next(&self) -> Option<AsrResult> {
        self.0.results.lock().await.recv().await
    }
    async fn close(&self) -> RvResult<()> {
        self.0.streams_closed.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[async_trait]
impl TtsProvider for Speaks {
    async fn synthesize(&self, request: TtsRequest) -> RvResult<Box<dyn TtsPlayback>> {
        self.0.spoken.lock().unwrap().push(request.text);
        Ok(Box::new(Playback {
            voice: self.0.clone(),
            sent: AtomicUsize::new(0),
        }))
    }
}

/// `Voice::frames` frames of PCM, as one reply.
struct Playback {
    voice: Arc<Voice>,
    sent: AtomicUsize,
}

#[async_trait]
impl TtsPlayback for Playback {
    fn audio_format(&self) -> TtsAudioFormat {
        TtsAudioFormat::PcmS16Le {
            sample_rate_hz: 8_000,
        }
    }
    async fn next_frame(&self) -> Option<MediaFrame> {
        if self.sent.fetch_add(1, Ordering::SeqCst) >= self.voice.frames.load(Ordering::SeqCst) {
            if self.voice.ends.load(Ordering::SeqCst) {
                return None;
            }
            std::future::pending::<()>().await;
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
        self.voice.cancelled.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// A live call with the agent's providers registered, but nothing attached.
struct Fixture {
    call: AcceptedCall,
    voice: Arc<Voice>,
    speech: mpsc::UnboundedSender<AsrResult>,
    events: broadcast::Receiver<Event>,
}

/// Every provider has its own name, so that each option is put to use.
fn options() -> AiAttachOptions {
    AiAttachOptions::new("agent")
        .with_asr("ears")
        .with_tts("mouth")
        .with_dialog("brain")
}

impl Fixture {
    async fn new(provider: Arc<dyn DialogProvider>) -> Self {
        Self::with(provider, None, Behave::Normally).await
    }

    async fn with(
        provider: Arc<dyn DialogProvider>,
        quotas: Option<TenantQuotas>,
        asr_open: Behave,
    ) -> Self {
        let call = accepted_inbound_call(quotas).await;
        let (speech, results) = mpsc::unbounded_channel();
        let voice = Arc::new(Voice {
            results: tokio::sync::Mutex::new(results),
            open: asr_open,
            stuck: AtomicBool::new(false),
            pushes: AtomicUsize::new(0),
            streams_opened: AtomicUsize::new(0),
            streams_closed: AtomicUsize::new(0),
            asked_for_partials: AtomicBool::new(false),
            spoken: Mutex::default(),
            frames: AtomicUsize::new(1),
            ends: AtomicBool::new(false),
            cancelled: AtomicUsize::new(0),
        });
        let orch = &call.orch;
        orch.register_asr_provider("ears", Arc::new(Speaks(voice.clone())));
        orch.register_tts_provider("mouth", Arc::new(Speaks(voice.clone())));
        orch.register_dialog_provider("brain", provider);
        let events = orch.subscribe_events();
        Self {
            call,
            voice,
            speech,
            events,
        }
    }

    async fn attach(&self, options: AiAttachOptions) -> RvResult<AiAttachmentId> {
        self.call
            .orch
            .attach_ai(self.call.connection_id.clone(), options)
            .await
    }

    fn say(&self, text: &str) {
        self.result(text, true);
    }

    fn partial(&self, text: &str) {
        self.result(text, false);
    }

    fn result(&self, text: &str, is_final: bool) {
        // A finished attachment may have dropped the stream.
        let _ = self.speech.send(AsrResult {
            stream_id: StreamId::new(),
            speaker: None,
            text: text.into(),
            confidence: 1.0,
            is_final,
        });
    }

    async fn press(&self, digit: &str) {
        self.call
            .events
            .send(AdapterEvent::Dtmf {
                connection_id: self.call.connection_id.clone(),
                digits: digit.into(),
                duration_ms: 80,
            })
            .await
            .expect("send DTMF event");
    }

    async fn hang_up(&self) {
        self.call
            .events
            .send(AdapterEvent::Ended {
                connection_id: self.call.connection_id.clone(),
                reason: EndReason::Normal,
            })
            .await
            .expect("send end event");
    }

    fn spoken(&self) -> Vec<String> {
        self.voice.spoken.lock().unwrap().clone()
    }

    fn participants(&self) -> usize {
        let session = self.call.orch.session(&self.call.session_id).unwrap();
        let session = session.read().unwrap();
        session.participants.len()
    }

    async fn wait_event(&mut self, matches: impl Fn(&Event) -> bool) -> Event {
        tokio::time::timeout(DEADLINE, async {
            loop {
                let event = self.events.recv().await.expect("event channel open");
                if matches(&event) {
                    return event;
                }
            }
        })
        .await
        .expect("timed out waiting for an event")
    }

    async fn reported_outcome(&mut self) -> AiTerminalOutcome {
        match self
            .wait_event(|event| matches!(event, Event::AiTerminated { .. }))
            .await
        {
            Event::AiTerminated { outcome, .. } => outcome,
            _ => unreachable!(),
        }
    }

    /// Caller audio, as on a live call: the media graph notices that an
    /// attachment's tap closed when it next has a frame for it.
    fn caller_audio(&self) -> tokio::task::JoinHandle<()> {
        let stream = self.call.stream.clone();
        tokio::spawn(async move {
            while stream
                .push_inbound(stream.frame(vec![0xff; 160], 0))
                .await
                .is_ok()
            {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
    }

    /// Make the caller do what leads to `method`, and wait until it is called.
    async fn reach(&self, agent: &Agent, method: Method) {
        match method {
            Method::Start | Method::Interrupted | Method::Close => {}
            Method::Turn => self.say("hello"),
            Method::Partial => self.partial("hel"),
            Method::Input => self.press("1").await,
        }
        if method != Method::Close {
            wait_until(&format!("{method:?}"), || agent.called(method) == 1).await;
        }
    }
}

#[tokio::test]
async fn two_calls_on_one_provider_keep_separate_state() {
    let agent = Agent::new(Script::default());
    let provider = Arc::new(Opens(agent.clone()));
    let first = Fixture::new(provider.clone()).await;
    let second = Fixture::new(provider).await;
    let first_id = first
        .attach(options().with_metadata("customer", "one"))
        .await
        .unwrap();
    let second_id = second
        .attach(options().with_metadata("customer", "two"))
        .await
        .unwrap();

    {
        let opened = agent.opened.lock().unwrap();
        assert_eq!(opened.len(), 2);
        for (context, fixture, id, customer) in [
            (&opened[0], &first, &first_id, "one"),
            (&opened[1], &second, &second_id, "two"),
        ] {
            assert_eq!(&context.attachment_id, id);
            assert_eq!(context.connection_id, fixture.call.connection_id);
            assert_eq!(context.session_id.as_ref(), Some(&fixture.call.session_id));
            assert_eq!(
                context.conversation_id.as_ref(),
                Some(&fixture.call.conversation_id)
            );
            assert_eq!(context.caller.as_ref(), Some(&fixture.call.caller));
            assert_eq!(
                context.metadata.get("customer").map(String::as_str),
                Some(customer)
            );
        }
    }

    first.say("a");
    wait_until("the first reply", || first.spoken().len() == 1).await;
    second.say("x");
    wait_until("the second reply", || second.spoken().len() == 1).await;
    first.say("b");
    second.say("y");
    wait_until("both next replies", || {
        first.spoken().len() == 2 && second.spoken().len() == 2
    })
    .await;
    assert_eq!(first.spoken(), ["a", "a b"]);
    assert_eq!(second.spoken(), ["x", "x y"]);

    // Ending one call leaves the other's session alone.
    first
        .call
        .orch
        .detach(AttachmentRef::Ai(first_id.clone()))
        .await
        .unwrap();
    second.say("z");
    wait_until("the second call's third reply", || {
        second.spoken().len() == 3
    })
    .await;
    assert_eq!(second.spoken()[2], "x y z");
    second
        .call
        .orch
        .detach(AttachmentRef::Ai(second_id.clone()))
        .await
        .unwrap();
    let heard = |texts: &[&str]| texts.iter().map(ToString::to_string).collect::<Vec<_>>();
    assert_eq!(
        *agent.closed.lock().unwrap(),
        [
            (
                first_id.to_string(),
                AiTerminalOutcome::Cancelled,
                heard(&["a", "b"])
            ),
            (
                second_id.to_string(),
                AiTerminalOutcome::Cancelled,
                heard(&["x", "y", "z"])
            ),
        ]
    );
    assert!(!agent.overlapped.load(Ordering::SeqCst));
}

#[tokio::test]
async fn a_greeting_plays_first_and_speech_interrupts_it() {
    let agent = Agent::new(Script {
        greeting: Some("welcome"),
        ..Script::default()
    });
    let mut fixture = Fixture::new(Arc::new(Opens(agent.clone()))).await;
    let mut outbound = fixture.call.stream.take_outbound().expect("outbound audio");
    let id = fixture.attach(options()).await.unwrap();
    tokio::time::timeout(DEADLINE, outbound.recv())
        .await
        .expect("the greeting starts")
        .expect("outbound open");
    assert_eq!(fixture.spoken(), ["welcome"]);
    assert_eq!(*agent.calls.lock().unwrap(), [Method::Start]);

    fixture.say("hello");
    let event = fixture
        .wait_event(|event| {
            matches!(
                event,
                Event::BargeInDetected { .. } | Event::AiTerminated { .. }
            )
        })
        .await;
    assert!(
        matches!(&event, Event::BargeInDetected { ai_attachment_id, .. } if ai_attachment_id == &id),
        "{event:?}"
    );
    tokio::time::timeout(DEADLINE, outbound.recv())
        .await
        .expect("the reply starts")
        .expect("outbound open");
    assert_eq!(fixture.voice.cancelled.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.spoken(), ["welcome", "hello"]);
    assert_eq!(
        *agent.calls.lock().unwrap(),
        [Method::Start, Method::Interrupted, Method::Turn]
    );
}

/// The caller was first: the greeting is dropped, reported as cut off with
/// nothing played, and what they said or pressed is handled once `start`
/// returns.
#[tokio::test]
async fn input_during_start_replaces_the_greeting() {
    for pressed in [false, true] {
        let agent = Agent::new(Script {
            greeting: Some("welcome"),
            session: Some((Method::Start, Behave::Hang)),
            ..Script::default()
        });
        let mut fixture = Fixture::new(Arc::new(Opens(agent.clone()))).await;
        fixture.attach(options()).await.unwrap();
        wait_until("start", || agent.called(Method::Start) == 1).await;
        let next = if pressed {
            fixture.press("1").await;
            fixture
                .wait_event(|event| matches!(event, Event::DtmfReceived { .. }))
                .await;
            Method::Input
        } else {
            fixture.say("hello");
            Method::Turn
        };
        tokio::time::sleep(SETTLE).await;
        assert_eq!(*agent.calls.lock().unwrap(), [Method::Start]);

        agent.release.notify_one();
        wait_until("the caller's input", || agent.called(next) == 1).await;
        tokio::time::sleep(SETTLE).await;
        assert!(!fixture.spoken().contains(&"welcome".to_string()));
        assert_eq!(
            agent.calls.lock().unwrap()[..3],
            [Method::Start, Method::Interrupted, next],
            "pressed: {pressed}"
        );
        assert_eq!(
            *agent.interrupted.lock().unwrap(),
            [InterruptedReply::new("welcome", 0)],
            "pressed: {pressed}"
        );
        assert!(!agent.overlapped.load(Ordering::SeqCst));
    }
}

#[tokio::test]
async fn a_failed_or_stuck_open_leaves_nothing_behind() {
    for open in [Behave::Fail, Behave::Hang] {
        let agent = Agent::new(Script {
            open,
            ..Script::default()
        });
        let quotas = TenantQuotas::default().with_max_concurrent_ai_sessions(1);
        let mut fixture = Fixture::with(
            Arc::new(Opens(agent.clone())),
            Some(quotas),
            Behave::Normally,
        )
        .await;
        let participants = fixture.participants();
        let error = fixture
            .attach(options().with_dialog_timeout(Duration::from_millis(50)))
            .await
            .expect_err("open failed");
        match open {
            Behave::Fail => assert!(matches!(error, RvoipError::InvalidState("no model"))),
            _ => assert!(matches!(error, RvoipError::AdmissionRejected(_))),
        }

        let orch = fixture.call.orch.clone();
        assert_eq!(orch.ai_attachment_count(), 0);
        assert_eq!(orch.ai_teardown_count(), 0);
        assert_eq!(orch.tenant_ai_usage(&fixture.call.tenant).in_use, 0);
        assert_eq!(fixture.participants(), participants);
        tokio::time::sleep(SETTLE).await;
        assert!(agent.calls.lock().unwrap().is_empty(), "nothing was opened");
        assert_eq!(fixture.voice.streams_opened.load(Ordering::SeqCst), 0);
        while let Ok(event) = fixture.events.try_recv() {
            assert!(
                !matches!(
                    event,
                    Event::AiAttached { .. }
                        | Event::AiDetached { .. }
                        | Event::AiTerminated { .. }
                        | Event::ParticipantJoined { .. }
                ),
                "{event:?}"
            );
        }

        // The only quota slot is free for a working agent.
        let working = Agent::new(Script::default());
        orch.register_dialog_provider("brain", Arc::new(Opens(working)));
        fixture.attach(options()).await.expect("slot released");
    }
}

#[tokio::test]
async fn an_attach_that_fails_or_is_given_up_after_open_closes_the_session_once() {
    for (asr_open, outcome) in [
        (
            Behave::Fail,
            AiTerminalOutcome::Failed(AiTerminalFailure::Provider),
        ),
        (Behave::Hang, AiTerminalOutcome::Ended),
    ] {
        let agent = Agent::new(Script::default());
        let fixture = Fixture::with(Arc::new(Opens(agent.clone())), None, asr_open).await;
        // A hanging attach is dropped by the application.
        let attached =
            tokio::time::timeout(Duration::from_millis(100), fixture.attach(options())).await;
        assert!(!matches!(attached, Ok(Ok(_))));
        agent.assert_closed_once(outcome, "failed attach").await;
        assert_eq!(*agent.calls.lock().unwrap(), [Method::Close]);
        assert_eq!(fixture.call.orch.ai_attachment_count(), 0);
        assert_eq!(fixture.call.orch.ai_teardown_count(), 0);
    }
}

/// Wherever the session is when the attachment is taken down, the call in
/// progress is dropped first and `close` runs once.
#[tokio::test]
async fn every_teardown_closes_the_session_once_whatever_it_is_doing() {
    for busy in [
        Some(Method::Start),
        Some(Method::Turn),
        Some(Method::Partial),
        Some(Method::Input),
        None,
    ] {
        for how in ["detach", "hangup", "drain"] {
            let what = format!("{how} during {busy:?}");
            let agent = Agent::new(Script {
                session: busy.map(|method| (method, Behave::Hang)),
                ..Script::default()
            });
            let mut fixture = Fixture::new(Arc::new(Opens(agent.clone()))).await;
            let options = options().with_partial_results(true);
            let id = fixture.attach(options).await.unwrap();
            fixture.reach(&agent, busy.unwrap_or(Method::Start)).await;
            // More input than the session can take now.
            fixture.say("waiting");
            fixture.press("2").await;

            match how {
                "detach" => fixture
                    .call
                    .orch
                    .detach(AttachmentRef::Ai(id))
                    .await
                    .unwrap(),
                "hangup" => fixture.hang_up().await,
                _ => assert_eq!(fixture.call.orch.drain_ai_attachments().await, 0),
            }
            let outcome = match how {
                "detach" => AiTerminalOutcome::Cancelled,
                _ => AiTerminalOutcome::Ended,
            };
            assert_eq!(fixture.reported_outcome().await, outcome, "{what}");
            // The end is reported after the session closed.
            assert_eq!(agent.outcomes(), [outcome], "{what}");
            agent.assert_closed_once(outcome, &what).await;
            let orch = &fixture.call.orch;
            assert_eq!(orch.ai_attachment_count(), 0, "{what}");
            assert_eq!(orch.ai_teardown_count(), 0, "{what}");
            assert_eq!(
                fixture.voice.streams_closed.load(Ordering::SeqCst),
                1,
                "{what}"
            );
        }
    }
}

/// A session that fails, ends the dialog, or exceeds the dialog timeout ends
/// its attachment, and `close` and `AiTerminated` agree on why.
#[tokio::test]
async fn the_session_can_end_its_attachment_from_every_method() {
    for method in [Method::Start, Method::Turn, Method::Input] {
        for (behave, outcome) in [
            (Behave::End, AiTerminalOutcome::Ended),
            (
                Behave::Fail,
                AiTerminalOutcome::Failed(AiTerminalFailure::Provider),
            ),
            (Behave::Hang, AiTerminalOutcome::TimedOut),
        ] {
            let what = format!("{behave:?} in {method:?}");
            let agent = Agent::new(Script {
                session: Some((method, behave)),
                ..Script::default()
            });
            let mut fixture = Fixture::new(Arc::new(Opens(agent.clone()))).await;
            let options = if behave == Behave::Hang {
                options().with_dialog_timeout(Duration::from_millis(80))
            } else {
                options()
            };
            fixture.attach(options).await.unwrap();
            let audio = fixture.caller_audio();
            fixture.reach(&agent, method).await;
            assert_eq!(fixture.reported_outcome().await, outcome, "{what}");
            agent.assert_closed_once(outcome, &what).await;
            assert_eq!(fixture.call.orch.ai_attachment_count(), 0, "{what}");
            audio.abort();
        }
    }
}

/// The limit is on one call, not on the attachment.
#[tokio::test]
async fn the_dialog_timeout_does_not_limit_waiting_for_the_caller() {
    let agent = Agent::new(Script::default());
    let fixture = Fixture::new(Arc::new(Opens(agent.clone()))).await;
    let audio = fixture.caller_audio();
    fixture
        .attach(options().with_dialog_timeout(Duration::from_millis(50)))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    fixture.say("still here");
    // Nor on playing the reply, which here goes on until it is interrupted.
    wait_until("the reply", || fixture.spoken().len() == 1).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(fixture.call.orch.ai_attachment_count(), 1);
    assert!(agent.outcomes().is_empty());
    audio.abort();
}

#[tokio::test]
async fn a_session_that_panics_is_still_closed_once() {
    let agent = Agent::new(Script {
        session: Some((Method::Turn, Behave::Panic)),
        ..Script::default()
    });
    let mut fixture = Fixture::new(Arc::new(Opens(agent.clone()))).await;
    fixture.attach(options()).await.unwrap();
    let audio = fixture.caller_audio();
    fixture.say("hello");
    let failed = AiTerminalOutcome::Failed(AiTerminalFailure::Provider);
    assert_eq!(fixture.reported_outcome().await, failed);
    agent.assert_closed_once(failed, "panic").await;
    audio.abort();
}

/// Also while `AsrStream::push` hangs, when the attachment's task cannot see
/// for itself that its media route ended.
#[tokio::test]
async fn a_media_failure_reaches_close() {
    for stuck in [false, true] {
        let what = format!("aborted graph, push stuck: {stuck}");
        let agent = Agent::new(Script::default());
        let mut fixture = Fixture::new(Arc::new(Opens(agent.clone()))).await;
        fixture.voice.stuck.store(stuck, Ordering::SeqCst);
        fixture.attach(options()).await.unwrap();
        let audio = fixture.caller_audio();
        wait_until("caller audio to reach the ASR stream", || {
            fixture.voice.pushes.load(Ordering::SeqCst) > 0
        })
        .await;
        fixture
            .call
            .orch
            .media_graph_for_connection(fixture.call.connection_id.clone())
            .await
            .expect("media graph")
            .abort_handle()
            .abort();
        let failed = AiTerminalOutcome::Failed(AiTerminalFailure::Media);
        assert_eq!(fixture.reported_outcome().await, failed, "{what}");
        agent.assert_closed_once(failed, &what).await;
        assert_eq!(fixture.call.orch.ai_attachment_count(), 0, "{what}");
        if stuck {
            assert_eq!(fixture.voice.pushes.load(Ordering::SeqCst), 1, "{what}");
        }
        audio.abort();
    }
}

/// `close` gets the provider teardown timeout, the ASR stream is closed all
/// the same, and the quota slot comes back.
#[tokio::test]
async fn a_hung_close_is_bounded_and_reported() {
    let agent = Agent::new(Script {
        session: Some((Method::Close, Behave::Hang)),
        ..Script::default()
    });
    let quotas = TenantQuotas::default().with_max_concurrent_ai_sessions(1);
    let mut fixture = Fixture::with(
        Arc::new(Opens(agent.clone())),
        Some(quotas),
        Behave::Normally,
    )
    .await;
    let orch = fixture.call.orch.clone();
    orch.set_provider_teardown_timeout(Duration::from_millis(200));
    let id = fixture.attach(options()).await.unwrap();
    let started = tokio::time::Instant::now();
    orch.detach(AttachmentRef::Ai(id)).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(2), "not bounded");
    let event = fixture
        .wait_event(|event| {
            matches!(
                event,
                Event::AiTeardownFailed { .. } | Event::AiTerminated { .. }
            )
        })
        .await;
    assert!(
        matches!(
            event,
            Event::AiTeardownFailed {
                reason: ProviderTeardownFailure::TimedOut,
                ..
            }
        ),
        "{event:?}"
    );
    let cancelled = AiTerminalOutcome::Cancelled;
    assert_eq!(fixture.reported_outcome().await, cancelled);
    agent.assert_closed_once(cancelled, "hung close").await;
    assert_eq!(fixture.voice.streams_closed.load(Ordering::SeqCst), 1);
    assert_eq!(orch.tenant_ai_usage(&fixture.call.tenant).in_use, 0);
}

#[tokio::test]
async fn dialog_fn_answers_each_turn() {
    let fixture = Fixture::new(Arc::new(dialog_fn(|transcript: AsrResult| async move {
        Ok(say(format!("you said {}", transcript.text)))
    })))
    .await;
    let id = fixture.attach(options()).await.unwrap();
    fixture.say("one");
    wait_until("the first reply", || fixture.spoken().len() == 1).await;
    fixture.say("two");
    wait_until("the second reply", || fixture.spoken().len() == 2).await;
    assert_eq!(fixture.spoken(), ["you said one", "you said two"]);
    fixture
        .call
        .orch
        .detach(AttachmentRef::Ai(id))
        .await
        .unwrap();
}

/// How a caller cuts off a reply, and the call that delivers it.
async fn cut_off(fixture: &Fixture, pressed: bool) -> Method {
    if pressed {
        fixture.press("1").await;
        Method::Input
    } else {
        fixture.say("wait");
        Method::Turn
    }
}

#[tokio::test]
async fn an_interrupted_reply_is_reported_once_before_the_input_that_cut_it_off() {
    for pressed in [false, true] {
        let agent = Agent::new(Script {
            greeting: Some("welcome"),
            ..Script::default()
        });
        let fixture = Fixture::new(Arc::new(Opens(agent.clone()))).await;
        fixture.voice.frames.store(3, Ordering::SeqCst);
        let mut outbound = fixture.call.stream.take_outbound().expect("outbound audio");
        let id = fixture.attach(options()).await.unwrap();
        for _ in 0..3 {
            tokio::time::timeout(DEADLINE, outbound.recv())
                .await
                .expect("the greeting plays")
                .expect("outbound open");
        }
        // The reply is silent from here on, which does not count as played.
        tokio::time::sleep(SETTLE).await;

        let next = cut_off(&fixture, pressed).await;
        wait_until("the caller's input", || agent.called(next) == 1).await;
        tokio::time::sleep(SETTLE).await;
        // Stopping the second reply, if there is one, is no interruption.
        fixture
            .call
            .orch
            .detach(AttachmentRef::Ai(id))
            .await
            .unwrap();
        assert_eq!(
            *agent.calls.lock().unwrap(),
            [Method::Start, Method::Interrupted, next, Method::Close],
            "pressed: {pressed}"
        );
        assert_eq!(
            *agent.interrupted.lock().unwrap(),
            [InterruptedReply::new("welcome", 60)]
        );
        assert!(!agent.overlapped.load(Ordering::SeqCst));
    }
}

/// `played_ms` is the audio that was really handed to the caller's stream.
#[tokio::test]
async fn the_played_time_of_a_reply_cut_off_midway_matches_what_was_sent() {
    let agent = Agent::new(Script {
        greeting: Some("a long welcome"),
        ..Script::default()
    });
    let fixture = Fixture::new(Arc::new(Opens(agent.clone()))).await;
    fixture.voice.frames.store(1_000, Ordering::SeqCst);
    let mut outbound = fixture.call.stream.take_outbound().expect("outbound audio");
    fixture.attach(options()).await.unwrap();
    let mut sent = 0;
    while sent < 5 {
        tokio::time::timeout(DEADLINE, outbound.recv())
            .await
            .expect("the greeting plays")
            .expect("outbound open");
        sent += 1;
    }
    // A keypress is answered with silence, so every frame is the greeting's.
    fixture.press("1").await;
    wait_until("the keypress", || agent.called(Method::Input) == 1).await;
    while let Ok(Some(_)) = tokio::time::timeout(SETTLE, outbound.recv()).await {
        sent += 1;
    }
    assert!(sent < 1_000, "cut off");
    assert_eq!(
        *agent.interrupted.lock().unwrap(),
        [InterruptedReply::new("a long welcome", sent * 20)]
    );
}

#[tokio::test]
async fn a_reply_that_finished_is_not_reported() {
    for (frames, ends) in [(3, true), (0, true)] {
        for pressed in [false, true] {
            let what = format!("{frames} frames, ends: {ends}, pressed: {pressed}");
            let agent = Agent::new(Script {
                greeting: Some("welcome"),
                ..Script::default()
            });
            let fixture = Fixture::new(Arc::new(Opens(agent.clone()))).await;
            fixture.voice.frames.store(frames, Ordering::SeqCst);
            fixture.voice.ends.store(ends, Ordering::SeqCst);
            let mut outbound = fixture.call.stream.take_outbound().expect("outbound audio");
            fixture.attach(options()).await.unwrap();
            for _ in 0..frames {
                tokio::time::timeout(DEADLINE, outbound.recv())
                    .await
                    .expect("the greeting plays")
                    .expect("outbound open");
            }
            wait_until("synthesis", || fixture.spoken().len() == 1).await;
            tokio::time::sleep(SETTLE).await;

            let next = cut_off(&fixture, pressed).await;
            wait_until(&what, || agent.called(next) == 1).await;
            tokio::time::sleep(SETTLE).await;
            assert_eq!(
                *agent.calls.lock().unwrap(),
                [Method::Start, next],
                "{what}"
            );
            if ends {
                assert_eq!(fixture.voice.cancelled.load(Ordering::SeqCst), 0, "{what}");
            }
        }
    }
}

/// A reply whose synthesis began but which sent no audio before the caller
/// cut it off: the caller heard none of it.
#[tokio::test]
async fn a_reply_cut_off_before_its_first_frame_is_reported_with_0_ms() {
    for pressed in [false, true] {
        let agent = Agent::new(Script {
            greeting: Some("welcome"),
            ..Script::default()
        });
        let fixture = Fixture::new(Arc::new(Opens(agent.clone()))).await;
        fixture.voice.frames.store(0, Ordering::SeqCst);
        let _outbound = fixture.call.stream.take_outbound().expect("outbound audio");
        fixture.attach(options()).await.unwrap();
        wait_until("synthesis", || fixture.spoken().len() == 1).await;
        tokio::time::sleep(SETTLE).await;

        let next = cut_off(&fixture, pressed).await;
        wait_until("the caller's input", || agent.called(next) == 1).await;
        tokio::time::sleep(SETTLE).await;
        assert_eq!(
            agent.calls.lock().unwrap()[..3],
            [Method::Start, Method::Interrupted, next],
            "pressed: {pressed}"
        );
        assert_eq!(
            *agent.interrupted.lock().unwrap(),
            [InterruptedReply::new("welcome", 0)],
            "pressed: {pressed}"
        );
    }
}

#[tokio::test]
async fn a_panic_about_an_interrupted_reply_ends_the_attachment_once() {
    let agent = Agent::new(Script {
        greeting: Some("welcome"),
        session: Some((Method::Interrupted, Behave::Panic)),
        ..Script::default()
    });
    let mut fixture = Fixture::new(Arc::new(Opens(agent.clone()))).await;
    let mut outbound = fixture.call.stream.take_outbound().expect("outbound audio");
    fixture.attach(options()).await.unwrap();
    let audio = fixture.caller_audio();
    tokio::time::timeout(DEADLINE, outbound.recv())
        .await
        .expect("the greeting plays")
        .expect("outbound open");
    tokio::time::sleep(SETTLE).await;
    fixture.say("wait");
    let failed = AiTerminalOutcome::Failed(AiTerminalFailure::Provider);
    assert_eq!(fixture.reported_outcome().await, failed);
    agent.assert_closed_once(failed, "panic").await;
    wait_until("the reply to be cancelled", || {
        fixture.voice.cancelled.load(Ordering::SeqCst) == 1
    })
    .await;
    audio.abort();
}

/// Some providers send partial results whatever they are asked for.
#[tokio::test]
async fn partial_results_are_off_by_default_and_then_never_delivered() {
    let agent = Agent::new(Script {
        greeting: Some("welcome"),
        ..Script::default()
    });
    let fixture = Fixture::new(Arc::new(Opens(agent.clone()))).await;
    let mut outbound = fixture.call.stream.take_outbound().expect("outbound audio");
    fixture.attach(options()).await.unwrap();
    assert!(!fixture.voice.asked_for_partials.load(Ordering::SeqCst));
    tokio::time::timeout(DEADLINE, outbound.recv())
        .await
        .expect("the greeting plays")
        .expect("outbound open");
    tokio::time::sleep(SETTLE).await;
    for text in ["I", "I would", "I would like"] {
        fixture.partial(text);
    }
    fixture.say("I would like a table");
    wait_until("the turn", || agent.called(Method::Turn) == 1).await;
    tokio::time::sleep(SETTLE).await;
    // The first partial result still cut off the greeting.
    assert_eq!(
        *agent.calls.lock().unwrap(),
        [Method::Start, Method::Interrupted, Method::Turn]
    );
    assert_eq!(*agent.turns.lock().unwrap(), ["I would like a table"]);
}

#[tokio::test]
async fn partial_results_reach_the_session_when_turned_on() {
    let agent = Agent::new(Script::default());
    let fixture = Fixture::new(Arc::new(Opens(agent.clone()))).await;
    fixture
        .attach(options().with_partial_results(true))
        .await
        .unwrap();
    assert!(fixture.voice.asked_for_partials.load(Ordering::SeqCst));
    for (count, text) in ["book", "book a"].into_iter().enumerate() {
        fixture.partial(text);
        wait_until(text, || agent.called(Method::Partial) == count + 1).await;
    }
    fixture.partial(" ");
    fixture.say("book a table");
    wait_until("the turn", || agent.called(Method::Turn) == 1).await;
    assert_eq!(*agent.partials.lock().unwrap(), ["book", "book a"]);
    assert_eq!(*agent.turns.lock().unwrap(), ["book a table"]);
    assert!(!agent.overlapped.load(Ordering::SeqCst));
}

/// While the session handles one partial result, newer ones replace each
/// other, and final ones wait in order.
#[tokio::test]
async fn a_slow_partial_handler_builds_no_backlog_and_loses_no_final() {
    for finals in [&[][..], &["first", "second", "third"][..]] {
        let agent = Agent::new(Script {
            session: Some((Method::Partial, Behave::Hang)),
            ..Script::default()
        });
        let fixture = Fixture::new(Arc::new(Opens(agent.clone()))).await;
        fixture
            .attach(options().with_partial_results(true))
            .await
            .unwrap();
        fixture.partial("word 0");
        wait_until("the first partial", || agent.called(Method::Partial) == 1).await;
        for n in 1..=2_000 {
            fixture.partial(&format!("word {n}"));
        }
        for text in finals {
            fixture.say(text);
        }
        tokio::time::sleep(SETTLE).await;
        assert_eq!(agent.called(Method::Partial), 1, "one at a time");
        agent.release.notify_one();
        if finals.is_empty() {
            wait_until("the latest partial", || agent.called(Method::Partial) == 2).await;
            agent.release.notify_one();
        }
        wait_until("every final", || agent.called(Method::Turn) == finals.len()).await;
        tokio::time::sleep(SETTLE).await;
        let partials = agent.partials.lock().unwrap().clone();
        if finals.is_empty() {
            assert_eq!(partials, ["word 0", "word 2000"]);
        } else {
            assert_eq!(partials, ["word 0"]);
        }
        assert_eq!(*agent.turns.lock().unwrap(), finals);
        assert!(!agent.overlapped.load(Ordering::SeqCst));
    }
}

#[tokio::test]
async fn a_stuck_partial_handler_times_out() {
    let agent = Agent::new(Script {
        session: Some((Method::Partial, Behave::Hang)),
        ..Script::default()
    });
    let mut fixture = Fixture::new(Arc::new(Opens(agent.clone()))).await;
    let options = options()
        .with_partial_results(true)
        .with_dialog_timeout(Duration::from_millis(80));
    fixture.attach(options).await.unwrap();
    let audio = fixture.caller_audio();
    fixture.reach(&agent, Method::Partial).await;
    let timed_out = AiTerminalOutcome::TimedOut;
    assert_eq!(fixture.reported_outcome().await, timed_out);
    agent.assert_closed_once(timed_out, "stuck partial").await;
    audio.abort();
}

#[tokio::test]
async fn the_attached_event_names_the_participant_and_agent_version() {
    for version in [None, Some("2026-12")] {
        let agent = Agent::new(Script::default());
        let mut fixture = Fixture::new(Arc::new(Opens(agent))).await;
        let options = match version {
            Some(version) => options().with_agent_version(version),
            None => options(),
        };
        let id = fixture.attach(options).await.unwrap();
        let event = fixture
            .wait_event(|event| matches!(event, Event::AiAttached { .. }))
            .await;
        let Event::AiAttached {
            connection_id,
            attachment_id,
            participant_id,
            provider_ref,
            agent_version,
            ..
        } = event
        else {
            unreachable!()
        };
        assert_eq!(connection_id, fixture.call.connection_id);
        assert_eq!(attachment_id, id);
        assert!(participant_id.is_some());
        assert_ne!(participant_id.as_ref(), Some(&fixture.call.caller));
        assert_eq!(
            participant_id,
            fixture.call.orch.ai_attachment_participant(&id)
        );
        assert_eq!(provider_ref, "agent");
        assert_eq!(agent_version.as_deref(), version);
    }
}

/// An inbound Connection the application has not routed yet is in no Session.
#[tokio::test]
async fn the_attached_event_has_no_participant_without_a_session() {
    let agent = Agent::new(Script::default());
    let mut fixture = Fixture::new(Arc::new(Opens(agent))).await;
    let connection_id = ConnectionId::new();
    fixture
        .call
        .events
        .send(AdapterEvent::InboundConnection {
            connection: Connection {
                id: connection_id.clone(),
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
                opened_at: chrono::Utc::now(),
                closed_at: None,
            },
        })
        .await
        .expect("send inbound connection");
    fixture
        .wait_event(
            |event| matches!(event, Event::ConnectionInbound { connection_id: id, .. } if id == &connection_id),
        )
        .await;
    let orch = fixture.call.orch.clone();
    assert!(orch.session_of(&connection_id).is_none());
    orch.attach_ai(connection_id.clone(), options())
        .await
        .unwrap();
    let event = fixture
        .wait_event(|event| matches!(event, Event::AiAttached { .. }))
        .await;
    assert!(matches!(
        event,
        Event::AiAttached {
            connection_id: id,
            participant_id: None,
            ..
        } if id == connection_id
    ));
}
