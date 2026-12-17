//! Tools of an in-process agent: which ones it gets, its limits, and what a
//! hold or the end of the call does to calls that still run.

use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use rvoip_core::adapter::{ConnectionAdapter, EndReason, OriginateRequest};
use rvoip_core::capability::CapabilityDescriptor;
use rvoip_core::connection::{Direction, Transport};
use rvoip_core::conversation::ConversationPolicy;
use rvoip_core::error::Result;
use rvoip_core::events::Event;
use rvoip_core::ids::{
    AiSessionId, ConnectionId, ConversationId, ParticipantId, SessionId, TenantId,
};
use rvoip_core::session::SessionMedium;
use rvoip_core::{Config, Orchestrator};
use rvoip_harness::{
    AiOriginateContext, AiProviderReferences, InProcessAiAdapter, InProcessAiConfig,
    InProcessAiLifecycleState, InProcessAiMedia, InProcessAiSession, InProcessAiSessionFactory,
    InProcessAiSessionLifecycle, InProcessAiSessionRequest, RunningTools, ToolCall, ToolContext,
    ToolExecutor, ToolFailure, ToolOutcome, ToolOutcomeKind, ToolResult, ToolRunner,
    MAX_TOOL_CALLS, MAX_TOOL_ROUNDS,
};
use tokio::sync::{broadcast, mpsc, Notify, Semaphore};
use tokio_util::sync::CancellationToken;

const DEADLINE: Duration = Duration::from_secs(30);
/// Longer than any test, so that only the code under test ends a call.
const NEVER: Duration = Duration::from_secs(600);

#[track_caller]
fn soon<T>(future: impl std::future::Future<Output = T>) -> impl std::future::Future<Output = T> {
    let caller = std::panic::Location::caller();
    async move {
        tokio::time::timeout(DEADLINE, future)
            .await
            .unwrap_or_else(|_| panic!("timed out at {caller}"))
    }
}

/// Completes `quick` at once with its own label, and any other tool when
/// `release` gets a permit.
struct Shop {
    label: &'static str,
    started: mpsc::UnboundedSender<(String, ToolContext)>,
    release: Arc<Semaphore>,
}

#[async_trait]
impl ToolExecutor for Shop {
    async fn call(&self, context: &ToolContext, call: &ToolCall) -> ToolOutcome {
        let _ = self.started.send((call.id.clone(), context.clone()));
        if call.name != "quick" {
            self.release.acquire().await.expect("open").forget();
        }
        ToolOutcome::Completed(self.label.into())
    }
}

/// Hands its tools to the test and acknowledges every lifecycle request. When
/// the test sends calls, it starts them and waits for them the documented way.
struct Agent {
    tools: mpsc::UnboundedSender<ToolRunner>,
    ask: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<Vec<ToolCall>>>>,
    answers: mpsc::UnboundedSender<(bool, Vec<ToolResult>)>,
    finish: Arc<Notify>,
}

impl Clone for Agent {
    fn clone(&self) -> Self {
        Self {
            tools: self.tools.clone(),
            ask: Arc::clone(&self.ask),
            answers: self.answers.clone(),
            finish: Arc::clone(&self.finish),
        }
    }
}

#[async_trait]
impl InProcessAiSessionFactory for Agent {
    async fn create(&self, _: InProcessAiSessionRequest) -> Result<Box<dyn InProcessAiSession>> {
        Ok(Box::new(self.clone()))
    }
}

#[async_trait]
impl InProcessAiSession for Agent {
    async fn run(
        self: Box<Self>,
        mut media: InProcessAiMedia,
        mut lifecycle: InProcessAiSessionLifecycle,
        cancellation: CancellationToken,
    ) -> Result<()> {
        let mut running: Option<RunningTools> = None;
        let mut held = false;
        let mut was_held = false;
        let _ = self.tools.send(media.tools());
        loop {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => return Ok(()),
                _ = self.finish.notified() => return Ok(()),
                request = lifecycle.recv() => {
                    let Some(request) = request else { return Ok(()) };
                    held = request.state() == InProcessAiLifecycleState::Paused;
                    was_held |= held;
                    request.acknowledge();
                }
                calls = async { self.ask.lock().await.recv().await }, if running.is_none() => {
                    let Some(calls) = calls else { return Ok(()) };
                    running = Some(media.tools().turn().start(calls));
                }
                results = async { running.as_mut().expect("guarded").results().await },
                    if running.is_some() && !held =>
                {
                    running = None;
                    let _ = self.answers.send((was_held, results));
                }
                _ = media.recv() => {}
            }
        }
    }
}

