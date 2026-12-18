use crate::adapter::{EndReason, OriginateRequest, RejectReason, TransferTarget};
use crate::capability::CapabilityDescriptor;
use crate::conversation::ConversationPolicy;
use crate::harness::ToolExecutor;
use crate::ids::{
    AiAttachmentId, BridgeId, ConnectionId, ConversationId, ListenerId, ParticipantId, RecordingId,
    SessionId, TenantId,
};
use crate::message::Message;
use crate::participant::{ParticipantKind, ParticipantRole};
use crate::session::SessionMedium;
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

/// Consumer-facing commands dispatched into the [`crate::Orchestrator`]. Each
/// carries `tenant_id` and `correlation_id` for tracing/quotas.
pub enum Command {
    // --- Conversation lifecycle ---
    OpenConversation {
        tenant_id: TenantId,
        policy: ConversationPolicy,
        metadata: HashMap<String, String>,
        correlation_id: String,
    },
    CloseConversation {
        conversation_id: ConversationId,
        force: bool,
        correlation_id: String,
    },

    // --- Session lifecycle ---
    StartSession {
        conversation_id: ConversationId,
        medium: SessionMedium,
        invitees: Vec<ParticipantId>,
        correlation_id: String,
    },
    EndSession {
        session_id: SessionId,
        reason: EndReason,
        correlation_id: String,
    },
    JoinSession {
        session_id: SessionId,
        participant_id: ParticipantId,
        kind: ParticipantKind,
        role: ParticipantRole,
        correlation_id: String,
    },
    LeaveSession {
        session_id: SessionId,
        participant_id: ParticipantId,
        correlation_id: String,
    },

    // --- Connection lifecycle ---
    RouteInboundConnection {
        connection_id: ConnectionId,
        action: InboundAction,
        correlation_id: String,
    },
    OriginateConnection {
        request: OriginateRequest,
        correlation_id: String,
    },
    EndConnection {
        connection_id: ConnectionId,
        reason: EndReason,
        correlation_id: String,
    },

    // --- Bridging ---
    BridgeConnections {
        a: ConnectionId,
        b: ConnectionId,
        correlation_id: String,
    },
    UnbridgeConnections {
        bridge_id: BridgeId,
        correlation_id: String,
    },

    // --- Transfer ---
    TransferConnection {
        connection_id: ConnectionId,
        target: TransferTarget,
        correlation_id: String,
    },

    // --- Per-Connection media control ---
    Hold {
        connection_id: ConnectionId,
        correlation_id: String,
    },
    Resume {
        connection_id: ConnectionId,
        correlation_id: String,
    },
    Mute {
        connection_id: ConnectionId,
        direction: MuteDirection,
        correlation_id: String,
    },
    Unmute {
        connection_id: ConnectionId,
        direction: MuteDirection,
        correlation_id: String,
    },
    SendMessage {
        connection_id: ConnectionId,
        message: Message,
        correlation_id: String,
    },
    SendDtmf {
        connection_id: ConnectionId,
        digits: String,
        duration_ms: u32,
        correlation_id: String,
    },
    PlayAudio {
        connection_id: ConnectionId,
        source: AudioSource,
        correlation_id: String,
    },
    RenegotiateMedia {
        connection_id: ConnectionId,
        capabilities: CapabilityDescriptor,
        correlation_id: String,
    },

    // --- AI / listener attach (AI runtime + recorder taps live in
    //     consumer / rvoip-harness; rvoip-core just carries the command) ---
    AttachAi {
        connection_id: ConnectionId,
        options: AiAttachOptions,
        correlation_id: String,
    },
    AttachListener {
        target: ListenerTarget,
        sink: ListenerSink,
        correlation_id: String,
    },
    Detach {
        attachment: AttachmentRef,
        correlation_id: String,
    },

    // --- Recording / transcription ---
    StartRecording {
        target: RecordingTarget,
        sink: RecordingSink,
        correlation_id: String,
    },
    StopRecording {
        recording_id: RecordingId,
        correlation_id: String,
    },
    PauseRecording {
        recording_id: RecordingId,
        correlation_id: String,
    },
    ResumeRecording {
        recording_id: RecordingId,
        correlation_id: String,
    },
    StartTranscription {
        target: RecordingTarget,
        provider_ref: String,
        correlation_id: String,
    },
    StopTranscription {
        target: RecordingTarget,
        correlation_id: String,
    },
}

