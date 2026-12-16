//! Tools an AI agent asks for, and the application code that runs them.

use crate::ids::{AiAttachmentId, ConnectionId, ConversationId, ParticipantId, SessionId};
use async_trait::async_trait;
use serde_json::Value;
use std::fmt;

/// The most calls one [`DialogAction::CallTools`](super::DialogAction::CallTools)
/// can run. Further ones fail as [`ToolFailure::TooManyCalls`].
pub const MAX_TOOL_CALLS: usize = 16;

/// How many times in a row an agent can ask for tools before it answers one
/// caller input. Calls in the next round fail as
/// [`ToolFailure::TooManyRounds`].
pub const MAX_TOOL_ROUNDS: usize = 8;

/// The largest arguments, and the largest result, of one call, as JSON text.
pub const MAX_TOOL_PAYLOAD_BYTES: usize = 64 * 1024;

/// Something to say to the caller.
///
/// `Debug` reports the size of the text, never its content.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Speech {
    pub text: String,
    pub voice: Option<String>,
}

impl Speech {
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            voice: None,
        }
    }

    #[must_use]
    pub fn with_voice(mut self, voice: impl Into<String>) -> Self {
        self.voice = Some(voice.into());
        self
    }
}

impl fmt::Debug for Speech {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Speech")
            .field("text_present", &!self.text.is_empty())
            .field("text_bytes", &self.text.len())
            .field("voice_present", &self.voice.is_some())
            .finish()
    }
}

/// One tool call an agent asks for.
///
/// `Debug` never prints the ID, name or arguments.
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub struct ToolCall {
    /// Names this call in its [`ToolResult`] and in events. Usually the ID the
    /// model gave it. Make it unique within one action, and keep caller data
    /// out of it: unlike the name and arguments, it is in events by default.
    pub id: String,
    pub name: String,
    pub arguments: Value,
    /// Cancel this call when the caller speaks. See [`Self::cancel_on_speech`].
    pub cancel_on_speech: bool,
}

impl ToolCall {
    #[must_use]
    pub fn new(id: impl Into<String>, name: impl Into<String>, arguments: Value) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            arguments,
            cancel_on_speech: false,
        }
    }

    /// Cancel this call when the caller speaks before it has finished. An
    /// in-process agent says when that is. For a
    /// lookup whose answer is then no longer wanted. Off by default, so that
    /// "okay" does not abandon a booking. A keypress does not cancel it.
    #[must_use]
    pub fn cancel_on_speech(mut self, cancel: bool) -> Self {
        self.cancel_on_speech = cancel;
        self
    }
}

impl fmt::Debug for ToolCall {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ToolCall")
            .field("id_bytes", &self.id.len())
            .field("name_bytes", &self.name.len())
            .field("cancel_on_speech", &self.cancel_on_speech)
            .finish_non_exhaustive()
    }
}

/// Why a tool call has the outcome [`ToolOutcome::Failed`]. A fixed category
/// without content.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ToolFailure {
    /// The tool itself reported the failure.
    Tool,
    /// The tool panicked.
    Panicked,
    /// The application attached the agent without a [`ToolExecutor`].
    NoExecutor,
    /// The action had more than [`MAX_TOOL_CALLS`] calls, or that many calls of
    /// an in-process agent were already running.
    TooManyCalls,
    /// The agent asked for tools more than [`MAX_TOOL_ROUNDS`] times in a row.
    TooManyRounds,
    /// The arguments exceed [`MAX_TOOL_PAYLOAD_BYTES`].
    ArgumentsTooLarge,
    /// The result or failure message exceeds [`MAX_TOOL_PAYLOAD_BYTES`]. The
    /// tool did run.
    ResultTooLarge,
}

impl ToolFailure {
    /// Stable lowercase name, used by the cross-crate projection.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tool => "tool",
            Self::Panicked => "panicked",
            Self::NoExecutor => "no_executor",
            Self::TooManyCalls => "too_many_calls",
            Self::TooManyRounds => "too_many_rounds",
            Self::ArgumentsTooLarge => "arguments_too_large",
            Self::ResultTooLarge => "result_too_large",
        }
    }

    /// What rvoip tells the agent about a failure it decided itself.
    fn message(self) -> &'static str {
        match self {
            Self::Tool => "the tool failed",
            Self::Panicked => "the tool stopped unexpectedly",
            Self::NoExecutor => "no tools are available",
            Self::TooManyCalls => "too many tool calls at once; this one was not run",
            Self::TooManyRounds => "too many tool calls in a row; answer without tools",
            Self::ArgumentsTooLarge => "the arguments are too large; the tool was not run",
            Self::ResultTooLarge => "the tool ran, but its result is too large",
        }
    }
}

/// How a tool call ended.
///
/// `Debug` never prints the result or message.
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub enum ToolOutcome {
    /// The tool's result.
    Completed(Value),
    /// The call failed. `message` is for the agent, which may tell the caller.
    Failed {
        failure: ToolFailure,
        message: String,
    },
    /// The call ran out of time. It may still have taken effect.
    TimedOut,
    /// The caller spoke, and the call had opted in to
    /// [`ToolCall::cancel_on_speech`]. It may still have taken effect.
    Cancelled,
}