struct Lab {
    orchestrator: Arc<Orchestrator>,
    adapter: Arc<InProcessAiAdapter>,
    conversation: ConversationId,
    tools: mpsc::UnboundedReceiver<ToolRunner>,
    ask: mpsc::UnboundedSender<Vec<ToolCall>>,
    answers: mpsc::UnboundedReceiver<(bool, Vec<ToolResult>)>,
    finish: Arc<Notify>,
    started_sender: mpsc::UnboundedSender<(String, ToolContext)>,
    started: mpsc::UnboundedReceiver<(String, ToolContext)>,
    release: Arc<Semaphore>,
    events: broadcast::Receiver<Event>,
}

struct Call {
    connection: ConnectionId,
    session: SessionId,
    participant: ParticipantId,
    tools: ToolRunner,
}

impl Lab {
    async fn new() -> Self {
        let (tools_sender, tools) = mpsc::unbounded_channel();
        let (ask, ask_receiver) = mpsc::unbounded_channel();
        let (answers_sender, answers) = mpsc::unbounded_channel();
        let (started_sender, started) = mpsc::unbounded_channel();
        let finish = Arc::new(Notify::new());
        let adapter = InProcessAiAdapter::new(
            InProcessAiConfig::default(),
            Arc::new(Agent {
                tools: tools_sender,
                ask: Arc::new(tokio::sync::Mutex::new(ask_receiver)),
                answers: answers_sender,
                finish: Arc::clone(&finish),
            }),
        )
        .expect("valid adapter");
        let orchestrator = Orchestrator::new(Config::default());
        orchestrator
            .register(Arc::clone(&adapter) as Arc<dyn ConnectionAdapter>)
            .expect("register adapter");
        let conversation = orchestrator
            .open_conversation(
                TenantId::new(),
                ConversationPolicy::default(),
                HashMap::new(),
            )
            .await
            .expect("open conversation");
        let events = orchestrator.subscribe_events();
        Self {
            orchestrator,
            adapter,
            conversation,
            tools,
            ask,
            answers,
            finish,
            started_sender,
            started,
            release: Arc::new(Semaphore::new(0)),
            events,
        }
    }

    /// With the tools `shop` registered.
    async fn with_shop() -> Self {
        let lab = Self::new().await;
        lab.register("shop", "shop", Some(NEVER));
        lab
    }

    fn register(&self, name: &str, label: &'static str, limit: Option<Duration>) {
        self.adapter
            .register_tools(
                &self.orchestrator,
                name,
                Arc::new(Shop {
                    label,
                    started: self.started_sender.clone(),
                    release: Arc::clone(&self.release),
                }),
                limit,
            )
            .expect("valid name");
    }

    /// A call to the agent that names `tools`, once its session runs.
    async fn call(&mut self, tools: Option<&str>) -> Call {
        let session = self
            .orchestrator
            .start_session(self.conversation.clone(), SessionMedium::Voice, vec![])
            .await
            .expect("start session");
        self.join(&session, tools).await
    }

    /// Another agent in `session`.
    async fn join(&mut self, session: &SessionId, tools: Option<&str>) -> Call {
        let session = session.clone();
        let participant = ParticipantId::new();
        let handle = self
            .orchestrator
            .originate_connection(
                OriginateRequest::new(
                    session.clone(),
                    participant.clone(),
                    "assistant",
                    Direction::Outbound,
                    CapabilityDescriptor {
                        audio_codecs: vec![InProcessAiConfig::default().codec],
                        ..CapabilityDescriptor::default()
                    },
                )
                .with_transport(Transport::InProcessAi)
                .with_context(AiOriginateContext {
                    // The adapter's default is one agent per Session.
                    ai_session_id: Some(AiSessionId::new()),
                    providers: AiProviderReferences {
                        tools: tools.map(Into::into),
                        ..AiProviderReferences::default()
                    },
                    ..AiOriginateContext::default()
                }),
            )
            .await
            .expect("originate the agent");
        Call {
            connection: handle.connection.id,
            session,
            participant,
            tools: soon(self.tools.recv()).await.expect("session runs"),
        }
    }

