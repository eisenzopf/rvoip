//! Runs the tool calls an AI agent asks for: an `attach_ai` agent through
//! `DialogAction::CallTools`, and an in-process agent through [`ToolRunner`].
//!
//! Nothing here runs until an agent asks for a tool. Tool names, arguments and
//! results may hold caller data: nothing in this module logs them.

use std::fmt;
use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Weak};
use std::task::Poll;
use std::time::Duration;

use chrono::Utc;
use tokio::sync::{oneshot, Notify, OwnedSemaphorePermit, Semaphore};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::ai_activity::sanitize_tool_name;
use crate::harness::{
    tool_payload_fits, ToolCall, ToolContext, ToolExecutor, ToolFailure, ToolOutcome, ToolResult,
    MAX_TOOL_CALLS, MAX_TOOL_PAYLOAD_BYTES, MAX_TOOL_ROUNDS,
};
use crate::ids::{ConnectionId, ParticipantId, SessionId};
use crate::orchestrator::Orchestrator;
use crate::Event;

/// The calls of one action. Each ends with exactly one outcome and one
/// [`Event::AiToolCompleted`]; dropping the batch cancels what still runs.
pub(crate) struct ToolBatch {
    orchestrator: Weak<Orchestrator>,
    context: Arc<ToolContext>,
    calls: Vec<Pending>,
    running: JoinSet<(usize, ToolOutcome)>,
    unsettled: usize,
    started: Instant,
    deadline: Instant,
}

struct Pending {
    id: String,
    name: String,
    /// Set while the call runs and speech may cancel it.
    cancel_on_speech: Option<AbortHandle>,
    outcome: Option<ToolOutcome>,
    /// Held until the call has its outcome.
    slot: Option<OwnedSemaphorePermit>,
}

/// What the calls of one action run with, and what keeps them from running.
pub(crate) struct ToolRules<'a> {
    pub(crate) executor: Option<&'a Arc<dyn ToolExecutor>>,
    /// The time limit of each call.
    pub(crate) limit: Duration,
    /// Refuse every call.
    pub(crate) too_many_rounds: bool,
    /// The caller has already spoken, so do not start what speech cancels.
    pub(crate) spoken: bool,
    /// The agent's session has ended, so start nothing.
    pub(crate) ended: bool,
    /// Bounds the calls that run at once across actions.
    pub(crate) slots: Option<&'a Arc<Semaphore>>,
}

impl ToolBatch {
    /// Start every call that `rules` allow; the others end at once.
    pub(crate) fn start(
        orchestrator: Weak<Orchestrator>,
        context: ToolContext,
        calls: Vec<ToolCall>,
        rules: &ToolRules<'_>,
    ) -> Self {
        let started = Instant::now();
        // A limit too long to represent means none; thirty years will do.
        let deadline = started
            .checked_add(rules.limit)
            .unwrap_or_else(|| started + Duration::from_secs(30 * 365 * 86_400));
        let mut batch = Self {
            orchestrator,
            context: Arc::new(context),
            unsettled: calls.len(),
            calls: Vec::with_capacity(calls.len()),
            running: JoinSet::new(),
            started,
            deadline,
        };
        for (index, call) in calls.into_iter().enumerate() {
            let fits = tool_payload_fits(&call.arguments);
            batch.report_intent(&call, fits);
            batch.calls.push(Pending {
                id: call.id.clone(),
                name: call.name.clone(),
                cancel_on_speech: None,
                outcome: None,
                slot: None,
            });
            let executor = match rules.executor {
                _ if rules.ended => Err(ToolOutcome::Cancelled),
                _ if rules.too_many_rounds => Err(ToolFailure::TooManyRounds.into()),
                _ if index >= MAX_TOOL_CALLS => Err(ToolFailure::TooManyCalls.into()),
                None => Err(ToolFailure::NoExecutor.into()),
                Some(_) if !fits => Err(ToolFailure::ArgumentsTooLarge.into()),
                Some(_) if rules.spoken && call.cancel_on_speech => Err(ToolOutcome::Cancelled),
                Some(executor) => Ok(Arc::clone(executor)),
            };
            let executor = match executor {
                Ok(executor) => executor,
                Err(outcome) => {
                    batch.settle(index, outcome);
                    continue;
                }
            };
            if let Some(slots) = rules.slots {
                let Ok(slot) = Arc::clone(slots).try_acquire_owned() else {
                    batch.settle(index, ToolFailure::TooManyCalls.into());
                    continue;
                };
                batch.calls[index].slot = Some(slot);
            }
            let cancel_on_speech = call.cancel_on_speech;
            let context = Arc::clone(&batch.context);
            let task = batch.running.spawn(async move {
                let outcome = run(&*executor, &context, &call).await;
                // Only a tool that blocks its thread gets here too late;
                // others are dropped at the deadline.
                if Instant::now() >= deadline {
                    metrics::counter!("rvoip_ai_tool_late_results_total").increment(1);
                    return (index, ToolOutcome::TimedOut);
                }
                (index, outcome)
            });
            if cancel_on_speech {
                batch.calls[index].cancel_on_speech = Some(task);
            }
        }
        batch
    }

