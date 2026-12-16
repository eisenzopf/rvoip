//! Runs the tool calls an AI attachment's dialog session asks for.
//!
//! Nothing here exists until a session returns `DialogAction::CallTools`. Tool
//! names, arguments and results may hold caller data: nothing in this module
//! logs them.

use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use chrono::Utc;
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::Instant;

use crate::ai_activity::sanitize_tool_name;
use crate::harness::{
    tool_payload_fits, ToolCall, ToolContext, ToolExecutor, ToolFailure, ToolOutcome, ToolResult,
    MAX_TOOL_CALLS, MAX_TOOL_PAYLOAD_BYTES,
};
use crate::ids::{ParticipantId, SessionId};
use crate::orchestrator::Orchestrator;
use crate::Event;

/// The calls of one action. Each ends with exactly one outcome and one
/// [`Event::AiToolCompleted`]; dropping the batch cancels what still runs.
pub(crate) struct ToolBatch {
    orchestrator: Arc<Orchestrator>,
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
}

impl ToolBatch {
    /// Start every call that is within the limits; the others fail at once.
    /// `too_many_rounds` fails them all. `spoken` says the caller has already
    /// spoken, so calls that speech cancels are not started.
    pub(crate) fn start(
        orchestrator: Arc<Orchestrator>,
        context: ToolContext,
        executor: Option<&Arc<dyn ToolExecutor>>,
        calls: Vec<ToolCall>,
        limit: Duration,
        too_many_rounds: bool,
        spoken: bool,
    ) -> Self {
        let started = Instant::now();
        // A limit too long to represent means none; thirty years will do.
        let deadline = started
            .checked_add(limit)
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
            });
            let executor = match executor {
                _ if too_many_rounds => Err(ToolFailure::TooManyRounds.into()),
                _ if index >= MAX_TOOL_CALLS => Err(ToolFailure::TooManyCalls.into()),
                None => Err(ToolFailure::NoExecutor.into()),
                Some(_) if !fits => Err(ToolFailure::ArgumentsTooLarge.into()),
                Some(_) if spoken && call.cancel_on_speech => Err(ToolOutcome::Cancelled),
                Some(executor) => Ok(Arc::clone(executor)),
            };
            let executor = match executor {
                Ok(executor) => executor,
                Err(outcome) => {
                    batch.settle(index, outcome);
                    continue;
                }
            };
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
        self.unsettled -= 1;
        let Some((session_id, participant_id)) = self.agent() else {
            return;
        };
        let call = &self.calls[index];
        let content = self.orchestrator.ai_activity_content();
        self.orchestrator.emit(Event::AiToolCompleted {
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
        let Some((session_id, participant_id)) = self.agent() else {
            return;
        };
        let content = self.orchestrator.ai_activity_content();
        self.orchestrator.emit(Event::AiToolIntent {
            session_id,
            participant_id,
            connection_id: self.context.connection_id.clone(),
            call_id: identifier(&call.id),
            tool_name: content.then(|| identifier(&call.name)).flatten(),
            arguments: (content && fits).then(|| call.arguments.to_string()),
            at: Utc::now(),
        });
    }

    /// Who the events are about. Without a Session there is no Participant to
    /// attribute them to, and none are sent.
    fn agent(&self) -> Option<(SessionId, ParticipantId)> {
        self.context
            .session_id
            .clone()
            .zip(self.context.agent.clone())
    }
}

impl Drop for ToolBatch {
    fn drop(&mut self) {
        // The attachment ended first. `running` aborts its tasks as it drops.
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