    async fn next_started(&mut self) -> (String, ToolContext) {
        soon(self.started.recv()).await.expect("sender kept")
    }

    /// The next `count` tool completions.
    async fn completions(&mut self, count: usize) -> Vec<(String, ToolOutcomeKind)> {
        let mut completions = Vec::new();
        while completions.len() < count {
            if let Event::AiToolCompleted {
                call_id, outcome, ..
            } = soon(self.events.recv()).await.expect("no event lost")
            {
                completions.push((call_id.expect("plain ID"), outcome));
            }
        }
        completions
    }

    /// No further completion follows those already read. Runs and completes a
    /// marker call on a new session, so it does not depend on timing.
    async fn assert_no_more_completions(&mut self) {
        let marker = self.call(Some("shop")).await;
        soon(marker.tools.turn().start(vec![quick("marker")]).results()).await;
        assert_eq!(
            self.completions(1).await,
            [("marker".into(), ToolOutcomeKind::Completed)]
        );
    }
}

fn quick(id: &str) -> ToolCall {
    ToolCall::new(id, "quick", serde_json::json!({}))
}

fn slow(id: &str) -> ToolCall {
    ToolCall::new(id, "slow", serde_json::json!({}))
}

fn failure(result: &ToolResult) -> Option<ToolFailure> {
    match &result.outcome {
        ToolOutcome::Failed { failure, .. } => Some(*failure),
        _ => None,
    }
}

fn completed(label: &str) -> ToolOutcome {
    ToolOutcome::Completed(label.into())
}

#[tokio::test]
async fn an_agent_runs_the_tools_its_call_names() {
    let mut lab = Lab::with_shop().await;
    lab.register("bank", "bank", None);
    let call = lab.call(Some("bank")).await;

    let mut running = call.tools.turn().start(vec![quick("a"), quick("b")]);
    let results = soon(running.results()).await;
    let ids: Vec<_> = results.iter().map(|r| r.call_id.as_str()).collect();
    assert_eq!(ids, ["a", "b"]);
    assert!(results.iter().all(|r| r.outcome == completed("bank")));
    assert_eq!(soon(running.results()).await, results, "kept once read");

    let (_, context) = lab.next_started().await;
    assert_eq!(context.connection_id, call.connection);
    assert_eq!(context.attachment_id, None);
    assert_eq!(context.session_id, Some(call.session.clone()));
    assert_eq!(context.conversation_id, Some(lab.conversation.clone()));
    assert_eq!(context.agent, Some(call.participant.clone()));
}