    /// Whether every call has its outcome.
    pub(crate) fn is_settled(&self) -> bool {
        self.unsettled == 0
    }

    /// Whether a running call would be cancelled by speech.
    pub(crate) fn listens_for_speech(&self) -> bool {
        self.calls
            .iter()
            .any(|call| call.cancel_on_speech.is_some())
    }

    /// Wait for the next outcome, or for the time limit. Cancel safe.
    pub(crate) async fn progress(&mut self) {
        tokio::select! {
            // A result that came in time counts even at the deadline.
            biased;
            joined = self.running.join_next(), if !self.running.is_empty() => {
                // An error is a call that was cancelled, and settled then.
                if let Some(Ok((index, outcome))) = joined {
                    self.settle(index, outcome);
                }
            }
            _ = tokio::time::sleep_until(self.deadline) => {
                self.running.abort_all();
                self.settle_rest(&ToolOutcome::TimedOut);
            }
        }
    }

    /// The caller spoke: cancel the calls that opted in.
    pub(crate) fn cancel_on_speech(&mut self) {
        for index in 0..self.calls.len() {
            if let Some(task) = self.calls[index].cancel_on_speech.take() {
                task.abort();
                self.settle(index, ToolOutcome::Cancelled);
            }
        }
    }

    /// The agent's session ended: cancel every call without an outcome.
    fn cancel(&mut self) {
        self.running.abort_all();
        self.settle_rest(&ToolOutcome::Cancelled);
    }

    /// Every result, in the order of the calls. Call once settled.
    pub(crate) fn into_results(mut self) -> Vec<ToolResult> {
        std::mem::take(&mut self.calls)
            .into_iter()
            .filter_map(|call| Some(ToolResult::new(call.id, call.name, call.outcome?)))
            .collect()
    }

    /// Cancel what still runs, and wait until it has been dropped.
    pub(crate) async fn shutdown(mut self) {
        self.running.shutdown().await;
    }

    fn settle_rest(&mut self, outcome: &ToolOutcome) {
        for index in 0..self.calls.len() {
            self.settle(index, outcome.clone());
        }
    }

    /// Record and report an outcome, unless the call already has one.
    fn settle(&mut self, index: usize, outcome: ToolOutcome) {
        let call = &mut self.calls[index];
        if call.outcome.is_some() {
            return;
        }
        let kind = outcome.kind();
        call.outcome = Some(outcome);
        call.cancel_on_speech = None;
        call.slot = None;
        self.unsettled -= 1;
        let Some((orchestrator, session_id, participant_id)) = self.agent() else {
            return;
        };
        let call = &self.calls[index];
        let content = orchestrator.ai_activity_content();
        orchestrator.emit(Event::AiToolCompleted {
            session_id,
            participant_id,
            connection_id: self.context.connection_id.clone(),
            call_id: identifier(&call.id),
            tool_name: content.then(|| identifier(&call.name)).flatten(),
            outcome: kind,
            duration_ms: u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
            at: Utc::now(),
        });
    }

    fn report_intent(&self, call: &ToolCall, fits: bool) {
        let Some((orchestrator, session_id, participant_id)) = self.agent() else {
            return;
        };
        let content = orchestrator.ai_activity_content();
        orchestrator.emit(Event::AiToolIntent {
            session_id,
            participant_id,
            connection_id: self.context.connection_id.clone(),
            call_id: identifier(&call.id),
            tool_name: content.then(|| identifier(&call.name)).flatten(),
            arguments: (content && fits).then(|| call.arguments.to_string()),
            at: Utc::now(),
        });
    }