impl fmt::Debug for Command {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let variant = match self {
            Self::OpenConversation { .. } => "OpenConversation",
            Self::CloseConversation { .. } => "CloseConversation",
            Self::StartSession { .. } => "StartSession",
            Self::EndSession { .. } => "EndSession",
            Self::JoinSession { .. } => "JoinSession",
            Self::LeaveSession { .. } => "LeaveSession",
            Self::RouteInboundConnection { .. } => "RouteInboundConnection",
            Self::OriginateConnection { .. } => "OriginateConnection",
            Self::EndConnection { .. } => "EndConnection",
            Self::BridgeConnections { .. } => "BridgeConnections",
            Self::UnbridgeConnections { .. } => "UnbridgeConnections",
            Self::TransferConnection { .. } => "TransferConnection",
            Self::Hold { .. } => "Hold",
            Self::Resume { .. } => "Resume",
            Self::Mute { .. } => "Mute",
            Self::Unmute { .. } => "Unmute",
            Self::SendMessage { .. } => "SendMessage",
            Self::SendDtmf { .. } => "SendDtmf",
            Self::PlayAudio { .. } => "PlayAudio",
            Self::RenegotiateMedia { .. } => "RenegotiateMedia",
            Self::AttachAi { .. } => "AttachAi",
            Self::AttachListener { .. } => "AttachListener",
            Self::Detach { .. } => "Detach",
            Self::StartRecording { .. } => "StartRecording",
            Self::StopRecording { .. } => "StopRecording",
            Self::PauseRecording { .. } => "PauseRecording",
            Self::ResumeRecording { .. } => "ResumeRecording",
            Self::StartTranscription { .. } => "StartTranscription",
            Self::StopTranscription { .. } => "StopTranscription",
        };
        formatter
            .debug_struct("Command")
            .field("variant", &variant)
            .finish()
    }
}

/// How to attach an AI agent with
/// [`Orchestrator::attach_ai`](crate::Orchestrator::attach_ai).
///
/// ```
/// use rvoip_core::AiAttachOptions;
///
/// let options = AiAttachOptions::new("support-agent")
///     .with_tts("premium-voice")
///     .with_metadata("customer_tier", "gold");
/// # drop(options);
/// ```
///
/// `Debug` reports how many metadata entries there are, never their content.
#[derive(Clone)]
#[non_exhaustive]
pub struct AiAttachOptions {
    /// The agent's name, reported by
    /// [`Event::AiAttached`](crate::Event::AiAttached). Also the name of the
    /// ASR, TTS and dialog providers, except where one is set separately.
    pub agent: String,
    /// Which version of the agent this is, reported by
    /// [`Event::AiAttached`](crate::Event::AiAttached).
    pub agent_version: Option<String>,
    pub asr: Option<String>,
    pub tts: Option<String>,
    pub dialog: Option<String>,
    /// How long opening the agent's dialog session, and each later call to
    /// it, may take. A goodbye before
    /// [`DialogAction::HangUp`](crate::harness::DialogAction::HangUp) has the
    /// same limit.
    pub dialog_timeout: Duration,
    /// Whether the agent follows the caller's words before an utterance is
    /// final.
    pub partial_results: bool,
    /// Runs the tools the agent asks for.
    pub tools: Option<Arc<dyn ToolExecutor>>,
    /// How long each tool call may take.
    pub tool_timeout: Duration,
    /// Handed to the agent in
    /// [`DialogContext::metadata`](crate::harness::DialogContext::metadata).
    pub metadata: HashMap<String, String>,
}

impl AiAttachOptions {
    /// The dialog timeout unless the application sets one.
    pub const DEFAULT_DIALOG_TIMEOUT: Duration = Duration::from_secs(30);

    /// The limit on one tool call unless the application sets one.
    pub const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(10);

    /// Attach `agent`, using the ASR, TTS and dialog providers registered
    /// under that name.
    #[must_use]
    pub fn new(agent: impl Into<String>) -> Self {
        Self {
            agent: agent.into(),
            agent_version: None,
            asr: None,
            tts: None,
            dialog: None,
            dialog_timeout: Self::DEFAULT_DIALOG_TIMEOUT,
            partial_results: false,
            tools: None,
            tool_timeout: Self::DEFAULT_TOOL_TIMEOUT,
            metadata: HashMap::new(),
        }
    }