#[tokio::test]
async fn events_name_the_agent_and_carry_content_only_when_asked() {
    for content in [false, true] {
        let mut lab = Lab::with_shop().await;
        lab.orchestrator.set_ai_activity_content(content);
        let call = lab.call(Some("shop")).await;
        soon(call.tools.turn().start(vec![quick("a")]).results()).await;

        let mut intents = 0;
        loop {
            match soon(lab.events.recv()).await.expect("no event lost") {
                Event::AiToolIntent {
                    session_id,
                    participant_id,
                    connection_id,
                    tool_name,
                    arguments,
                    ..
                } => {
                    intents += 1;
                    assert_eq!(session_id, call.session);
                    assert_eq!(participant_id, call.participant);
                    assert_eq!(connection_id, call.connection);
                    assert_eq!(tool_name.is_some(), content);
                    assert_eq!(arguments.is_some(), content);
                }
                Event::AiToolCompleted {
                    participant_id,
                    connection_id,
                    tool_name,
                    ..
                } => {
                    assert_eq!(participant_id, call.participant);
                    assert_eq!(connection_id, call.connection);
                    assert_eq!(tool_name.is_some(), content);
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(intents, 1);
    }
}

/// Collects what this thread logs.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    fn warnings(&self) -> Vec<String> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .expect("UTF-8")
            .lines()
            .filter(|line| line.contains("tools that are not registered"))
            .map(Into::into)
            .collect()
    }
}

#[tokio::test]
async fn unknown_tools_warn_once_and_every_call_fails() {
    let log = Log::default();
    let writer = log.clone();
    let _logging = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .finish(),
    );
    let no_tools = |results: &[ToolResult]| {
        assert_eq!(results.len(), 1);
        assert_eq!(failure(&results[0]), Some(ToolFailure::NoExecutor));
    };

    // Nothing registered: this application runs its agents' tools itself.
    let mut lab = Lab::new().await;
    let call = lab.call(Some("shop-v2")).await;
    no_tools(&soon(call.tools.turn().start(vec![quick("a")]).results()).await);
    assert!(log.warnings().is_empty());

    lab.register("shop", "shop", None);
    // No name: silent.
    let call = lab.call(None).await;
    no_tools(&soon(call.tools.turn().start(vec![quick("b")]).results()).await);
    assert!(log.warnings().is_empty());

    // A name nobody registered: one warning with the name, at originate.
    let call = lab.call(Some("shop-v2")).await;
    assert_eq!(log.warnings().len(), 1);
    assert!(log.warnings()[0].contains("shop-v2"));
    no_tools(&soon(call.tools.turn().start(vec![quick("c")]).results()).await);
    assert_eq!(log.warnings().len(), 1);
    assert_eq!(
        lab.completions(1).await,
        [("c".into(), ToolOutcomeKind::Failed(ToolFailure::NoExecutor))]
    );
}

#[tokio::test]
async fn registering_a_name_again_changes_only_later_calls() {
    let mut lab = Lab::new().await;
    lab.register("shop", "old", None);
    let before = lab.call(Some("shop")).await;
    lab.register("shop", "new", None);
    let after = lab.call(Some("shop")).await;

    let old = soon(before.tools.turn().start(vec![quick("a")]).results()).await;
    assert_eq!(old[0].outcome, completed("old"));
    let new = soon(after.tools.turn().start(vec![quick("b")]).results()).await;
    assert_eq!(new[0].outcome, completed("new"));

    for name in ["", "two words"] {
        assert!(lab
            .adapter
            .register_tools(
                &lab.orchestrator,
                name,
                Arc::new(Shop {
                    label: "bad",
                    started: lab.started_sender.clone(),
                    release: Arc::clone(&lab.release),
                }),
                None,
            )
            .is_err());
    }
}

#[tokio::test]
async fn a_hold_is_acknowledged_while_a_tool_runs_and_the_result_waits() {
    let mut lab = Lab::with_shop().await;
    let call = lab.call(Some("shop")).await;
    lab.ask.send(vec![slow("a")]).expect("session runs");
    lab.next_started().await;

    // Fails if the session does not acknowledge in time.
    lab.orchestrator
        .hold(call.connection.clone())
        .await
        .expect("hold while the tool runs");
    lab.release.add_permits(1);
    // The call completes during the hold, and is reported then.
    assert_eq!(
        lab.completions(1).await,
        [("a".into(), ToolOutcomeKind::Completed)]
    );
    assert!(lab.answers.try_recv().is_err(), "not read while held");

    lab.orchestrator
        .resume(call.connection.clone())
        .await
        .expect("resume");
    let (was_held, results) = soon(lab.answers.recv()).await.expect("session runs");
    assert!(was_held);
    assert_eq!(results[0].outcome, completed("shop"));
}

#[tokio::test]
async fn a_wait_that_is_dropped_loses_nothing() {
    let mut lab = Lab::with_shop().await;
    let call = lab.call(Some("shop")).await;
    let mut running = call.tools.turn().start(vec![quick("a"), slow("b")]);
    assert_eq!(
        lab.completions(1).await,
        [("a".into(), ToolOutcomeKind::Completed)]
    );
    for _ in 0..3 {
        tokio::select! {
            biased;
            _ = running.results() => panic!("b still runs"),
            _ = tokio::task::yield_now() => {}
        }
    }
    lab.release.add_permits(1);
    let results = soon(running.results()).await;
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|r| r.outcome == completed("shop")));
}