    /// Who the events are about, and where to send them. Without a Session
    /// there is no Participant to attribute them to, and none are sent.
    fn agent(&self) -> Option<(Arc<Orchestrator>, SessionId, ParticipantId)> {
        Some((
            self.orchestrator.upgrade()?,
            self.context.session_id.clone()?,
            self.context.agent.clone()?,
        ))
    }
}

impl Drop for ToolBatch {
    fn drop(&mut self) {
        // The agent's session ended first. `running` aborts its tasks as it drops.
        if self.unsettled > 0 {
            self.settle_rest(&ToolOutcome::Cancelled);
        }
    }
}

/// `text` if it is a plain identifier that events can carry.
fn identifier(text: &str) -> Option<String> {
    sanitize_tool_name(Some(text.to_owned()))
}

/// Run one call, turning a panic or an oversized result into a failure.
async fn run(executor: &dyn ToolExecutor, context: &ToolContext, call: &ToolCall) -> ToolOutcome {
    // Called inside the future, so that an executor that panics before it
    // returns one is caught as well.
    let mut running = std::pin::pin!(async { executor.call(context, call).await });
    let outcome = std::future::poll_fn(|cx| {
        catch_unwind(AssertUnwindSafe(|| running.as_mut().poll(cx)))
            .unwrap_or_else(|_| Poll::Ready(ToolFailure::Panicked.into()))
    })
    .await;
    let fits = match &outcome {
        ToolOutcome::Completed(result) => tool_payload_fits(result),
        ToolOutcome::Failed { message, .. } => message.len() <= MAX_TOOL_PAYLOAD_BYTES,
        _ => true,
    };
    if fits {
        outcome
    } else {
        ToolFailure::ResultTooLarge.into()
    }
}

/// Runs tools for one in-process agent, with the limits, results and events an
/// `attach_ai` agent's tools have. Clones share the same session.
///
/// Open a [`ToolTurn`] for each caller input and start calls on it.
///
/// - At most [`MAX_TOOL_CALLS`] calls of one session run at a time, whatever
///   turn they belong to. Further ones fail as [`ToolFailure::TooManyCalls`].
/// - When the session ends, in whatever way, the calls that still run are
///   cancelled.
/// - Without an executor every call fails as [`ToolFailure::NoExecutor`].
///   The default runner belongs to no call, so it also sends no events.
#[derive(Clone, Default)]
pub struct ToolRunner {
    /// `None` when the agent has no tools: then nothing is kept for them.
    session: Option<Arc<ToolSession>>,
}

struct ToolSession {
    /// Weak: an agent may keep its runner for longer than the application
    /// keeps its Orchestrator.
    orchestrator: Weak<Orchestrator>,
    connection_id: ConnectionId,
    executor: Option<Arc<dyn ToolExecutor>>,
    limit: Duration,
    ended: CancellationToken,
    slots: Arc<Semaphore>,
}

impl ToolRunner {
    /// A runner for the agent on `connection_id`, which is the agent's own
    /// Connection. Each call may take `limit`. Cancel `ended` when the agent's
    /// session ends. The default runner has no tools.
    #[must_use]
    pub fn new(
        orchestrator: Weak<Orchestrator>,
        connection_id: ConnectionId,
        executor: Option<Arc<dyn ToolExecutor>>,
        limit: Duration,
        ended: CancellationToken,
    ) -> Self {
        Self {
            session: Some(Arc::new(ToolSession {
                orchestrator,
                connection_id,
                executor,
                limit,
                ended,
                slots: Arc::new(Semaphore::new(MAX_TOOL_CALLS)),
            })),
        }
    }

    /// Begin answering one caller input. Each turn counts its own rounds.
    #[must_use]
    pub fn turn(&self) -> ToolTurn {
        ToolTurn {
            runner: self.clone(),
            rounds: 0,
        }
    }
}

impl fmt::Debug for ToolRunner {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let executor = self.session.as_ref().and_then(|s| s.executor.as_ref());
        formatter
            .debug_struct("ToolRunner")
            .field("tools_present", &executor.is_some())
            .finish()
    }
}

