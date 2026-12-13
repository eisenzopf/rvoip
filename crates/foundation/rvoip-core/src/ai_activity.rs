//! Provider-neutral reports of what an AI provider observed on a call: who
//! started or stopped speaking, what was said, and which tool the agent asked
//! for. Reported with [`crate::Orchestrator::report_ai_activity`] and
//! published as [`crate::Event::AiSpeechStarted`],
//! [`crate::Event::AiSpeechStopped`], [`crate::Event::AiTranscript`] and
//! [`crate::Event::AiToolIntent`].

use std::fmt;

use crate::ids::ConnectionId;

/// The longest tool name carried on [`crate::Event::AiToolIntent`]. A longer
/// name, or one with characters outside `A-Z a-z 0-9 _ - .`, is dropped.
pub const MAX_AI_TOOL_NAME_BYTES: usize = 128;

/// One observation from an AI provider, for
/// [`crate::Orchestrator::report_ai_activity`].
///
/// `source` is the AI provider's own Connection. `speaker` is the Connection
/// whose Participant the observation is about: the AI's own Connection for
/// the agent, or the caller's Connection for the person on the call. Both
/// must be in the same Session. Content (transcript text, tool arguments) is
/// kept only when the application opted in with
/// [`crate::Orchestrator::set_ai_activity_content`].
#[derive(Clone)]
#[non_exhaustive]
pub struct AiActivityReport {
    pub(crate) source: ConnectionId,
    pub(crate) speaker: ConnectionId,
    pub(crate) kind: AiActivityKind,
}

#[derive(Clone)]
pub(crate) enum AiActivityKind {
    SpeechStarted,
    SpeechStopped,
    Transcript {
        is_final: bool,
        text: String,
    },
    ToolIntent {
        tool_name: Option<String>,
        arguments: Option<String>,
    },
}

impl AiActivityReport {
    /// The speaker started speaking.
    pub fn speech_started(source: ConnectionId, speaker: ConnectionId) -> Self {
        Self {
            source,
            speaker,
            kind: AiActivityKind::SpeechStarted,
        }
    }

    /// The speaker stopped speaking.
    pub fn speech_stopped(source: ConnectionId, speaker: ConnectionId) -> Self {
        Self {
            source,
            speaker,
            kind: AiActivityKind::SpeechStopped,
        }
    }

    /// A partial (`is_final == false`) or final transcript of the speaker.
    pub fn transcript(
        source: ConnectionId,
        speaker: ConnectionId,
        is_final: bool,
        text: impl Into<String>,
    ) -> Self {
        Self {
            source,
            speaker,
            kind: AiActivityKind::Transcript {
                is_final,
                text: text.into(),
            },
        }
    }

    /// The agent on `source` asked for a tool. `arguments` is the provider's
    /// serialized argument object, when it sent one.
    pub fn tool_intent(
        source: ConnectionId,
        tool_name: Option<String>,
        arguments: Option<String>,
    ) -> Self {
        Self {
            speaker: source.clone(),
            source,
            kind: AiActivityKind::ToolIntent {
                tool_name,
                arguments,
            },
        }
    }
}

impl fmt::Debug for AiActivityReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match &self.kind {
            AiActivityKind::SpeechStarted => "speech_started",
            AiActivityKind::SpeechStopped => "speech_stopped",
            AiActivityKind::Transcript { .. } => "transcript",
            AiActivityKind::ToolIntent { .. } => "tool_intent",
        };
        formatter
            .debug_struct("AiActivityReport")
            .field("source", &self.source)
            .field("speaker", &self.speaker)
            .field("kind", &kind)
            .finish()
    }
}

/// A tool name, if it is a plain identifier within the bound.
pub(crate) fn sanitize_tool_name(name: Option<String>) -> Option<String> {
    name.filter(|name| {
        !name.is_empty()
            && name.len() <= MAX_AI_TOOL_NAME_BYTES
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    })
}