impl ToolOutcome {
    /// A failure the tool reports, with a message for the agent.
    #[must_use]
    pub fn failed(message: impl Into<String>) -> Self {
        Self::Failed {
            failure: ToolFailure::Tool,
            message: message.into(),
        }
    }

    #[must_use]
    pub fn kind(&self) -> ToolOutcomeKind {
        match self {
            Self::Completed(_) => ToolOutcomeKind::Completed,
            Self::Failed { failure, .. } => ToolOutcomeKind::Failed(*failure),
            Self::TimedOut => ToolOutcomeKind::TimedOut,
            Self::Cancelled => ToolOutcomeKind::Cancelled,
        }
    }
}

impl From<ToolFailure> for ToolOutcome {
    fn from(failure: ToolFailure) -> Self {
        Self::Failed {
            failure,
            message: failure.message().into(),
        }
    }
}

impl fmt::Debug for ToolOutcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.kind().fmt(formatter)
    }
}

/// [`ToolOutcome`] without content, as events report it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ToolOutcomeKind {
    Completed,
    Failed(ToolFailure),
    TimedOut,
    Cancelled,
}

impl ToolOutcomeKind {
    /// Stable lowercase name, used by the cross-crate projection:
    /// `completed`, `failed`, `timed_out` or `cancelled`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed(_) => "failed",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
        }
    }

    /// The failure category when the call failed, otherwise `None`.
    pub fn failure(self) -> Option<ToolFailure> {
        match self {
            Self::Failed(failure) => Some(failure),
            _ => None,
        }
    }
}

/// The one result of a [`ToolCall`], given to
/// [`DialogSession::on_tool_results`](super::DialogSession::on_tool_results).
///
/// `Debug` never prints the ID, name or content.
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub struct ToolResult {
    /// [`ToolCall::id`].
    pub call_id: String,
    /// [`ToolCall::name`].
    pub name: String,
    pub outcome: ToolOutcome,
}

impl ToolResult {
    #[must_use]
    pub fn new(call_id: impl Into<String>, name: impl Into<String>, outcome: ToolOutcome) -> Self {
        Self {
            call_id: call_id.into(),
            name: name.into(),
            outcome,
        }
    }
}

impl fmt::Debug for ToolResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ToolResult")
            .field("outcome", &self.outcome)
            .finish_non_exhaustive()
    }
}

/// Which call a tool runs for.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ToolContext {
    /// The Connection the agent is attached to, or an in-process agent's own.
    pub connection_id: ConnectionId,
    /// The `attach_ai` attachment, when the agent has one.
    pub attachment_id: Option<AiAttachmentId>,
    /// `None` when the Connection is not bound to a Session.
    pub session_id: Option<SessionId>,
    /// The Conversation of `session_id`.
    pub conversation_id: Option<ConversationId>,
    /// The agent's own Participant in `session_id`.
    pub agent: Option<ParticipantId>,
}

impl ToolContext {
    /// A context with only the Connection; set the other fields directly.
    #[must_use]
    pub fn new(connection_id: ConnectionId) -> Self {
        Self {
            connection_id,
            attachment_id: None,
            session_id: None,
            conversation_id: None,
            agent: None,
        }
    }
}

/// Runs the tools an agent asks for.
///
/// One executor can serve many calls. The calls of one action run at the same
/// time, each on its own task.
#[async_trait]
pub trait ToolExecutor: Send + Sync {
    /// Run `call`. The agent chose its name and arguments, possibly from what
    /// the caller said, so validate both.
    ///
    /// The returned future is dropped at an await point when the call runs out
    /// of time, is cancelled, or its attachment ends. rvoip never retries.
    async fn call(&self, context: &ToolContext, call: &ToolCall) -> ToolOutcome;
}

/// Whether `value` fits in [`MAX_TOOL_PAYLOAD_BYTES`] as JSON text. Stops
/// counting once it does not.
#[must_use]
pub fn tool_payload_fits(value: &Value) -> bool {
    struct Room(usize);
    impl std::io::Write for Room {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(bytes.len())
                .ok_or(std::io::ErrorKind::FileTooLarge)?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Room(MAX_TOOL_PAYLOAD_BYTES), value).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_diagnostics_never_render_content() {
        const CANARY: &str = "tool-canary";
        let call = ToolCall::new(CANARY, CANARY, serde_json::json!({ CANARY: CANARY }));
        let completed = ToolOutcome::Completed(CANARY.into());
        for debug in [
            format!("{:?}", Speech::new(CANARY).with_voice(CANARY)),
            format!("{call:?}"),
            format!("{completed:?}"),
            format!("{:?}", ToolOutcome::failed(CANARY)),
            format!("{:?}", ToolResult::new(CANARY, CANARY, completed)),
            format!(
                "{:?}",
                super::super::DialogAction::CallTools {
                    calls: vec![call],
                    say: Some(Speech::new(CANARY)),
                }
            ),
        ] {
            assert!(!debug.contains(CANARY), "tool content leaked: {debug}");
        }
    }

    #[test]
    fn the_payload_limit_counts_json_text() {
        // Two quotes around the text.
        let text = |bytes| Value::from("x".repeat(bytes));
        assert!(tool_payload_fits(&text(MAX_TOOL_PAYLOAD_BYTES - 2)));
        assert!(!tool_payload_fits(&text(MAX_TOOL_PAYLOAD_BYTES - 1)));
    }
}