/// What an agent does to answer one caller input. From [`ToolRunner::turn`].
///
/// Dropping it has no effect on calls it started.
#[derive(Debug)]
pub struct ToolTurn {
    runner: ToolRunner,
    rounds: usize,
}

impl ToolTurn {
    /// Start `calls`, all at the same time, as the next round of this turn.
    /// After [`MAX_TOOL_ROUNDS`] rounds the calls of every further one fail as
    /// [`ToolFailure::TooManyRounds`]; answer without tools then.
    ///
    /// Call it from within a Tokio runtime.
    pub fn start(&mut self, calls: Vec<ToolCall>) -> RunningTools {
        self.rounds = self.rounds.saturating_add(1);
        let Some(session) = &self.runner.session else {
            let failed = |call: ToolCall| {
                ToolResult::new(call.id, call.name, ToolFailure::NoExecutor.into())
            };
            return RunningTools {
                results: Results::Ready(calls.into_iter().map(failed).collect()),
                spoken: Arc::default(),
                _cancel: None,
            };
        };
        let context = session.orchestrator.upgrade().map_or_else(
            || ToolContext::new(session.connection_id.clone()),
            |orchestrator| orchestrator.agent_tool_context(&session.connection_id),
        );
        let mut batch = ToolBatch::start(
            Weak::clone(&session.orchestrator),
            context,
            calls,
            &ToolRules {
                executor: session.executor.as_ref(),
                limit: session.limit,
                too_many_rounds: self.rounds > MAX_TOOL_ROUNDS,
                spoken: false,
                ended: session.ended.is_cancelled(),
                slots: Some(&session.slots),
            },
        );
        let ended = session.ended.child_token();
        let cancel = ended.clone().drop_guard();
        let spoken = Arc::new(Notify::new());
        let (settled, results) = oneshot::channel();
        // On its own task, so that time limits, events and the end of the
        // session take effect whether or not the agent is waiting.
        tokio::spawn({
            let spoken = Arc::clone(&spoken);
            async move {
                while !batch.is_settled() {
                    tokio::select! {
                        biased;
                        _ = ended.cancelled() => batch.cancel(),
                        _ = spoken.notified() => batch.cancel_on_speech(),
                        _ = batch.progress() => {}
                    }
                }
                let _ = settled.send(batch.into_results());
            }
        });
        RunningTools {
            results: Results::Waiting(results),
            spoken,
            _cancel: Some(cancel),
        }
    }
}

/// Tool calls an in-process agent started with [`ToolTurn::start`].
///
/// They run on their own and do not need to be waited for. A hold does not
/// stop them, and their time limit goes on during one: keep this value while
/// the Connection is held and read the results after it resumes. Dropping it
/// cancels the calls that still run. A call that was cancelled or timed out may
/// still have taken effect.
#[must_use = "dropping it cancels the calls"]
pub struct RunningTools {
    results: Results,
    spoken: Arc<Notify>,
    _cancel: Option<DropGuard>,
}

enum Results {
    Waiting(oneshot::Receiver<Vec<ToolResult>>),
    Ready(Vec<ToolResult>),
}

impl RunningTools {
    /// Wait until every call has ended, and return one result for each, in the
    /// order of the calls. Once the agent's session has ended this returns
    /// promptly, with [`ToolOutcome::Cancelled`] for the calls that still ran.
    ///
    /// Cancel safe: dropping the returned future, for example because a hold
    /// request won a `select!`, loses nothing. Call this again to go on
    /// waiting. Later calls return the same results.
    pub async fn results(&mut self) -> Vec<ToolResult> {
        if let Results::Waiting(results) = &mut self.results {
            // Only a runtime that shuts down ends the task before it sends.
            self.results = Results::Ready(results.await.unwrap_or_default());
        }
        match &self.results {
            Results::Ready(results) => results.clone(),
            Results::Waiting(_) => Vec::new(),
        }
    }

    /// Tell rvoip that the caller spoke, which only the agent can hear. Cancels
    /// the calls that still run and opted in to
    /// [`ToolCall::cancel_on_speech`]; the others go on.
    pub fn cancel_on_speech(&self) {
        self.spoken.notify_one();
    }
}

impl fmt::Debug for RunningTools {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RunningTools")
            .finish_non_exhaustive()
    }
}