#[tokio::test]
async fn the_time_limit_applies_without_anyone_waiting() {
    let mut lab = Lab::new().await;
    lab.register("shop", "shop", Some(Duration::from_millis(50)));
    let call = lab.call(Some("shop")).await;
    let mut running = call.tools.turn().start(vec![slow("a")]);
    assert_eq!(
        lab.completions(1).await,
        [("a".into(), ToolOutcomeKind::TimedOut)]
    );
    assert_eq!(
        soon(running.results()).await[0].outcome,
        ToolOutcome::TimedOut
    );
}

#[tokio::test]
async fn each_turn_counts_its_own_rounds() {
    let mut lab = Lab::with_shop().await;
    let call = lab.call(Some("shop")).await;
    let mut turn = call.tools.turn();
    for _ in 0..MAX_TOOL_ROUNDS {
        let results = soon(turn.start(vec![quick("a")]).results()).await;
        assert_eq!(results[0].outcome, completed("shop"));
    }
    for _ in 0..2 {
        let results = soon(turn.start(vec![quick("a")]).results()).await;
        assert_eq!(failure(&results[0]), Some(ToolFailure::TooManyRounds));
    }
    // The session goes on, and its next turn starts over.
    let results = soon(call.tools.turn().start(vec![quick("a")]).results()).await;
    assert_eq!(results[0].outcome, completed("shop"));
}

#[tokio::test]
async fn one_session_runs_a_bounded_number_of_calls_whatever_the_turn() {
    let mut lab = Lab::with_shop().await;
    let call = lab.call(Some("shop")).await;
    let mut running: Vec<_> = (0..MAX_TOOL_CALLS)
        .map(|_| call.tools.turn().start(vec![slow("a")]))
        .collect();
    for _ in 0..MAX_TOOL_CALLS {
        lab.next_started().await;
    }
    let refused = soon(call.tools.turn().start(vec![quick("b")]).results()).await;
    assert_eq!(failure(&refused[0]), Some(ToolFailure::TooManyCalls));

    // Another session has its own room.
    let other = lab.call(Some("shop")).await;
    let results = soon(other.tools.turn().start(vec![quick("c")]).results()).await;
    assert_eq!(results[0].outcome, completed("shop"));

    // A call that ended makes room at once, also when it was cancelled.
    drop(running.pop());
    lab.release.add_permits(1);
    // Refused `b`, completed `c`, cancelled `a`, completed `a`.
    lab.completions(4).await;
    let batch = vec![quick("d"), quick("e"), quick("f")];
    let results = soon(call.tools.turn().start(batch).results()).await;
    let failures: Vec<_> = results.iter().map(failure).collect();
    assert_eq!(failures, [None, None, Some(ToolFailure::TooManyCalls)]);
}

#[tokio::test]
async fn speech_cancels_only_the_calls_that_opted_in() {
    let mut lab = Lab::with_shop().await;
    let call = lab.call(Some("shop")).await;
    let mut running = call
        .tools
        .turn()
        .start(vec![slow("a").cancel_on_speech(true), slow("b")]);
    running.cancel_on_speech();
    assert_eq!(
        lab.completions(1).await,
        [("a".into(), ToolOutcomeKind::Cancelled)]
    );
    running.cancel_on_speech();
    lab.release.add_permits(1);
    let results = soon(running.results()).await;
    assert_eq!(results[0].outcome, ToolOutcome::Cancelled);
    assert_eq!(results[1].outcome, completed("shop"));
    running.cancel_on_speech();
    assert_eq!(soon(running.results()).await, results);
}

#[tokio::test]
async fn dropping_running_tools_cancels_them() {
    let mut lab = Lab::with_shop().await;
    let call = lab.call(Some("shop")).await;
    let running = call.tools.turn().start(vec![slow("a"), slow("b")]);
    lab.next_started().await;
    drop(running);
    assert_eq!(
        lab.completions(2).await,
        [
            ("a".into(), ToolOutcomeKind::Cancelled),
            ("b".into(), ToolOutcomeKind::Cancelled)
        ]
    );
    lab.assert_no_more_completions().await;
}

#[derive(Clone, Copy, Debug)]
enum End {
    Hangup,
    EndSession,
    HangupWhileHeld,
    AgentFinishes,
}

