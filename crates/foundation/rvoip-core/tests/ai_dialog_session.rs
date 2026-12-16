//! One `DialogSession` per `attach_ai` attachment: it keeps its own state, can
//! greet the caller, and is closed exactly once however the attachment ends.

use async_trait::async_trait;
use bytes::Bytes;
use rvoip_core::adapter::{AdapterEvent, EndReason};
use rvoip_core::commands::{AiAttachOptions, AttachmentRef};
use rvoip_core::config::TenantQuotas;
use rvoip_core::error::{Result as RvResult, RvoipError};
use rvoip_core::events::{AiTerminalFailure, AiTerminalOutcome, Event, ProviderTeardownFailure};
use rvoip_core::harness::{
    dialog_fn, AsrConfig, AsrProvider, AsrResult, AsrStream, DialogAction, DialogContext,
    DialogInput, DialogInputEvent, DialogInputKind, DialogProvider, DialogSession, TtsAudioFormat,
    TtsPlayback, TtsProvider, TtsRequest,
};
use rvoip_core::ids::{AiAttachmentId, ConnectionId, StreamId};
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
    Input,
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
    /// Releases a `Method::Start` or `Method::Turn` that hangs.
    release: Notify,
    opened: Mutex<Vec<DialogContext>>,
    calls: Mutex<Vec<Method>>,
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
        self.behave(Method::Turn, say(self.heard.join(" "))).await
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
    spoken: Mutex<Vec<String>>,
    cancelled: AtomicUsize,
}

struct Speaks(Arc<Voice>);

#[async_trait]
impl AsrProvider for Speaks {
    async fn open_stream(&self, _: ConnectionId, _: AsrConfig) -> RvResult<Box<dyn AsrStream>> {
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
            sent: AtomicBool::new(false),
        }))
    }
}

/// One 20 ms PCM frame, then silence that only an interruption ends.
struct Playback {
    voice: Arc<Voice>,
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
            spoken: Mutex::default(),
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
        // A finished attachment may have dropped the stream.
        let _ = self.speech.send(AsrResult {
            stream_id: StreamId::new(),
            speaker: None,
            text: text.into(),
            confidence: 1.0,
            is_final: true,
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
            Method::Start | Method::Close => {}
            Method::Turn => self.say("hello"),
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
                AiTerminalOutcome::Ended,
                heard(&["a", "b"])
            ),
            (
                second_id.to_string(),
                AiTerminalOutcome::Ended,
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
    assert_eq!(*agent.calls.lock().unwrap(), [Method::Start, Method::Turn]);
}

/// The caller was first: the greeting is dropped, and what they said or
/// pressed is handled once `start` returns.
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
            let id = fixture.attach(options()).await.unwrap();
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
            assert_eq!(
                fixture.reported_outcome().await,
                AiTerminalOutcome::Ended,
                "{what}"
            );
            // The end is reported after the session closed.
            assert_eq!(agent.outcomes(), [AiTerminalOutcome::Ended], "{what}");
            agent
                .assert_closed_once(AiTerminalOutcome::Ended, &what)
                .await;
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
    assert_eq!(fixture.reported_outcome().await, AiTerminalOutcome::Ended);
    agent
        .assert_closed_once(AiTerminalOutcome::Ended, "hung close")
        .await;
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