    /// Report `version` as the agent's version in
    /// [`Event::AiAttached`](crate::Event::AiAttached). rvoip does not
    /// interpret it.
    #[must_use]
    pub fn with_agent_version(mut self, version: impl Into<String>) -> Self {
        self.agent_version = Some(version.into());
        self
    }

    /// Use the ASR provider registered as `name`.
    #[must_use]
    pub fn with_asr(mut self, name: impl Into<String>) -> Self {
        self.asr = Some(name.into());
        self
    }

    /// Use the TTS provider registered as `name`.
    #[must_use]
    pub fn with_tts(mut self, name: impl Into<String>) -> Self {
        self.tts = Some(name.into());
        self
    }

    /// Use the dialog provider registered as `name`.
    #[must_use]
    pub fn with_dialog(mut self, name: impl Into<String>) -> Self {
        self.dialog = Some(name.into());
        self
    }

    /// End the attachment as
    /// [`AiTerminalOutcome::TimedOut`](crate::AiTerminalOutcome::TimedOut)
    /// when a call to its dialog session takes longer than `timeout`. Opening
    /// the session has the same limit, and fails the attach. A goodbye before
    /// [`DialogAction::HangUp`](crate::harness::DialogAction::HangUp) may take
    /// as long; then the call is hung up anyway. The default is
    /// [`Self::DEFAULT_DIALOG_TIMEOUT`].
    #[must_use]
    pub fn with_dialog_timeout(mut self, timeout: Duration) -> Self {
        self.dialog_timeout = timeout;
        self
    }

    /// Ask the ASR provider for partial results and hand them to
    /// [`DialogSession::on_partial`](crate::harness::DialogSession::on_partial).
    /// The caller can then interrupt a reply as soon as the first words are
    /// recognized. Off by default, because it can add provider cost.
    ///
    /// A provider that sends partial results although they are off still
    /// interrupts replies with them, but none reaches the session.
    #[must_use]
    pub fn with_partial_results(mut self, enabled: bool) -> Self {
        self.partial_results = enabled;
        self
    }

    /// Run the agent's
    /// [`DialogAction::CallTools`](crate::harness::DialogAction::CallTools)
    /// with `tools`. Without this, every tool call fails as
    /// [`ToolFailure::NoExecutor`](crate::harness::ToolFailure::NoExecutor).
    #[must_use]
    pub fn with_tools(mut self, tools: Arc<dyn ToolExecutor>) -> Self {
        self.tools = Some(tools);
        self
    }

    /// Give each tool call at most `timeout`. The default is
    /// [`Self::DEFAULT_TOOL_TIMEOUT`]. Waiting for tools does not count
    /// towards the dialog timeout.
    #[must_use]
    pub fn with_tool_timeout(mut self, timeout: Duration) -> Self {
        self.tool_timeout = timeout;
        self
    }

    /// Add one metadata entry for the agent, replacing one with the same key.
    #[must_use]
    pub fn with_metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.metadata.insert(key.into(), value.into());
        self
    }

    pub(crate) fn asr_name(&self) -> &str {
        self.asr.as_deref().unwrap_or(&self.agent)
    }

    pub(crate) fn tts_name(&self) -> &str {
        self.tts.as_deref().unwrap_or(&self.agent)
    }

    pub(crate) fn dialog_name(&self) -> &str {
        self.dialog.as_deref().unwrap_or(&self.agent)
    }
}

impl fmt::Debug for AiAttachOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AiAttachOptions")
            .field("agent_bytes", &self.agent.len())
            .field("agent_version_present", &self.agent_version.is_some())
            .field("asr_present", &self.asr.is_some())
            .field("tts_present", &self.tts.is_some())
            .field("dialog_present", &self.dialog.is_some())
            .field("dialog_timeout", &self.dialog_timeout)
            .field("partial_results", &self.partial_results)
            .field("tools_present", &self.tools.is_some())
            .field("tool_timeout", &self.tool_timeout)
            .field("metadata_entries", &self.metadata.len())
            .finish()
    }
}

#[derive(Clone)]
pub enum InboundAction {
    Accept {
        session_id: SessionId,
        participant_id: ParticipantId,
    },
    Reject {
        reason: RejectReason,
    },
    /// Originate an outbound leg and bridge to the inbound (gateway pattern).
    BridgeTo {
        session_id: SessionId,
        outbound: OriginateRequest,
    },
}