#[tokio::test]
async fn however_the_call_ends_each_running_call_is_cancelled_once() {
    for end in [
        End::Hangup,
        End::EndSession,
        End::HangupWhileHeld,
        End::AgentFinishes,
    ] {
        let mut lab = Lab::with_shop().await;
        let call = lab.call(Some("shop")).await;
        let mut kept = call.tools.turn().start(vec![quick("a"), slow("b")]);
        lab.next_started().await;
        lab.next_started().await;
        assert_eq!(lab.completions(1).await[0].0, "a", "{end:?}");

        match end {
            End::Hangup => lab
                .orchestrator
                .end_connection(call.connection.clone(), EndReason::Normal)
                .await
                .expect("hang up"),
            End::EndSession => {
                let report = lab
                    .orchestrator
                    .end_session(call.session.clone(), EndReason::Normal)
                    .await
                    .expect("end session");
                assert!(report.finalized);
            }
            End::HangupWhileHeld => {
                lab.orchestrator
                    .hold(call.connection.clone())
                    .await
                    .expect("hold");
                lab.orchestrator
                    .end_connection(call.connection.clone(), EndReason::Normal)
                    .await
                    .expect("hang up");
            }
            End::AgentFinishes => lab.finish.notify_one(),
        }

        // Reported without anyone waiting for the results.
        assert_eq!(
            lab.completions(1).await,
            [("b".into(), ToolOutcomeKind::Cancelled)],
            "{end:?}"
        );
        let results = soon(kept.results()).await;
        assert_eq!(results[0].outcome, completed("shop"), "{end:?}");
        assert_eq!(results[1].outcome, ToolOutcome::Cancelled, "{end:?}");

        // The runner outlives the session but starts nothing for it.
        let late = soon(call.tools.turn().start(vec![quick("late")]).results()).await;
        assert_eq!(late[0].outcome, ToolOutcome::Cancelled, "{end:?}");
        assert!(lab.started.try_recv().is_err(), "{end:?}");
    }
}

/// A "hang up" tool: ends the Session of the call it runs for.
struct HangUp {
    orchestrator: Weak<Orchestrator>,
    session: SessionId,
    started: mpsc::UnboundedSender<()>,
}

#[async_trait]
impl ToolExecutor for HangUp {
    async fn call(&self, _: &ToolContext, _: &ToolCall) -> ToolOutcome {
        let _ = self.started.send(());
        if let Some(orchestrator) = self.orchestrator.upgrade() {
            let _ = orchestrator
                .end_session(self.session.clone(), EndReason::Normal)
                .await;
        }
        ToolOutcome::Completed("hung up".into())
    }
}