impl fmt::Debug for InboundAction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Accept { .. } => "InboundAction::Accept",
            Self::Reject { .. } => "InboundAction::Reject",
            Self::BridgeTo { .. } => "InboundAction::BridgeTo",
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MuteDirection {
    Send,
    Receive,
    Both,
}

#[derive(Clone)]
pub enum AudioSource {
    Url(String),
    TtsRequest {
        provider_ref: String,
        text: String,
        voice: Option<String>,
    },
}

impl fmt::Debug for AudioSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Url(url) => formatter
                .debug_struct("AudioSource::Url")
                .field("value_present", &!url.is_empty())
                .finish(),
            Self::TtsRequest {
                provider_ref,
                text,
                voice,
            } => formatter
                .debug_struct("AudioSource::TtsRequest")
                .field("provider_present", &!provider_ref.is_empty())
                .field("text_bytes", &text.len())
                .field("voice_present", &voice.is_some())
                .finish(),
        }
    }
}

#[derive(Clone)]
pub enum ListenerTarget {
    Connection(ConnectionId),
    Session(SessionId),
}

impl fmt::Debug for ListenerTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Connection(_) => "ListenerTarget::Connection",
            Self::Session(_) => "ListenerTarget::Session",
        })
    }
}

#[derive(Clone)]
pub enum ListenerSink {
    File { path: String },
    Url(String),
    Channel,
}

impl fmt::Debug for ListenerSink {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::File { .. } => "ListenerSink::File",
            Self::Url(_) => "ListenerSink::Url",
            Self::Channel => "ListenerSink::Channel",
        })
    }
}

#[derive(Clone)]
pub enum AttachmentRef {
    Ai(AiAttachmentId),
    Listener(ListenerId),
    Recording(RecordingId),
}

impl fmt::Debug for AttachmentRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Ai(_) => "AttachmentRef::Ai",
            Self::Listener(_) => "AttachmentRef::Listener",
            Self::Recording(_) => "AttachmentRef::Recording",
        })
    }
}

#[derive(Clone)]
pub enum RecordingTarget {
    Connection(ConnectionId),
    Session(SessionId),
}

impl fmt::Debug for RecordingTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Connection(_) => "RecordingTarget::Connection",
            Self::Session(_) => "RecordingTarget::Session",
        })
    }
}

#[derive(Clone)]
pub enum RecordingSink {
    File { path: String },
    Url(String),
}

impl fmt::Debug for RecordingSink {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::File { .. } => "RecordingSink::File",
            Self::Url(_) => "RecordingSink::Url",
        })
    }
}

#[cfg(test)]
mod diagnostic_tests {
    use super::*;

    #[test]
    fn command_and_nested_payload_debug_never_render_caller_values() {
        let secret = "credential-canary-value";
        let connection_id = ConnectionId::new();
        let commands = [
            Command::SendDtmf {
                connection_id: connection_id.clone(),
                digits: secret.into(),
                duration_ms: 100,
                correlation_id: secret.into(),
            },
            Command::PlayAudio {
                connection_id: connection_id.clone(),
                source: AudioSource::TtsRequest {
                    provider_ref: secret.into(),
                    text: secret.into(),
                    voice: Some(secret.into()),
                },
                correlation_id: secret.into(),
            },
            Command::AttachAi {
                connection_id,
                options: AiAttachOptions::new(secret).with_metadata(secret, secret),
                correlation_id: secret.into(),
            },
        ];

        for command in commands {
            let debug = format!("{command:?}");
            assert!(!debug.contains(secret));
            assert!(debug.contains("variant"));
        }

        for debug in [
            format!(
                "{:?}",
                AiAttachOptions::new(secret)
                    .with_agent_version(secret)
                    .with_asr(secret)
                    .with_tts(secret)
                    .with_dialog(secret)
                    .with_metadata(secret, secret)
            ),
            format!("{:?}", AudioSource::Url(secret.into())),
            format!(
                "{:?}",
                ListenerSink::File {
                    path: secret.into()
                }
            ),
            format!("{:?}", ListenerSink::Url(secret.into())),
            format!(
                "{:?}",
                RecordingSink::File {
                    path: secret.into()
                }
            ),
            format!("{:?}", RecordingSink::Url(secret.into())),
        ] {
            assert!(!debug.contains(secret));
        }
    }
}