/// The tool waits for its own agent to end, which waits for the tool. That
/// must settle at once, and every other agent in the Session ends too.
#[tokio::test]
async fn an_agents_tool_can_end_its_own_session() {
    let mut lab = Lab::with_shop().await;
    let call = lab.call(Some("shop")).await;
    let colleague = lab.join(&call.session, Some("shop")).await;
    let (started, mut hanging_up) = mpsc::unbounded_channel();
    lab.adapter
        .register_tools(
            &lab.orchestrator,
            "hang-up",
            Arc::new(HangUp {
                orchestrator: Arc::downgrade(&lab.orchestrator),
                session: call.session.clone(),
                started,
            }),
            Some(NEVER),
        )
        .expect("valid name");
    let agent = lab.join(&call.session, Some("hang-up")).await;

    let begun = std::time::Instant::now();
    let mut running = agent.tools.turn().start(vec![slow("bye")]);
    soon(hanging_up.recv()).await.expect("the tool runs");
    soon(running.results()).await;
    for connection in [&agent.connection, &call.connection, &colleague.connection] {
        soon(async {
            while lab.orchestrator.connection_transport(connection).is_ok() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
    }
    assert!(
        begun.elapsed() < Duration::from_secs(3),
        "nothing waited for a time limit: {:?}",
        begun.elapsed()
    );
    let session = lab.orchestrator.session(&call.session).expect("kept");
    assert_eq!(
        session.read().expect("session lock").state,
        rvoip_core::session::SessionState::Ended
    );
}

#[tokio::test]
async fn a_drain_cancels_running_calls() {
    let mut lab = Lab::with_shop().await;
    let call = lab.call(Some("shop")).await;
    let mut kept = call.tools.turn().start(vec![slow("a")]);
    lab.next_started().await;
    lab.adapter.drain(DEADLINE).await.expect("drain");
    assert_eq!(
        lab.completions(1).await,
        [("a".into(), ToolOutcomeKind::Cancelled)]
    );
    assert_eq!(
        soon(kept.results()).await[0].outcome,
        ToolOutcome::Cancelled
    );
}

/// An adapter used without registering it, so that dropping it is what ends
/// the call.
#[tokio::test]
async fn dropping_the_adapter_cancels_running_calls() {
    let mut lab = Lab::with_shop().await;
    let (tools_sender, mut tools) = mpsc::unbounded_channel();
    let (_ask, ask) = mpsc::unbounded_channel();
    let adapter = InProcessAiAdapter::new(
        InProcessAiConfig::default(),
        Arc::new(Agent {
            tools: tools_sender,
            ask: Arc::new(tokio::sync::Mutex::new(ask)),
            answers: mpsc::unbounded_channel().0,
            finish: Arc::new(Notify::new()),
        }),
    )
    .expect("valid adapter");
    adapter
        .register_tools(
            &lab.orchestrator,
            "shop",
            Arc::new(Shop {
                label: "shop",
                started: lab.started_sender.clone(),
                release: Arc::clone(&lab.release),
            }),
            Some(NEVER),
        )
        .expect("valid name");
    let _events = adapter.subscribe_events();
    let handle = adapter
        .originate(
            OriginateRequest::new(
                SessionId::new(),
                ParticipantId::new(),
                "assistant",
                Direction::Outbound,
                CapabilityDescriptor {
                    audio_codecs: vec![InProcessAiConfig::default().codec],
                    ..CapabilityDescriptor::default()
                },
            )
            .with_transport(Transport::InProcessAi)
            .with_context(AiOriginateContext {
                providers: AiProviderReferences {
                    tools: Some("shop".into()),
                    ..AiProviderReferences::default()
                },
                ..AiOriginateContext::default()
            }),
        )
        .await
        .expect("originate");
    adapter
        .activate_outbound(handle.connection.id.clone())
        .await
        .expect("activate");
    let runner = soon(tools.recv()).await.expect("session runs");
    let mut kept = runner.turn().start(vec![slow("a")]);
    lab.next_started().await;
    drop(adapter);
    assert_eq!(
        soon(kept.results()).await[0].outcome,
        ToolOutcome::Cancelled
    );
}

#[tokio::test]
async fn registered_tools_keep_neither_the_orchestrator_nor_the_adapter_alive() {
    let mut lab = Lab::with_shop().await;
    let call = lab.call(Some("shop")).await;
    let mut kept = call.tools.turn().start(vec![slow("a")]);
    lab.next_started().await;

    let Lab {
        orchestrator,
        adapter,
        ..
    } = lab;
    let orchestrator_probe: Weak<Orchestrator> = Arc::downgrade(&orchestrator);
    let adapter_probe: Weak<InProcessAiAdapter> = Arc::downgrade(&adapter);
    drop(orchestrator);
    drop(adapter);
    soon(async {
        while orchestrator_probe.strong_count() + adapter_probe.strong_count() > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;

    // What the agent kept still answers.
    assert_eq!(
        soon(kept.results()).await[0].outcome,
        ToolOutcome::Cancelled
    );
    let late = soon(call.tools.turn().start(vec![quick("b")]).results()).await;
    assert_eq!(late[0].outcome, ToolOutcome::Cancelled);
}

#[tokio::test]
async fn debug_output_shows_no_tool_content() {
    let mut lab = Lab::with_shop().await;
    let call = lab.call(Some("shop")).await;
    let mut turn = call.tools.turn();
    let running = turn.start(vec![ToolCall::new(
        "a",
        "secret_tool",
        serde_json::json!({ "pin": "secret_value" }),
    )]);
    let shown = format!("{:?} {turn:?} {running:?}", call.tools);
    assert!(!shown.contains("secret"), "{shown}");
}
