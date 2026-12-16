use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use rvoip_core::adapter::{
    AdapterEvent, AdapterKind, AdapterLifecycleCapabilities, AdapterLifecycleSink,
    AdapterLifecycleSinkSlot, ConnectionAdapter, ConnectionHandle, EndReason, OriginateRequest,
    RejectReason, SignatureHeaders, TransferTarget,
};
use rvoip_core::capability::{CapabilityDescriptor, CodecInfo, NegotiatedCodecs};
use rvoip_core::commands::{AiAttachOptions, MuteDirection};
use rvoip_core::connection::{Connection, ConnectionState, Direction, Transport, TransportHandle};
use rvoip_core::error::{Result, RvoipError};
use rvoip_core::harness::{DialogInputEvent, DialogInputKind, InputSupport, ToolExecutor};
use rvoip_core::identity::IdentityAssurance;
use rvoip_core::ids::{AiSessionId, ConnectionId, ParticipantId, SessionId, StreamId};
use rvoip_core::message::Message;
use rvoip_core::stream::{
    GatedFrameAdmission, GatedFrameInput, MediaFrame, MediaReceiverReservation, MediaStream,
    MediaStreamHandle, QualitySnapshot, StreamKind,
};
use rvoip_core::{DataMessage, Orchestrator, ToolRunner};
use tokio::sync::{broadcast, mpsc, oneshot, watch, Mutex as TokioMutex, Notify, RwLock};
use tokio_util::sync::CancellationToken;

const PCM_S16LE_PAYLOAD_TYPE: u8 = 120;

/// Keypresses one session may leave unread.
const INPUT_QUEUE_CAPACITY: usize = 64;

/// Bounded runtime settings for [`InProcessAiAdapter`].
///
/// Start from [`Default`] and set fields, or use the `with_*` builders.
#[derive(Clone)]
#[non_exhaustive]
pub struct InProcessAiConfig {
    /// Canonical codec exposed at the AI boundary. MediaGraph transcodes SIP
    /// PCMU/PCMA and WebRTC Opus to this format.
    pub codec: CodecInfo,
    /// Frames buffered in each direction for one AI session. Full queues apply
    /// bounded backpressure to their producer; the adapter never drops or
    /// overwrites an audio frame silently.
    pub media_queue_capacity: usize,
    /// Transport-neutral lifecycle events retained for core.
    pub event_queue_capacity: usize,
    /// Maximum time an adapter lifecycle call waits for all in-flight media
    /// operations to cross the session gate. Media operations never hold the
    /// gate across channel I/O, so this is an operational fail-safe rather
    /// than a normal source of latency.
    pub lifecycle_ack_timeout: Duration,
    /// Recently completed connection IDs retained to make repeated stop
    /// requests idempotent without retaining session resources indefinitely.
    pub terminal_history_capacity: usize,
    /// Offer each AI stream's caller-audio input as a gated input
    /// ([`MediaStream::try_gated_frames_out`]).
    ///
    /// When set, a media graph routing caller audio into the AI applies the
    /// session's hold/stop gate itself and writes each frame straight into
    /// the session's input channel. Without it, every frame goes through the
    /// route's input pump task first. The session receives the same frames
    /// in the same order either way, and hold, resume and end behave the
    /// same. Off by default.
    pub gated_input: bool,
}

impl Default for InProcessAiConfig {
    fn default() -> Self {
        Self {
            codec: CodecInfo {
                name: "pcm_s16le".into(),
                clock_rate_hz: 16_000,
                channels: 1,
                fmtp: None,
                payload_type: Some(PCM_S16LE_PAYLOAD_TYPE),
            },
            media_queue_capacity: 64,
            event_queue_capacity: 256,
            lifecycle_ack_timeout: Duration::from_secs(1),
            terminal_history_capacity: 1_024,
            gated_input: false,
        }
    }
}

impl fmt::Debug for InProcessAiConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InProcessAiConfig")
            .field("codec", &self.codec)
            .field("media_queue_capacity", &self.media_queue_capacity)
            .field("event_queue_capacity", &self.event_queue_capacity)
            .field("lifecycle_ack_timeout", &self.lifecycle_ack_timeout)
            .field("terminal_history_capacity", &self.terminal_history_capacity)
            .field("gated_input", &self.gated_input)
            .finish()
    }
}

impl InProcessAiConfig {
    /// Set [`Self::codec`].
    pub fn with_codec(mut self, codec: CodecInfo) -> Self {
        self.codec = codec;
        self
    }

    /// Set [`Self::media_queue_capacity`].
    pub fn with_media_queue_capacity(mut self, capacity: usize) -> Self {
        self.media_queue_capacity = capacity;
        self
    }

    /// Set [`Self::event_queue_capacity`].
    pub fn with_event_queue_capacity(mut self, capacity: usize) -> Self {
        self.event_queue_capacity = capacity;
        self
    }

    /// Set [`Self::lifecycle_ack_timeout`].
    pub fn with_lifecycle_ack_timeout(mut self, timeout: Duration) -> Self {
        self.lifecycle_ack_timeout = timeout;
        self
    }

    /// Set [`Self::terminal_history_capacity`].
    pub fn with_terminal_history_capacity(mut self, capacity: usize) -> Self {
        self.terminal_history_capacity = capacity;
        self
    }

    /// Set [`Self::gated_input`].
    pub fn with_gated_input(mut self, enabled: bool) -> Self {
        self.gated_input = enabled;
        self
    }

    fn validate(&self) -> Result<()> {
        if self.media_queue_capacity == 0
            || self.event_queue_capacity == 0
            || self.lifecycle_ack_timeout.is_zero()
            || self.terminal_history_capacity == 0
        {
            return Err(RvoipError::InvalidState(
                "in-process AI capacities and lifecycle timeout must be non-zero",
            ));
        }
        if !self.codec.name.eq_ignore_ascii_case("pcm_s16le")
            || self.codec.clock_rate_hz != 16_000
            || self.codec.channels != 1
            || self.codec.payload_type != Some(PCM_S16LE_PAYLOAD_TYPE)
        {
            return Err(RvoipError::InvalidState(
                "in-process AI requires pcm_s16le/16000/mono payload type 120",
            ));
        }
        Ok(())
    }

    fn capabilities(&self) -> CapabilityDescriptor {
        CapabilityDescriptor {
            audio_codecs: vec![self.codec.clone()],
            max_streams_per_connection: 1,
            ..CapabilityDescriptor::default()
        }
    }
}

/// Provider identities selected by application-owned policy before an AI
/// connection reaches the transport adapter. Values are bounded opaque names;
/// credentials and arbitrary configuration do not cross this boundary.
#[derive(Clone, Default, Eq, PartialEq)]
pub struct AiProviderReferences {
    pub asr: Option<String>,
    pub dialogue: Option<String>,
    pub tts: Option<String>,
    /// The tools the agent may call, by the name given to
    /// [`InProcessAiAdapter::register_tools`].
    pub tools: Option<String>,
}

impl fmt::Debug for AiProviderReferences {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AiProviderReferences")
            .field("asr_present", &self.asr.is_some())
            .field("dialogue_present", &self.dialogue.is_some())
            .field("tts_present", &self.tts.is_some())
            .field("tools_present", &self.tools.is_some())
            .finish()
    }
}

impl AiProviderReferences {
    fn validate(&self) -> Result<()> {
        for value in [&self.asr, &self.dialogue, &self.tts, &self.tools]
            .into_iter()
            .flatten()
        {
            validate_provider_reference(value)?;
        }
        Ok(())
    }
}

fn validate_provider_reference(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 128
        || !value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':' | b'/')
        })
    {
        return Err(RvoipError::AdmissionRejected(
            "in-process AI provider references must be bounded identifiers",
        ));
    }
    Ok(())
}

/// Whether an externally named AI session may resume retained provider state.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AiResumePolicy {
    #[default]
    ResumeRetained,
    StartFresh,
}

/// Bounded, credential-free correlation supplied by the application. Core and
/// the adapter treat these as opaque trace identities; provider implementations
/// may copy them into sanitized request logs without conflating them with the
/// stable AI session identity.
#[derive(Clone, Default, Eq, PartialEq)]
pub struct AiTraceContext {
    pub application_call_id: Option<String>,
}

impl fmt::Debug for AiTraceContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AiTraceContext")
            .field(
                "application_call_id_present",
                &self.application_call_id.is_some(),
            )
            .finish()
    }
}

impl AiTraceContext {
    fn validate(&self) -> Result<()> {
        for value in [&self.application_call_id].into_iter().flatten() {
            if value.is_empty()
                || value.len() > 128
                || !value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
            {
                return Err(RvoipError::AdmissionRejected(
                    "in-process AI trace identities must be bounded identifiers",
                ));
            }
        }
        Ok(())
    }
}

/// Typed adapter context for one AI originate operation.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AiOriginateContext {
    pub ai_session_id: Option<AiSessionId>,
    pub providers: AiProviderReferences,
    pub resume_policy: AiResumePolicy,
    pub trace: AiTraceContext,
}

impl AiOriginateContext {
    fn validate(&self) -> Result<()> {
        if let Some(session_id) = self.ai_session_id.as_ref() {
            if session_id.as_str().is_empty()
                || session_id.as_str().len() > 128
                || !session_id
                    .as_str()
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
            {
                return Err(RvoipError::AdmissionRejected(
                    "in-process AI session ID must be a bounded identifier",
                ));
            }
        }
        self.providers.validate()?;
        self.trace.validate()
    }
}

/// Generation-qualified provider/media ownership for one stable AI session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AiMediaBinding {
    pub connection_id: ConnectionId,
    pub binding_generation: u64,
}

impl AiMediaBinding {
    fn validate(&self) -> Result<()> {
        let connection_id = self.connection_id.as_str();
        if self.binding_generation == 0
            || connection_id.is_empty()
            || connection_id.len() > 128
            || !connection_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            return Err(RvoipError::InvalidState(
                "in-process AI media binding is invalid",
            ));
        }
        Ok(())
    }
}

/// Typed AI lifecycle events. Reasons remain bounded and never contain
/// transcript, audio, provider credentials, or application configuration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InProcessAiEventKind {
    Created,
    Activated,
    Paused,
    Resumed,
    Rebound,
    Stopped,
    Failed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InProcessAiEvent {
    pub ai_session_id: AiSessionId,
    /// Adapter connection that owns the provider session.
    pub connection_id: ConnectionId,
    /// Current caller/media binding, which may name a different connection.
    pub media_binding: AiMediaBinding,
    pub binding_generation: u64,
    pub kind: InProcessAiEventKind,
    pub reason: Option<String>,
}

/// Cooperative lifecycle visible to a provider-owned AI session.
///
/// Providers should stop or suspend in-flight ASR/LLM/TTS work when this
/// changes to [`Self::Paused`] or [`Self::Stopped`]. The adapter also fences
/// both media directions independently, so correctness does not depend on a
/// provider polling this signal promptly.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum InProcessAiLifecycleState {
    Running = 0,
    Paused = 1,
    Stopped = 2,
}

/// One adapter-requested provider lifecycle transition.
///
/// A provider must acknowledge [`Self::state`] only after work from the prior
/// state is quiescent. In particular, a `Paused` acknowledgement proves that
/// no ASR/model/tool result can still commit dialogue state and no TTS
/// playback can advance until a later `Running` request is acknowledged.
/// Dropping a request rejects the transition.
pub struct InProcessAiLifecycleRequest {
    state: InProcessAiLifecycleState,
    binding: Option<AiMediaBinding>,
    acknowledgement: Option<oneshot::Sender<()>>,
}

impl fmt::Debug for InProcessAiLifecycleRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InProcessAiLifecycleRequest")
            .field("state", &self.state)
            .field("binding", &self.binding)
            .finish_non_exhaustive()
    }
}

impl InProcessAiLifecycleRequest {
    #[must_use]
    pub fn state(&self) -> InProcessAiLifecycleState {
        self.state
    }

    /// Generation-qualified media identity supplied by a typed rebind.
    #[must_use]
    pub fn binding(&self) -> Option<&AiMediaBinding> {
        self.binding.as_ref()
    }

    /// Acknowledge that the requested lifecycle state is fully in effect.
    pub fn acknowledge(mut self) {
        let _ = self
            .acknowledgement
            .take()
            .expect("lifecycle acknowledgement is consumed once")
            .send(());
    }
}

/// Provider-owned receiver for bounded pause and resume requests.
///
/// Session implementations should include [`Self::recv`] in every select that
/// waits on ASR, model, tool, TTS, or playback work. When a pause wins, dropping
/// the competing future cancels that attempt; providers acknowledge only after
/// preserving enough state to retry or continue it after resume.
pub struct InProcessAiSessionLifecycle {
    requests: mpsc::Receiver<InProcessAiLifecycleRequest>,
}

impl fmt::Debug for InProcessAiSessionLifecycle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InProcessAiSessionLifecycle")
            .finish_non_exhaustive()
    }
}

impl InProcessAiSessionLifecycle {
    pub async fn recv(&mut self) -> Option<InProcessAiLifecycleRequest> {
        self.requests.recv().await
    }
}

#[derive(Clone)]
struct InProcessAiLifecycleControl {
    requests: mpsc::Sender<InProcessAiLifecycleRequest>,
}

impl InProcessAiLifecycleControl {
    async fn transition(&self, state: InProcessAiLifecycleState) -> Result<()> {
        let (acknowledgement, completed) = oneshot::channel();
        self.requests
            .send(InProcessAiLifecycleRequest {
                state,
                binding: None,
                acknowledgement: Some(acknowledgement),
            })
            .await
            .map_err(|_| RvoipError::InvalidState("in-process AI lifecycle receiver is closed"))?;
        completed.await.map_err(|_| {
            RvoipError::InvalidState("in-process AI lifecycle request was not acknowledged")
        })
    }

    async fn rebind(
        &self,
        state: InProcessAiLifecycleState,
        binding: AiMediaBinding,
    ) -> Result<()> {
        let (acknowledgement, completed) = oneshot::channel();
        self.requests
            .send(InProcessAiLifecycleRequest {
                state,
                binding: Some(binding),
                acknowledgement: Some(acknowledgement),
            })
            .await
            .map_err(|_| RvoipError::InvalidState("in-process AI lifecycle receiver is closed"))?;
        completed.await.map_err(|_| {
            RvoipError::InvalidState("in-process AI rebind request was not acknowledged")
        })
    }
}

impl InProcessAiLifecycleState {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Paused,
            2 => Self::Stopped,
            _ => Self::Running,
        }
    }
}

/// Per-session fence shared by the adapter and provider media boundary.
///
/// A lifecycle transition takes the write side of `transition`; a frame may
/// cross only while holding its read side and only after rechecking state.
/// No media operation holds the lock across channel I/O. Therefore a
/// successful pause acknowledgement proves that subsequent media cannot
/// cross until resume, while the provider-owned session task remains alive.
struct InProcessAiMediaGate {
    state: AtomicU8,
    transition: RwLock<()>,
    updates: watch::Sender<InProcessAiLifecycleState>,
    /// Connection-scoped `mute(Send)`: caller audio toward the provider is
    /// discarded. Independent of, and preserved across, hold/resume.
    input_muted: AtomicBool,
    /// Connection-scoped `mute(Receive)`: provider output toward the caller
    /// is discarded at the fence. Independent of, and preserved across,
    /// hold/resume.
    output_muted: AtomicBool,
}

impl InProcessAiMediaGate {
    fn new() -> Arc<Self> {
        let (updates, _) = watch::channel(InProcessAiLifecycleState::Running);
        Arc::new(Self {
            state: AtomicU8::new(InProcessAiLifecycleState::Running as u8),
            transition: RwLock::new(()),
            updates,
            input_muted: AtomicBool::new(false),
            output_muted: AtomicBool::new(false),
        })
    }

    fn state(&self) -> InProcessAiLifecycleState {
        InProcessAiLifecycleState::from_u8(self.state.load(Ordering::Acquire))
    }

    fn input_muted(&self) -> bool {
        self.input_muted.load(Ordering::Acquire)
    }

    fn output_muted(&self) -> bool {
        self.output_muted.load(Ordering::Acquire)
    }

    /// Whether a caller frame may reach the provider right now. Callers that
    /// need the fence guarantee recheck this under the read side of
    /// `transition`.
    fn admits_input(&self) -> bool {
        self.state() == InProcessAiLifecycleState::Running && !self.input_muted()
    }

    /// Change the per-direction mute flags under the write side of the
    /// transition fence. Once this returns, no frame in a muted direction
    /// can cross until the matching unmute returns: every crossing rechecks
    /// the flags under the read side.
    async fn set_muted(&self, input: Option<bool>, output: Option<bool>) -> Result<()> {
        let _transition = self.transition.write().await;
        if self.state() == InProcessAiLifecycleState::Stopped {
            return Err(RvoipError::InvalidState(
                "in-process AI media gate is stopped",
            ));
        }
        if let Some(muted) = input {
            self.input_muted.store(muted, Ordering::Release);
        }
        if let Some(muted) = output {
            self.output_muted.store(muted, Ordering::Release);
        }
        // Wake media waiters so they re-evaluate the flags. The lifecycle
        // state itself is unchanged.
        self.updates.send_replace(self.state());
        Ok(())
    }

    async fn pause(&self) -> Result<()> {
        let _transition = self.transition.write().await;
        match self.state() {
            InProcessAiLifecycleState::Stopped => Err(RvoipError::InvalidState(
                "in-process AI media gate is stopped",
            )),
            InProcessAiLifecycleState::Paused => Ok(()),
            InProcessAiLifecycleState::Running => {
                self.state
                    .store(InProcessAiLifecycleState::Paused as u8, Ordering::Release);
                self.updates.send_replace(InProcessAiLifecycleState::Paused);
                Ok(())
            }
        }
    }

    async fn resume(&self) -> Result<()> {
        let _transition = self.transition.write().await;
        match self.state() {
            InProcessAiLifecycleState::Stopped => Err(RvoipError::InvalidState(
                "in-process AI media gate is stopped",
            )),
            InProcessAiLifecycleState::Running => Ok(()),
            InProcessAiLifecycleState::Paused => {
                self.state
                    .store(InProcessAiLifecycleState::Running as u8, Ordering::Release);
                self.updates
                    .send_replace(InProcessAiLifecycleState::Running);
                Ok(())
            }
        }
    }

    async fn stop(&self) {
        let _transition = self.transition.write().await;
        if self.state() != InProcessAiLifecycleState::Stopped {
            self.state
                .store(InProcessAiLifecycleState::Stopped as u8, Ordering::Release);
            self.updates
                .send_replace(InProcessAiLifecycleState::Stopped);
        }
    }

    fn stop_now(&self) {
        self.state
            .store(InProcessAiLifecycleState::Stopped as u8, Ordering::Release);
        self.updates
            .send_replace(InProcessAiLifecycleState::Stopped);
    }

    fn subscribe(&self) -> watch::Receiver<InProcessAiLifecycleState> {
        self.updates.subscribe()
    }
}

/// Stable, transport-neutral identity supplied while an AI runtime is still
/// dormant. `target` selects a provider-owned assistant/profile and is always
/// redacted from diagnostics.
#[derive(Clone)]
pub struct InProcessAiSessionRequest {
    pub ai_session_id: AiSessionId,
    /// Core conversation/session identity retained for source compatibility.
    pub session_id: SessionId,
    pub participant_id: ParticipantId,
    pub target: String,
    pub codec: CodecInfo,
    pub providers: AiProviderReferences,
    pub resume_policy: AiResumePolicy,
    pub trace: AiTraceContext,
}

impl fmt::Debug for InProcessAiSessionRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InProcessAiSessionRequest")
            .field("ai_session_id", &self.ai_session_id)
            .field("session_id", &self.session_id)
            .field("participant_id", &self.participant_id)
            .field("target", &"[redacted]")
            .field("target_bytes", &self.target.len())
            .field("codec", &self.codec)
            .field("providers", &self.providers)
            .field("resume_policy", &self.resume_policy)
            .field("trace", &self.trace)
            .finish()
    }
}

/// The AI side of one bidirectional MediaGraph endpoint.
///
/// `recv` yields caller audio after core's transport-to-PCM conversion.
/// `send` injects agent PCM for conversion toward the active caller transport.
pub struct InProcessAiMedia {
    caller_audio: Arc<TokioMutex<mpsc::Receiver<MediaFrame>>>,
    agent_audio: mpsc::Sender<MediaFrame>,
    gate: Arc<InProcessAiMediaGate>,
    input: Option<InProcessAiInput>,
    tools: ToolRunner,
}

/// Caller input other than speech for one AI session, from
/// [`InProcessAiMedia::take_input`].
pub struct InProcessAiInput {
    events: mpsc::Receiver<DialogInputEvent>,
    /// Received but not handed out, because the session is held or muted.
    pending: Option<DialogInputEvent>,
    gate: Arc<InProcessAiMediaGate>,
}

impl fmt::Debug for InProcessAiInput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InProcessAiInput")
            .finish_non_exhaustive()
    }
}

impl InProcessAiInput {
    /// The next caller input, or `None` once the session is stopped.
    ///
    /// Nothing is delivered while the Connection is held or its input is
    /// muted. Keys pressed during that time are discarded; one pressed before
    /// it and not yet read is delivered afterwards. Cancel safe, so it can be
    /// one branch of a `select!`.
    pub async fn recv(&mut self) -> Option<DialogInputEvent> {
        let mut updates = self.gate.subscribe();
        loop {
            if self.gate.state() == InProcessAiLifecycleState::Stopped {
                return None;
            }
            if self.pending.is_none() {
                tokio::select! {
                    biased;
                    changed = updates.changed() => {
                        if changed.is_err() {
                            return None;
                        }
                        continue;
                    }
                    event = self.events.recv() => self.pending = Some(event?),
                }
            }
            {
                let _transition = self.gate.transition.read().await;
                if self.gate.admits_input() {
                    return self.pending.take();
                }
            }
            if updates.changed().await.is_err() {
                return None;
            }
        }
    }
}

impl fmt::Debug for InProcessAiMedia {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InProcessAiMedia")
            .field("agent_audio_closed", &self.agent_audio.is_closed())
            .finish()
    }
}

impl InProcessAiMedia {
    /// Observe media-gate pause/resume/stop transitions. A mute or unmute
    /// also marks the watch changed, with the same state. This watch is useful
    /// for diagnostics, but it does not acknowledge provider quiescence; session
    /// implementations must service the lifecycle receiver passed to `run`.
    pub fn subscribe_lifecycle(&self) -> watch::Receiver<InProcessAiLifecycleState> {
        self.gate.subscribe()
    }

    /// Whether the Connection's output is muted (`mute(Receive)` or
    /// `mute(Both)`). While it is, [`Self::send`] discards frames and returns
    /// `Ok(())`. A provider may check this to skip or cancel synthesis it
    /// knows nobody will hear; correctness does not depend on it.
    #[must_use]
    pub fn is_output_muted(&self) -> bool {
        self.gate.output_muted()
    }

    /// Whether caller audio toward this provider is muted (`mute(Send)` or
    /// `mute(Both)`). While it is, [`Self::recv`] delivers no caller frames.
    #[must_use]
    pub fn is_input_muted(&self) -> bool {
        self.gate.input_muted()
    }

    /// Take the receiver for caller input other than speech. `Some` once, and
    /// only for a session whose [`InProcessAiSession::supports_input`]
    /// accepts DTMF. Take it at the start of `run` and select it next to
    /// [`Self::recv`].
    ///
    /// Each keypress arrives here exactly once. A caller transport may also
    /// pass RFC 4733 telephone-event packets through as frames from
    /// [`Self::recv`], several per keypress; do not decode digits from those.
    pub fn take_input(&mut self) -> Option<InProcessAiInput> {
        self.input.take()
    }

    /// The tools this agent may call: those
    /// [`AiProviderReferences::tools`] named when the call was originated. If it
    /// named none, or a name that is not registered, every call fails as
    /// [`ToolFailure::NoExecutor`](rvoip_core::harness::ToolFailure::NoExecutor).
    ///
    /// Open a [`ToolTurn`](rvoip_core::ToolTurn) for each caller input, start
    /// calls on it, and select
    /// [`RunningTools::results`](rvoip_core::RunningTools::results) next to the
    /// lifecycle receiver and [`Self::recv`]:
    ///
    /// ```
    /// # use rvoip_harness::*;
    /// # use tokio_util::sync::CancellationToken;
    /// # async fn run(
    /// #     mut media: InProcessAiMedia,
    /// #     mut lifecycle: InProcessAiSessionLifecycle,
    /// #     cancellation: CancellationToken,
    /// #     call: ToolCall,
    /// # ) {
    /// let mut turn = media.tools().turn();
    /// let mut running = turn.start(vec![call]);
    /// let mut held = false;
    /// let results = loop {
    ///     tokio::select! {
    ///         biased;
    ///         _ = cancellation.cancelled() => return,
    ///         request = lifecycle.recv() => {
    ///             let Some(request) = request else { return };
    ///             held = request.state() == InProcessAiLifecycleState::Paused;
    ///             // At once: the tools go on, but nothing uses their results.
    ///             request.acknowledge();
    ///         }
    ///         results = running.results(), if !held => break results,
    ///         // Call `running.cancel_on_speech()` when this is speech.
    ///         Some(_frame) = media.recv() => {}
    ///     }
    /// };
    /// # drop(results);
    /// # }
    /// ```
    ///
    /// A hold does not stop running tools. The end of the session does.
    #[must_use]
    pub fn tools(&self) -> ToolRunner {
        self.tools.clone()
    }

    pub async fn recv(&mut self) -> Option<MediaFrame> {
        let mut updates = self.gate.subscribe();
        loop {
            match self.gate.state() {
                InProcessAiLifecycleState::Stopped => return None,
                InProcessAiLifecycleState::Paused => {
                    if updates.changed().await.is_err() {
                        return None;
                    }
                }
                InProcessAiLifecycleState::Running if self.gate.input_muted() => {
                    // Wait without holding the input lock, so mute's flush
                    // can drain it.
                    if updates.changed().await.is_err() {
                        return None;
                    }
                }
                InProcessAiLifecycleState::Running => {
                    let mut caller_audio = self.caller_audio.lock().await;
                    let frame = tokio::select! {
                        biased;
                        changed = updates.changed() => {
                            if changed.is_err() {
                                return None;
                            }
                            continue;
                        }
                        frame = caller_audio.recv() => frame?,
                    };
                    drop(caller_audio);
                    let _transition = self.gate.transition.read().await;
                    if self.gate.admits_input() {
                        return Some(frame);
                    }
                    // A pause or input mute won the fence after channel
                    // receipt. Drop this frame rather than delivering it
                    // after acknowledgement.
                }
            }
        }
    }

    pub async fn send(&self, frame: MediaFrame) -> Result<()> {
        let mut updates = self.gate.subscribe();
        loop {
            match self.gate.state() {
                InProcessAiLifecycleState::Stopped => {
                    return Err(RvoipError::InvalidState(
                        "in-process AI media route is closed",
                    ));
                }
                InProcessAiLifecycleState::Paused => {
                    if updates.changed().await.is_err() {
                        return Err(RvoipError::InvalidState(
                            "in-process AI media route is closed",
                        ));
                    }
                    continue;
                }
                InProcessAiLifecycleState::Running => {}
            }
            if self.gate.output_muted() {
                // Muted output is discarded, not queued: the provider keeps
                // its real-time pace and nothing replays after unmute.
                let _transition = self.gate.transition.read().await;
                if self.gate.state() == InProcessAiLifecycleState::Running
                    && self.gate.output_muted()
                {
                    return Ok(());
                }
                continue;
            }
            let permit = tokio::select! {
                biased;
                changed = updates.changed() => {
                    if changed.is_err() {
                        return Err(RvoipError::InvalidState(
                            "in-process AI media route is closed",
                        ));
                    }
                    continue;
                }
                permit = self.agent_audio.reserve() => permit.map_err(|_| {
                    RvoipError::InvalidState("in-process AI media route is closed")
                })?,
            };
            let _transition = self.gate.transition.read().await;
            match self.gate.state() {
                InProcessAiLifecycleState::Running if self.gate.output_muted() => {
                    // Muted while waiting for capacity: discard.
                    drop(permit);
                    return Ok(());
                }
                InProcessAiLifecycleState::Running => {
                    permit.send(frame);
                    return Ok(());
                }
                InProcessAiLifecycleState::Paused => continue,
                InProcessAiLifecycleState::Stopped => {
                    return Err(RvoipError::InvalidState(
                        "in-process AI media route is closed",
                    ));
                }
            }
        }
    }
}

/// One provider-owned AI session. `run` begins only after core has durably
/// bound and activated the outbound Connection. Implementations must service
/// the lifecycle receiver while provider or playback futures are in flight and
/// acknowledge pause only after those futures can no longer commit state.
#[async_trait]
pub trait InProcessAiSession: Send + 'static {
    async fn run(
        self: Box<Self>,
        media: InProcessAiMedia,
        lifecycle: InProcessAiSessionLifecycle,
        cancellation: CancellationToken,
    ) -> Result<()>;

    /// Whether this session reads `kind` of input from
    /// [`InProcessAiMedia::take_input`]. Asked once, when the session is
    /// created. The default is `false`, and `send_dtmf` then returns
    /// `NotImplemented`.
    fn supports_input(&self, _kind: DialogInputKind) -> bool {
        false
    }
}

/// Creates dormant, per-call AI sessions. Implementations may validate and
/// reserve local resources in `create`, but must defer provider-visible work
/// and media processing until [`InProcessAiSession::run`].
#[async_trait]
pub trait InProcessAiSessionFactory: Send + Sync + 'static {
    async fn create(
        &self,
        request: InProcessAiSessionRequest,
    ) -> Result<Box<dyn InProcessAiSession>>;
}

/// Deterministic test/experiment provider that returns caller PCM unchanged.
pub struct EchoAiSessionFactory;

struct EchoAiSession;

#[async_trait]
impl InProcessAiSessionFactory for EchoAiSessionFactory {
    async fn create(
        &self,
        _request: InProcessAiSessionRequest,
    ) -> Result<Box<dyn InProcessAiSession>> {
        Ok(Box::new(EchoAiSession))
    }
}

#[async_trait]
impl InProcessAiSession for EchoAiSession {
    async fn run(
        self: Box<Self>,
        mut media: InProcessAiMedia,
        mut lifecycle: InProcessAiSessionLifecycle,
        cancellation: CancellationToken,
    ) -> Result<()> {
        let mut pending: Option<MediaFrame> = None;
        loop {
            if let Some(frame) = pending.take() {
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => return Ok(()),
                    request = lifecycle.recv() => {
                        let Some(request) = request else {
                            return Err(RvoipError::InvalidState(
                                "in-process AI lifecycle receiver is closed",
                            ));
                        };
                        request.acknowledge();
                        pending = Some(frame);
                    }
                    result = media.send(frame.clone()) => result?,
                }
            } else {
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => return Ok(()),
                    request = lifecycle.recv() => {
                        let Some(request) = request else {
                            return Err(RvoipError::InvalidState(
                                "in-process AI lifecycle receiver is closed",
                            ));
                        };
                        request.acknowledge();
                    }
                    frame = media.recv() => {
                        let Some(frame) = frame else { return Ok(()); };
                        pending = Some(frame);
                    },
                }
            }
        }
    }
}

enum InputGateCommand {
    Flush { complete: oneshot::Sender<()> },
}

#[derive(Clone)]
struct InputGateControl {
    commands: mpsc::Sender<InputGateCommand>,
}

impl InputGateControl {
    async fn flush(&self) -> Result<()> {
        let (complete, completion) = oneshot::channel();
        self.commands
            .send(InputGateCommand::Flush { complete })
            .await
            .map_err(|_| RvoipError::InvalidState("in-process AI input gate is closed"))?;
        completion
            .await
            .map_err(|_| RvoipError::InvalidState("in-process AI input gate is closed"))
    }
}

/// Activation-time pump that owns the raw MediaGraph input receiver.
///
/// This task continues consuming while a provider is busy in ASR/LLM/TTS, so
/// caller audio captured during hold cannot remain queued for replay after
/// resume. `Flush` is an ordered lifecycle barrier used before acknowledging
/// hold and before making resume visible.
struct PendingInputGate {
    caller_audio: mpsc::Receiver<MediaFrame>,
    provider_audio: mpsc::Sender<MediaFrame>,
    commands: mpsc::Receiver<InputGateCommand>,
}

impl PendingInputGate {
    async fn run(mut self, gate: Arc<InProcessAiMediaGate>, cancellation: CancellationToken) {
        let mut updates = gate.subscribe();
        loop {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => return,
                command = self.commands.recv() => {
                    let Some(InputGateCommand::Flush { complete }) = command else {
                        return;
                    };
                    while self.caller_audio.try_recv().is_ok() {}
                    let _ = complete.send(());
                }
                changed = updates.changed() => {
                    if changed.is_err()
                        || gate.state() == InProcessAiLifecycleState::Stopped
                    {
                        return;
                    }
                }
                frame = self.caller_audio.recv() => {
                    let Some(frame) = frame else { return; };
                    if !gate.admits_input() {
                        continue;
                    }
                    let permit = tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => return,
                        changed = updates.changed() => {
                            if changed.is_err() {
                                return;
                            }
                            continue;
                        }
                        permit = self.provider_audio.reserve() => {
                            let Ok(permit) = permit else { return; };
                            permit
                        }
                    };
                    let _transition = gate.transition.read().await;
                    if gate.admits_input() {
                        permit.send(frame);
                    }
                }
            }
        }
    }
}

/// [`PendingInputGate`] applied by the producer
/// ([`InProcessAiConfig::gated_input`]).
///
/// The media graph routing caller audio into this stream runs the pump's
/// per-frame rules itself and writes into the provider input channel, so no
/// task handles each frame in between:
///
/// - A frame is discarded unless the gate is `Running`.
/// - Capacity on the provider channel is reserved while watching the gate.
///   A transition while waiting discards the frame.
/// - The frame crosses only under the read side of the transition fence,
///   after rechecking `Running`.
///
/// A producer that cannot take the read side without waiting discards the
/// frame. Only hold, the hold rollback, resume and stop take the write side:
/// hold and stop leave `Running`, and the other two enter it from `Paused`,
/// when the producer had already seen a closed gate. In each case the pump
/// would wait, recheck and discard the frame too.
///
/// Hold and resume flush the provider channel exactly as before. The pump
/// task still runs, idle, for a producer that uses `frames_out` instead.
struct GatedCallerInput {
    channel: mpsc::Sender<MediaFrame>,
    gate: Arc<InProcessAiMediaGate>,
    cancellation: CancellationToken,
    closed: AtomicBool,
}

impl GatedFrameInput for GatedCallerInput {
    fn channel(&self) -> &mpsc::Sender<MediaFrame> {
        &self.channel
    }

    fn admission(&self) -> GatedFrameAdmission {
        if self.closed.load(Ordering::Acquire) || self.cancellation.is_cancelled() {
            return GatedFrameAdmission::Closed;
        }
        match self.gate.state() {
            InProcessAiLifecycleState::Running if self.gate.input_muted() => {
                GatedFrameAdmission::Discard
            }
            InProcessAiLifecycleState::Running => GatedFrameAdmission::Open,
            InProcessAiLifecycleState::Paused => GatedFrameAdmission::Discard,
            InProcessAiLifecycleState::Stopped => GatedFrameAdmission::Closed,
        }
    }

    fn left_open(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let mut updates = self.gate.subscribe();
        Box::pin(async move {
            if self.gate.state() != InProcessAiLifecycleState::Running {
                return;
            }
            tokio::select! {
                _ = self.cancellation.cancelled() => {}
                _ = updates.changed() => {}
            }
        })
    }

    fn commit(&self, permit: mpsc::Permit<'_, MediaFrame>, frame: MediaFrame) -> bool {
        let Ok(_transition) = self.gate.transition.try_read() else {
            return false;
        };
        if !self.gate.admits_input() {
            return false;
        }
        permit.send(frame);
        true
    }
}

struct InProcessAiMediaStream {
    id: StreamId,
    codec: CodecInfo,
    agent_audio: Arc<Mutex<Option<mpsc::Receiver<MediaFrame>>>>,
    caller_audio: Mutex<Option<mpsc::Sender<MediaFrame>>>,
    active: AtomicBool,
    closed: AtomicBool,
    /// The input a media graph uses instead of `frames_out`, when offered.
    gated_input: Option<Arc<GatedCallerInput>>,
}

impl InProcessAiMediaStream {
    /// With `gated_input` (the route's cancellation), the stream also offers
    /// its caller-audio input as a [`GatedFrameInput`].
    fn new(
        codec: CodecInfo,
        capacity: usize,
        gate: Arc<InProcessAiMediaGate>,
        gated_input: Option<CancellationToken>,
    ) -> (
        Arc<Self>,
        InProcessAiMedia,
        PendingInputGate,
        InputGateControl,
    ) {
        let (agent_audio, agent_audio_rx) = mpsc::channel(capacity);
        let (caller_audio, caller_audio_rx) = mpsc::channel(capacity);
        let (provider_audio, provider_audio_rx) = mpsc::channel(capacity);
        let provider_audio_rx = Arc::new(TokioMutex::new(provider_audio_rx));
        let (commands, command_receiver) = mpsc::channel(1);
        let gated_input = gated_input.map(|cancellation| {
            Arc::new(GatedCallerInput {
                channel: provider_audio.clone(),
                gate: Arc::clone(&gate),
                cancellation,
                closed: AtomicBool::new(false),
            })
        });
        (
            Arc::new(Self {
                id: StreamId::new(),
                codec,
                agent_audio: Arc::new(Mutex::new(Some(agent_audio_rx))),
                caller_audio: Mutex::new(Some(caller_audio)),
                active: AtomicBool::new(false),
                closed: AtomicBool::new(false),
                gated_input,
            }),
            InProcessAiMedia {
                caller_audio: Arc::clone(&provider_audio_rx),
                agent_audio,
                gate,
                input: None,
                tools: ToolRunner::default(),
            },
            PendingInputGate {
                caller_audio: caller_audio_rx,
                provider_audio,
                commands: command_receiver,
            },
            InputGateControl { commands },
        )
    }

    fn activate(&self) {
        self.active.store(true, Ordering::Release);
    }

    fn deactivate(&self) {
        self.active.store(false, Ordering::Release);
        self.closed.store(true, Ordering::Release);
        if let Some(input) = &self.gated_input {
            input.closed.store(true, Ordering::Release);
        }
        self.caller_audio
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
    }
}

#[async_trait]
impl MediaStream for InProcessAiMediaStream {
    fn id(&self) -> StreamId {
        self.id.clone()
    }

    fn kind(&self) -> StreamKind {
        StreamKind::Audio
    }

    fn codec(&self) -> CodecInfo {
        self.codec.clone()
    }

    fn direction(&self) -> Direction {
        Direction::Outbound
    }

    fn source_ready(&self) -> bool {
        self.active.load(Ordering::Acquire) && !self.closed.load(Ordering::Acquire)
    }

    #[allow(deprecated)]
    fn frames_in(&self) -> mpsc::Receiver<MediaFrame> {
        self.try_frames_in().unwrap_or_else(|_| mpsc::channel(1).1)
    }

    fn try_frames_in(&self) -> Result<mpsc::Receiver<MediaFrame>> {
        Ok(self.reserve_frames_in()?.commit())
    }

    fn reserve_frames_in(&self) -> Result<MediaReceiverReservation> {
        if !self.source_ready() {
            return Err(RvoipError::InvalidState(
                "in-process AI media stream is not active",
            ));
        }
        let receiver = self
            .agent_audio
            .lock()
            .map_err(|_| RvoipError::InvalidState("AI media receiver lock is poisoned"))?
            .take()
            .ok_or(RvoipError::InvalidState(
                "in-process AI media receiver has already been acquired",
            ))?;
        let slot = Arc::clone(&self.agent_audio);
        Ok(MediaReceiverReservation::new(receiver, move |receiver| {
            *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(receiver);
        }))
    }

    fn frames_out(&self) -> mpsc::Sender<MediaFrame> {
        self.try_frames_out().unwrap_or_else(|_| mpsc::channel(1).0)
    }

    fn try_frames_out(&self) -> Result<mpsc::Sender<MediaFrame>> {
        if !self.source_ready() {
            return Err(RvoipError::InvalidState(
                "in-process AI media stream is not active",
            ));
        }
        self.caller_audio
            .lock()
            .map_err(|_| RvoipError::InvalidState("AI media sender lock is poisoned"))?
            .clone()
            .ok_or(RvoipError::InvalidState(
                "in-process AI media stream is closed",
            ))
    }

    fn try_gated_frames_out(&self) -> Option<Arc<dyn GatedFrameInput>> {
        if !self.source_ready() {
            return None;
        }
        self.gated_input
            .as_ref()
            .map(|input| Arc::clone(input) as Arc<dyn GatedFrameInput>)
    }

    fn quality_snapshot(&self) -> QualitySnapshot {
        QualitySnapshot::default()
    }

    async fn close(self: Arc<Self>) -> Result<()> {
        self.deactivate();
        Ok(())
    }
}

struct InProcessAiTransportHandle {
    connection_id: ConnectionId,
}

impl fmt::Debug for InProcessAiTransportHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InProcessAiTransportHandle")
            .field("connection_id", &self.connection_id)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ActivationState {
    Dormant,
    Active,
    Failed(&'static str),
}

struct Route {
    ai_session_id: AiSessionId,
    connection_id: ConnectionId,
    media_binding: Mutex<AiMediaBinding>,
    stream: Arc<InProcessAiMediaStream>,
    session: Mutex<Option<Box<dyn InProcessAiSession>>>,
    media: Mutex<Option<InProcessAiMedia>>,
    session_lifecycle: Mutex<Option<InProcessAiSessionLifecycle>>,
    lifecycle_control: InProcessAiLifecycleControl,
    lifecycle_operation: TokioMutex<()>,
    activation: TokioMutex<ActivationState>,
    pending_input_gate: Mutex<Option<PendingInputGate>>,
    input_gate_control: InputGateControl,
    provider_input: Arc<TokioMutex<mpsc::Receiver<MediaFrame>>>,
    cancellation: CancellationToken,
    task: Mutex<Option<tokio::task::AbortHandle>>,
    input_task: Mutex<Option<tokio::task::AbortHandle>>,
    requested_end: Mutex<Option<EndReason>>,
    live: AtomicBool,
    active: AtomicBool,
    terminal: AtomicBool,
    cleanup_complete: AtomicBool,
    cleanup_notify: Notify,
    gate: Arc<InProcessAiMediaGate>,
    /// Queue for keypresses, when the session accepts them.
    input: Option<mpsc::Sender<DialogInputEvent>>,
    ai_events: broadcast::Sender<InProcessAiEvent>,
}

impl Route {
    fn new(
        ai_session_id: AiSessionId,
        connection_id: ConnectionId,
        codec: CodecInfo,
        capacity: usize,
        session: Box<dyn InProcessAiSession>,
        ai_events: broadcast::Sender<InProcessAiEvent>,
        gated_input: bool,
    ) -> Arc<Self> {
        let gate = InProcessAiMediaGate::new();
        let cancellation = CancellationToken::new();
        let (stream, mut media, pending_input_gate, input_gate_control) =
            InProcessAiMediaStream::new(
                codec,
                capacity,
                Arc::clone(&gate),
                gated_input.then(|| cancellation.clone()),
            );
        let input = session.supports_input(DialogInputKind::Dtmf).then(|| {
            let (sender, events) = mpsc::channel(INPUT_QUEUE_CAPACITY);
            media.input = Some(InProcessAiInput {
                events,
                pending: None,
                gate: Arc::clone(&gate),
            });
            sender
        });
        let (lifecycle_requests, session_lifecycle) = mpsc::channel(2);
        let provider_input = Arc::clone(&media.caller_audio);
        Arc::new(Self {
            ai_session_id,
            media_binding: Mutex::new(AiMediaBinding {
                connection_id: connection_id.clone(),
                binding_generation: 1,
            }),
            connection_id,
            stream,
            session: Mutex::new(Some(session)),
            media: Mutex::new(Some(media)),
            session_lifecycle: Mutex::new(Some(InProcessAiSessionLifecycle {
                requests: session_lifecycle,
            })),
            lifecycle_control: InProcessAiLifecycleControl {
                requests: lifecycle_requests,
            },
            lifecycle_operation: TokioMutex::new(()),
            activation: TokioMutex::new(ActivationState::Dormant),
            pending_input_gate: Mutex::new(Some(pending_input_gate)),
            input_gate_control,
            provider_input,
            cancellation,
            task: Mutex::new(None),
            input_task: Mutex::new(None),
            requested_end: Mutex::new(None),
            live: AtomicBool::new(true),
            active: AtomicBool::new(false),
            terminal: AtomicBool::new(false),
            cleanup_complete: AtomicBool::new(false),
            cleanup_notify: Notify::new(),
            gate,
            input,
            ai_events,
        })
    }

    fn emit_ai_event(&self, kind: InProcessAiEventKind, reason: Option<&str>) {
        let reason = reason.map(|value| value.chars().take(256).collect());
        let media_binding = self
            .media_binding
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let _ = self.ai_events.send(InProcessAiEvent {
            ai_session_id: self.ai_session_id.clone(),
            connection_id: self.connection_id.clone(),
            binding_generation: media_binding.binding_generation,
            media_binding,
            kind,
            reason,
        });
    }

    async fn flush_caller_input(&self) -> Result<()> {
        self.input_gate_control.flush().await?;
        let mut provider_input = self.provider_input.lock().await;
        while provider_input.try_recv().is_ok() {}
        Ok(())
    }

    async fn wait_for_cleanup(&self, timeout: Duration) -> Result<()> {
        if self.cleanup_complete.load(Ordering::Acquire) {
            return Ok(());
        }
        let notified = self.cleanup_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.cleanup_complete.load(Ordering::Acquire) {
            return Ok(());
        }
        tokio::time::timeout(timeout, notified).await.map_err(|_| {
            RvoipError::Adapter("in-process AI cleanup acknowledgement timed out".into())
        })
    }
}

struct TerminalHistory {
    capacity: usize,
    order: VecDeque<ConnectionId>,
    ids: HashSet<ConnectionId>,
}

impl TerminalHistory {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            order: VecDeque::with_capacity(capacity),
            ids: HashSet::with_capacity(capacity),
        }
    }

    fn insert(&mut self, id: ConnectionId) {
        if !self.ids.insert(id.clone()) {
            return;
        }
        self.order.push_back(id);
        if self.order.len() > self.capacity {
            if let Some(expired) = self.order.pop_front() {
                self.ids.remove(&expired);
            }
        }
    }

    fn contains(&self, id: &ConnectionId) -> bool {
        self.ids.contains(id)
    }
}

/// Sanitized adapter-owned resource counts for readiness and leak checks.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct InProcessAiResourceSnapshot {
    pub live_routes: usize,
    pub active_sessions: usize,
    pub held_sessions: usize,
    pub running_session_tasks: usize,
    pub running_media_tasks: usize,
}

/// First-party outbound adapter for transport-neutral in-process AI workers.
pub struct InProcessAiAdapter {
    config: InProcessAiConfig,
    factory: Arc<dyn InProcessAiSessionFactory>,
    draining: AtomicBool,
    admission_gate: Mutex<()>,
    routes: Arc<dashmap::DashMap<ConnectionId, Arc<Route>>>,
    session_routes: Arc<dashmap::DashMap<AiSessionId, ConnectionId>>,
    events: mpsc::Sender<AdapterEvent>,
    event_receiver: Mutex<Option<mpsc::Receiver<AdapterEvent>>>,
    lifecycle: AdapterLifecycleSinkSlot,
    ai_events: broadcast::Sender<InProcessAiEvent>,
    terminal_history: Arc<Mutex<TerminalHistory>>,
    tools: Mutex<HashMap<String, RegisteredTools>>,
}

struct RegisteredTools {
    /// Weak: the Orchestrator owns this adapter.
    orchestrator: Weak<Orchestrator>,
    executor: Arc<dyn ToolExecutor>,
    limit: Duration,
}

impl Drop for InProcessAiAdapter {
    fn drop(&mut self) {
        for route in self.routes.iter() {
            route.live.store(false, Ordering::Release);
            route.active.store(false, Ordering::Release);
            route.cancellation.cancel();
            route.gate.stop_now();
            route.stream.deactivate();
            if let Some(task) = route
                .task
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
            {
                task.abort();
            }
            if let Some(task) = route
                .input_task
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
            {
                task.abort();
            }
        }
        self.routes.clear();
        self.session_routes.clear();
    }
}

impl InProcessAiAdapter {
    pub fn new(
        config: InProcessAiConfig,
        factory: Arc<dyn InProcessAiSessionFactory>,
    ) -> Result<Arc<Self>> {
        config.validate()?;
        let (events, event_receiver) = mpsc::channel(config.event_queue_capacity);
        let (ai_events, _) = broadcast::channel(config.event_queue_capacity);
        Ok(Arc::new(Self {
            terminal_history: Arc::new(Mutex::new(TerminalHistory::new(
                config.terminal_history_capacity,
            ))),
            config,
            factory,
            draining: AtomicBool::new(false),
            admission_gate: Mutex::new(()),
            routes: Arc::new(dashmap::DashMap::new()),
            session_routes: Arc::new(dashmap::DashMap::new()),
            events,
            event_receiver: Mutex::new(Some(event_receiver)),
            lifecycle: AdapterLifecycleSinkSlot::default(),
            ai_events,
            tools: Mutex::default(),
        }))
    }

    pub fn echo(config: InProcessAiConfig) -> Result<Arc<Self>> {
        Self::new(config, Arc::new(EchoAiSessionFactory))
    }

    /// Let agents call the tools of `executor`. A call uses them when its
    /// [`AiProviderReferences::tools`] is `name`; its session then gets them
    /// from [`InProcessAiMedia::tools`]. Each tool call may take `limit`, or
    /// [`AiAttachOptions::DEFAULT_TOOL_TIMEOUT`] when that is `None`.
    ///
    /// `orchestrator` is the one this adapter is registered with. It publishes
    /// `Event::AiToolIntent` and `Event::AiToolCompleted`, and the adapter does
    /// not keep it alive.
    ///
    /// Registering a `name` again replaces its executor and limit for calls
    /// originated from then on. A call already originated keeps the ones it
    /// has. A call that names tools nobody registered is still originated, with
    /// a warning if this adapter has other tools, and each tool call fails.
    ///
    /// Fails when `name` is not a valid provider reference: up to 128 ASCII
    /// letters, digits and `-_.:/`.
    pub fn register_tools(
        &self,
        orchestrator: &Arc<Orchestrator>,
        name: impl Into<String>,
        executor: Arc<dyn ToolExecutor>,
        limit: Option<Duration>,
    ) -> Result<()> {
        let name = name.into();
        validate_provider_reference(&name)?;
        let registered = RegisteredTools {
            orchestrator: Arc::downgrade(orchestrator),
            executor,
            limit: limit.unwrap_or(AiAttachOptions::DEFAULT_TOOL_TIMEOUT),
        };
        let replaced = self
            .tools
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(name, registered);
        // Outside the lock: dropping an executor runs application code.
        drop(replaced);
        Ok(())
    }

    /// The tools `name` stands for, for a new call.
    fn tools_for(
        &self,
        name: &str,
        connection_id: &ConnectionId,
        ended: &CancellationToken,
    ) -> ToolRunner {
        let tools = self
            .tools
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Any entry knows the Orchestrator, which reports the failed calls.
        let Some(any) = tools.values().next() else {
            return ToolRunner::default();
        };
        let registered = tools.get(name);
        let runner = ToolRunner::new(
            Weak::clone(&registered.unwrap_or(any).orchestrator),
            connection_id.clone(),
            registered.map(|tools| Arc::clone(&tools.executor)),
            registered.unwrap_or(any).limit,
            ended.clone(),
        );
        let unknown = registered.is_none();
        drop(tools);
        if unknown {
            tracing::warn!(
                tools = name,
                "in-process AI call names tools that are not registered; its tool calls will fail"
            );
        }
        runner
    }

    /// Close admission synchronously before enumerating retained sessions.
    /// An originate operation that already created its dormant provider state
    /// must cross the same gate before publication, so it either linearizes
    /// before this call and is included in the drain or fails closed.
    pub fn begin_drain(&self) -> bool {
        let _admission = self
            .admission_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        !self.draining.swap(true, Ordering::AcqRel)
    }

    #[must_use]
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }

    /// Reject new sessions and end every retained dormant or active route
    /// within one caller-supplied budget.
    pub async fn drain(self: &Arc<Self>, timeout: Duration) -> Result<()> {
        self.begin_drain();
        let connection_ids = self
            .routes
            .iter()
            .map(|entry| entry.key().clone())
            .collect::<Vec<_>>();
        let mut tasks = tokio::task::JoinSet::new();
        for connection_id in connection_ids {
            let adapter = Arc::clone(self);
            tasks.spawn(async move { adapter.end(connection_id, EndReason::Cancelled).await });
        }
        let completed = tokio::time::timeout(timeout, async {
            while let Some(result) = tasks.join_next().await {
                result.map_err(|error| {
                    RvoipError::Adapter(format!("in-process AI drain task failed: {error}"))
                })??;
            }
            Result::<()>::Ok(())
        })
        .await;
        match completed {
            Ok(result) => result?,
            Err(_) => {
                tasks.abort_all();
                return Err(RvoipError::Adapter(
                    "in-process AI drain deadline expired".into(),
                ));
            }
        }
        if self.resource_snapshot() != InProcessAiResourceSnapshot::default() {
            return Err(RvoipError::InvalidState(
                "in-process AI drain retained session resources",
            ));
        }
        Ok(())
    }

    async fn set_mute(
        &self,
        connection_id: ConnectionId,
        direction: MuteDirection,
        muted: bool,
    ) -> Result<()> {
        let route = self
            .routes
            .get(&connection_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| RvoipError::ConnectionNotFound(connection_id.clone()))?;
        if !route.live.load(Ordering::Acquire) || !route.active.load(Ordering::Acquire) {
            return Err(RvoipError::InvalidState(
                "in-process AI session is not active",
            ));
        }
        // Serialise with hold/resume so a mute cannot interleave with a
        // lifecycle transition's flush and acknowledgement.
        let _operation = route.lifecycle_operation.lock().await;
        let (input, output) = match direction {
            MuteDirection::Send => (Some(muted), None),
            MuteDirection::Receive => (None, Some(muted)),
            MuteDirection::Both => (Some(muted), Some(muted)),
        };
        route.gate.set_muted(input, output).await?;
        if muted && input.is_some() {
            // Caller audio queued before the fence must not reach the
            // provider after mute returns.
            tokio::time::timeout(
                self.config.lifecycle_ack_timeout,
                route.flush_caller_input(),
            )
            .await
            .map_err(|_| {
                RvoipError::Adapter("in-process AI mute input flush timed out".into())
            })??;
        }
        Ok(())
    }

    pub fn resource_snapshot(&self) -> InProcessAiResourceSnapshot {
        let mut snapshot = InProcessAiResourceSnapshot::default();
        for route in self.routes.iter() {
            if !route.live.load(Ordering::Acquire) {
                continue;
            }
            snapshot.live_routes += 1;
            if route.active.load(Ordering::Acquire) {
                snapshot.active_sessions += 1;
            }
            if route.gate.state() == InProcessAiLifecycleState::Paused {
                snapshot.held_sessions += 1;
            }
            if route
                .task
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_ref()
                .is_some_and(|task| !task.is_finished())
            {
                snapshot.running_session_tasks += 1;
            }
            if route
                .input_task
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_ref()
                .is_some_and(|task| !task.is_finished())
            {
                snapshot.running_media_tasks += 1;
            }
        }
        snapshot
    }

    /// Subscribe to typed, bounded AI lifecycle events.
    pub fn subscribe_ai_events(&self) -> broadcast::Receiver<InProcessAiEvent> {
        self.ai_events.subscribe()
    }

    /// Resolve the current generation-qualified media identity without
    /// exposing provider state.
    pub fn session_binding(&self, ai_session_id: &AiSessionId) -> Option<AiMediaBinding> {
        let connection_id = self
            .session_routes
            .get(ai_session_id)
            .map(|entry| entry.value().clone())?;
        let route = self
            .routes
            .get(&connection_id)
            .map(|entry| Arc::clone(entry.value()))?;
        if !route.live.load(Ordering::Acquire) {
            return None;
        }
        let binding = route
            .media_binding
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        Some(binding)
    }

    /// Rebind retained provider state to the next authoritative core binding
    /// generation. The provider acknowledges the typed request before the new
    /// generation becomes visible; stale and skipped generations fail closed.
    pub async fn rebind_session(
        &self,
        ai_session_id: &AiSessionId,
        expected: AiMediaBinding,
        next: AiMediaBinding,
    ) -> Result<AiMediaBinding> {
        let ai_connection_id = self
            .session_routes
            .get(ai_session_id)
            .map(|entry| entry.value().clone())
            .ok_or(RvoipError::InvalidState(
                "in-process AI session is not live",
            ))?;
        expected.validate()?;
        next.validate()?;
        let route = self
            .routes
            .get(&ai_connection_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| RvoipError::ConnectionNotFound(ai_connection_id.clone()))?;
        if !route.live.load(Ordering::Acquire) || !route.active.load(Ordering::Acquire) {
            return Err(RvoipError::InvalidState(
                "in-process AI session is not active",
            ));
        }
        let _operation = route.lifecycle_operation.lock().await;
        if !route.live.load(Ordering::Acquire) || !route.active.load(Ordering::Acquire) {
            return Err(RvoipError::InvalidState(
                "in-process AI session is not active",
            ));
        }
        let current = route
            .media_binding
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if current != expected
            || next.binding_generation
                != current
                    .binding_generation
                    .checked_add(1)
                    .ok_or(RvoipError::InvalidState(
                        "in-process AI binding generation exhausted",
                    ))?
        {
            return Err(RvoipError::InvalidState(
                "in-process AI rebind generation is stale or non-monotonic",
            ));
        }
        tokio::time::timeout(
            self.config.lifecycle_ack_timeout,
            route
                .lifecycle_control
                .rebind(route.gate.state(), next.clone()),
        )
        .await
        .map_err(|_| {
            RvoipError::Adapter("in-process AI rebind acknowledgement timed out".into())
        })??;
        if !route.live.load(Ordering::Acquire) || !route.active.load(Ordering::Acquire) {
            return Err(RvoipError::InvalidState(
                "in-process AI session ended during rebind",
            ));
        }
        *route
            .media_binding
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = next.clone();
        route.emit_ai_event(InProcessAiEventKind::Rebound, None);
        Ok(next)
    }

    async fn finish_route(&self, route: Arc<Route>, event: AdapterEvent) -> Result<()> {
        finish_route(
            &self.routes,
            &self.session_routes,
            &self.events,
            &self.lifecycle,
            &self.terminal_history,
            self.config.lifecycle_ack_timeout,
            route,
            event,
        )
        .await
    }
}

async fn finish_route(
    routes: &dashmap::DashMap<ConnectionId, Arc<Route>>,
    session_routes: &dashmap::DashMap<AiSessionId, ConnectionId>,
    events: &mpsc::Sender<AdapterEvent>,
    lifecycle: &AdapterLifecycleSinkSlot,
    terminal_history: &Mutex<TerminalHistory>,
    lifecycle_ack_timeout: Duration,
    route: Arc<Route>,
    event: AdapterEvent,
) -> Result<()> {
    if route
        .terminal
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return route.wait_for_cleanup(lifecycle_ack_timeout).await;
    }
    finish_claimed_route(
        routes,
        session_routes,
        events,
        lifecycle,
        terminal_history,
        lifecycle_ack_timeout,
        route,
        event,
    )
    .await;
    Ok(())
}

async fn finish_claimed_route(
    routes: &dashmap::DashMap<ConnectionId, Arc<Route>>,
    session_routes: &dashmap::DashMap<AiSessionId, ConnectionId>,
    events: &mpsc::Sender<AdapterEvent>,
    lifecycle: &AdapterLifecycleSinkSlot,
    terminal_history: &Mutex<TerminalHistory>,
    lifecycle_ack_timeout: Duration,
    route: Arc<Route>,
    event: AdapterEvent,
) {
    route.live.store(false, Ordering::Release);
    route.active.store(false, Ordering::Release);
    route.cancellation.cancel();
    if tokio::time::timeout(lifecycle_ack_timeout, route.gate.stop())
        .await
        .is_err()
    {
        route.gate.stop_now();
    }
    route.stream.deactivate();
    if let Some(input_task) = route
        .input_task
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
    {
        input_task.abort();
    }
    routes.remove_if(&route.connection_id, |_, current| {
        Arc::ptr_eq(current, &route)
    });
    session_routes.remove_if(&route.ai_session_id, |_, connection_id| {
        connection_id == &route.connection_id
    });
    terminal_history
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(route.connection_id.clone());
    route.cleanup_complete.store(true, Ordering::Release);
    route.cleanup_notify.notify_waiters();
    match &event {
        AdapterEvent::Failed { .. } => {
            route.emit_ai_event(InProcessAiEventKind::Failed, Some("session_failed"));
        }
        _ => route.emit_ai_event(InProcessAiEventKind::Stopped, Some("session_stopped")),
    }
    let _ = lifecycle.queue_or_deliver_terminal(events, event).await;
}

#[async_trait]
impl ConnectionAdapter for InProcessAiAdapter {
    fn transport(&self) -> Transport {
        Transport::InProcessAi
    }

    fn kind(&self) -> AdapterKind {
        AdapterKind::Interop
    }

    fn lifecycle_capabilities(&self) -> AdapterLifecycleCapabilities {
        AdapterLifecycleCapabilities {
            authoritative_liveness: true,
            // This adapter is outbound-only. It can never publish an inbound
            // connection, so the atomic inbound contract is satisfied
            // vacuously and it is safe to compose with a fail-closed gate.
            atomic_inbound_handoff: true,
            terminal_fallback: true,
            staged_outbound_activation: true,
        }
    }

    fn install_lifecycle_sink(&self, sink: Arc<dyn AdapterLifecycleSink>) -> Result<()> {
        self.lifecycle
            .install(sink)
            .map_err(|_| RvoipError::InvalidState("in-process AI lifecycle sink already installed"))
    }

    fn is_connection_live(&self, connection_id: &ConnectionId) -> bool {
        self.routes
            .get(connection_id)
            .is_some_and(|route| route.live.load(Ordering::Acquire))
    }

    async fn originate(&self, request: OriginateRequest) -> Result<ConnectionHandle> {
        if self.is_draining() {
            return Err(RvoipError::AdmissionRejected(
                "in-process AI adapter is draining",
            ));
        }
        if request.direction != Direction::Outbound {
            return Err(RvoipError::AdmissionRejected(
                "in-process AI originate requires outbound direction",
            ));
        }
        if request.transport != Some(Transport::InProcessAi) {
            return Err(RvoipError::AdmissionRejected(
                "in-process AI originate requires InProcessAi transport",
            ));
        }
        let context = if request.context.is_empty() {
            AiOriginateContext::default()
        } else {
            request
                .context
                .downcast_arc::<AiOriginateContext>()
                .map(|context| (*context).clone())
                .ok_or(RvoipError::AdmissionRejected(
                    "in-process AI originate context type mismatch",
                ))?
        };
        context.validate()?;
        let ai_session_id = context.ai_session_id.clone().unwrap_or_else(|| {
            AiSessionId::from_string(format!("aisess_{}", request.session_id.as_str()))
        });
        let tools = context.providers.tools.clone();
        let session_request = InProcessAiSessionRequest {
            ai_session_id: ai_session_id.clone(),
            session_id: request.session_id.clone(),
            participant_id: request.participant_id.clone(),
            target: request.target,
            codec: self.config.codec.clone(),
            providers: context.providers,
            resume_policy: context.resume_policy,
            trace: context.trace,
        };
        let session = self.factory.create(session_request).await?;
        let _admission = self
            .admission_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.is_draining() {
            return Err(RvoipError::AdmissionRejected(
                "in-process AI adapter is draining",
            ));
        }
        let connection_id = ConnectionId::new();
        let route = Route::new(
            ai_session_id.clone(),
            connection_id.clone(),
            self.config.codec.clone(),
            self.config.media_queue_capacity,
            session,
            self.ai_events.clone(),
            self.config.gated_input,
        );
        if let Some(name) = tools {
            let tools = self.tools_for(&name, &connection_id, &route.cancellation);
            if let Some(media) = route
                .media
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_mut()
            {
                media.tools = tools;
            }
        }
        let connection = Connection {
            id: connection_id.clone(),
            session_id: request.session_id,
            participant_id: request.participant_id,
            transport: Transport::InProcessAi,
            direction: Direction::Outbound,
            state: ConnectionState::Connecting,
            capabilities: self.config.capabilities(),
            negotiated_codecs: NegotiatedCodecs {
                audio: Some(self.config.codec.clone()),
                video: None,
            },
            streams: vec![MediaStreamHandle::new(
                Arc::clone(&route.stream) as Arc<dyn MediaStream>
            )],
            messaging_enabled: false,
            transport_handle: TransportHandle(Arc::new(InProcessAiTransportHandle {
                connection_id: connection_id.clone(),
            })),
            opened_at: chrono::Utc::now(),
            closed_at: None,
        };
        match self.session_routes.entry(ai_session_id) {
            dashmap::mapref::entry::Entry::Vacant(entry) => {
                entry.insert(connection_id.clone());
            }
            dashmap::mapref::entry::Entry::Occupied(_) => {
                return Err(RvoipError::AdmissionRejected(
                    "in-process AI session ID is already live",
                ));
            }
        }
        if self
            .routes
            .insert(connection_id.clone(), Arc::clone(&route))
            .is_some()
        {
            self.session_routes
                .remove_if(&route.ai_session_id, |_, current| current == &connection_id);
            return Err(RvoipError::AdmissionRejected(
                "in-process AI connection ID collided",
            ));
        }
        route.emit_ai_event(InProcessAiEventKind::Created, None);
        Ok(ConnectionHandle::new(connection))
    }

    async fn activate_outbound(&self, connection_id: ConnectionId) -> Result<()> {
        const ACTIVATION_STATE_ERROR: &str = "in-process AI activation state is incomplete";
        const EVENT_RECEIVER_ERROR: &str = "in-process AI event receiver is unavailable";

        let route = self
            .routes
            .get(&connection_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| RvoipError::ConnectionNotFound(connection_id.clone()))?;
        // Hold this lock through activation so exact concurrent retries await
        // one authoritative result instead of observing the early `active`
        // publication while setup can still fail.
        let mut activation = route.activation.lock().await;
        match *activation {
            ActivationState::Active => {
                return if route.live.load(Ordering::Acquire) {
                    Ok(())
                } else {
                    Err(RvoipError::ConnectionNotFound(connection_id))
                };
            }
            ActivationState::Failed(detail) => {
                return Err(RvoipError::InvalidState(detail));
            }
            ActivationState::Dormant => {}
        }

        let pending_input_gate = route
            .pending_input_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        let session = route
            .session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        let media = route
            .media
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        let session_lifecycle = route
            .session_lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        let (Some(pending_input_gate), Some(session), Some(media), Some(session_lifecycle)) =
            (pending_input_gate, session, media, session_lifecycle)
        else {
            *activation = ActivationState::Failed(ACTIVATION_STATE_ERROR);
            drop(activation);
            let _ = self
                .finish_route(
                    route,
                    AdapterEvent::Failed {
                        connection_id,
                        detail: ACTIVATION_STATE_ERROR.into(),
                    },
                )
                .await;
            return Err(RvoipError::InvalidState(ACTIVATION_STATE_ERROR));
        };

        route.stream.activate();
        let input_gate = Arc::clone(&route.gate);
        let input_cancellation = route.cancellation.clone();
        let input_task = tokio::spawn(async move {
            pending_input_gate.run(input_gate, input_cancellation).await;
        });
        *route
            .input_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(input_task.abort_handle());
        route.active.store(true, Ordering::Release);
        if self
            .events
            .send(AdapterEvent::Connected {
                connection_id: connection_id.clone(),
            })
            .await
            .is_err()
        {
            *activation = ActivationState::Failed(EVENT_RECEIVER_ERROR);
            drop(activation);
            let _ = self
                .finish_route(
                    route,
                    AdapterEvent::Failed {
                        connection_id,
                        detail: EVENT_RECEIVER_ERROR.into(),
                    },
                )
                .await;
            return Err(RvoipError::InvalidState(EVENT_RECEIVER_ERROR));
        }
        route.emit_ai_event(InProcessAiEventKind::Activated, None);
        let routes = Arc::clone(&self.routes);
        let session_routes = Arc::clone(&self.session_routes);
        let events = self.events.clone();
        let lifecycle = self.lifecycle.clone();
        let terminal_history = Arc::clone(&self.terminal_history);
        let lifecycle_ack_timeout = self.config.lifecycle_ack_timeout;
        let task_route = Arc::clone(&route);
        let cancellation = route.cancellation.clone();
        let task = tokio::spawn(async move {
            let result = session.run(media, session_lifecycle, cancellation).await;
            let event = if let Some(reason) = task_route
                .requested_end
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
            {
                AdapterEvent::Ended {
                    connection_id: task_route.connection_id.clone(),
                    reason,
                }
            } else if result.is_ok() {
                AdapterEvent::Ended {
                    connection_id: task_route.connection_id.clone(),
                    reason: EndReason::Normal,
                }
            } else {
                AdapterEvent::Failed {
                    connection_id: task_route.connection_id.clone(),
                    detail: "in-process AI session failed".into(),
                }
            };
            let _ = finish_route(
                &routes,
                &session_routes,
                &events,
                &lifecycle,
                &terminal_history,
                lifecycle_ack_timeout,
                task_route,
                event,
            )
            .await;
        });
        *route
            .task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(task.abort_handle());
        *activation = ActivationState::Active;
        Ok(())
    }

    async fn accept(&self, connection_id: ConnectionId) -> Result<()> {
        if self.is_connection_live(&connection_id) {
            Ok(())
        } else {
            Err(RvoipError::ConnectionNotFound(connection_id))
        }
    }

    async fn reject(&self, connection_id: ConnectionId, _reason: RejectReason) -> Result<()> {
        self.end(connection_id, EndReason::Cancelled).await
    }

    async fn end(&self, connection_id: ConnectionId, reason: EndReason) -> Result<()> {
        let Some(route) = self
            .routes
            .get(&connection_id)
            .map(|entry| Arc::clone(entry.value()))
        else {
            return if self
                .terminal_history
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains(&connection_id)
            {
                Ok(())
            } else {
                Err(RvoipError::ConnectionNotFound(connection_id))
            };
        };
        *route
            .requested_end
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(reason.clone());
        route.cancellation.cancel();
        let owns_cleanup = route
            .terminal
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        if owns_cleanup {
            // Only the task that wins terminal ownership may abort the
            // provider task. If natural completion already owns cleanup,
            // aborting here could strand the route after its terminal claim.
            if let Some(task) = route
                .task
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
            {
                task.abort();
            }
            let routes = Arc::clone(&self.routes);
            let session_routes = Arc::clone(&self.session_routes);
            let events = self.events.clone();
            let lifecycle = self.lifecycle.clone();
            let terminal_history = Arc::clone(&self.terminal_history);
            let lifecycle_ack_timeout = self.config.lifecycle_ack_timeout;
            let cleanup_route = Arc::clone(&route);
            tokio::spawn(async move {
                finish_claimed_route(
                    &routes,
                    &session_routes,
                    &events,
                    &lifecycle,
                    &terminal_history,
                    lifecycle_ack_timeout,
                    cleanup_route,
                    AdapterEvent::Ended {
                        connection_id,
                        reason,
                    },
                )
                .await;
            });
        }
        route
            .wait_for_cleanup(self.config.lifecycle_ack_timeout)
            .await
    }

    async fn hold(&self, connection_id: ConnectionId) -> Result<()> {
        let route = self
            .routes
            .get(&connection_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| RvoipError::ConnectionNotFound(connection_id.clone()))?;
        if !route.live.load(Ordering::Acquire) || !route.active.load(Ordering::Acquire) {
            return Err(RvoipError::InvalidState(
                "in-process AI session is not active",
            ));
        }
        let operation = route.lifecycle_operation.lock().await;
        if route.gate.state() == InProcessAiLifecycleState::Paused {
            return Ok(());
        }
        let hold_result = tokio::time::timeout(self.config.lifecycle_ack_timeout, async {
            route.gate.pause().await?;
            route.flush_caller_input().await?;
            route
                .lifecycle_control
                .transition(InProcessAiLifecycleState::Paused)
                .await
        })
        .await
        .map_err(|_| RvoipError::Adapter("in-process AI hold acknowledgement timed out".into()))
        .and_then(|result| result);
        let Err(hold_error) = hold_result else {
            route.emit_ai_event(InProcessAiEventKind::Paused, None);
            return Ok(());
        };

        // A failed hold may have crossed the media fence or reached the
        // provider. Restore both sides before returning an error. If the
        // provider cannot prove the rollback, end the route rather than leave
        // an apparently active but permanently silent AI service.
        if route.gate.state() == InProcessAiLifecycleState::Paused {
            let rollback_result = tokio::time::timeout(self.config.lifecycle_ack_timeout, async {
                route.flush_caller_input().await?;
                route.gate.resume().await?;
                route
                    .lifecycle_control
                    .transition(InProcessAiLifecycleState::Running)
                    .await
            })
            .await
            .map_err(|_| RvoipError::Adapter("in-process AI hold rollback timed out".into()))
            .and_then(|result| result);
            if rollback_result.is_err() {
                drop(operation);
                let _ = self
                    .end(
                        connection_id,
                        EndReason::Failed {
                            detail: "in-process AI hold rollback failed".into(),
                        },
                    )
                    .await;
                return Err(RvoipError::Adapter(
                    "in-process AI hold failed and rollback could not be acknowledged".into(),
                ));
            }
        }
        Err(hold_error)
    }

    async fn resume(&self, connection_id: ConnectionId) -> Result<()> {
        let route = self
            .routes
            .get(&connection_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| RvoipError::ConnectionNotFound(connection_id.clone()))?;
        if !route.live.load(Ordering::Acquire) || !route.active.load(Ordering::Acquire) {
            return Err(RvoipError::InvalidState(
                "in-process AI session is not active",
            ));
        }
        let operation = route.lifecycle_operation.lock().await;
        if route.gate.state() == InProcessAiLifecycleState::Running {
            return Ok(());
        }
        let resume_result = tokio::time::timeout(self.config.lifecycle_ack_timeout, async {
            route.flush_caller_input().await?;
            route.gate.resume().await?;
            route
                .lifecycle_control
                .transition(InProcessAiLifecycleState::Running)
                .await
        })
        .await
        .map_err(|_| RvoipError::Adapter("in-process AI resume acknowledgement timed out".into()))
        .and_then(|result| result);
        if let Err(resume_error) = resume_result {
            drop(operation);
            let _ = self
                .end(
                    connection_id,
                    EndReason::Failed {
                        detail: "in-process AI resume failed".into(),
                    },
                )
                .await;
            return Err(resume_error);
        }
        route.emit_ai_event(InProcessAiEventKind::Resumed, None);
        Ok(())
    }

    async fn transfer(&self, _connection_id: ConnectionId, _target: TransferTarget) -> Result<()> {
        Err(RvoipError::NotImplemented("in-process AI transfer"))
    }

    async fn streams(&self, connection_id: ConnectionId) -> Result<Vec<Arc<dyn MediaStream>>> {
        let route = self
            .routes
            .get(&connection_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| RvoipError::ConnectionNotFound(connection_id))?;
        if !route.active.load(Ordering::Acquire) || !route.live.load(Ordering::Acquire) {
            return Ok(Vec::new());
        }
        Ok(vec![Arc::clone(&route.stream) as Arc<dyn MediaStream>])
    }

    async fn send_message(&self, _connection_id: ConnectionId, _message: Message) -> Result<()> {
        Err(RvoipError::NotImplemented("in-process AI messaging"))
    }

    async fn send_data_message(
        &self,
        _connection_id: ConnectionId,
        _message: DataMessage,
    ) -> Result<()> {
        Err(RvoipError::NotImplemented("in-process AI data messaging"))
    }

    /// Deliver caller keypresses to the AI session, all or none, in order.
    ///
    /// Returns `NotImplemented` when the session does not accept DTMF. While
    /// the Connection is held or its input is muted the keypresses are
    /// discarded and this returns `Ok`, as caller audio is.
    async fn send_dtmf(
        &self,
        connection_id: ConnectionId,
        digits: &str,
        duration_ms: u32,
    ) -> Result<()> {
        let route = self
            .routes
            .get(&connection_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| RvoipError::ConnectionNotFound(connection_id))?;
        let Some(input) = &route.input else {
            return Err(RvoipError::NotImplemented("in-process AI DTMF"));
        };
        let events = digits
            .chars()
            .map(|digit| DialogInputEvent::dtmf(digit, duration_ms))
            .collect::<Option<Vec<_>>>()
            .ok_or(RvoipError::AdmissionRejected(
                "in-process AI DTMF accepts only 0-9, *, # and A-D",
            ))?;
        if events.is_empty() {
            return Ok(());
        }
        // Held through the send, so nothing crosses a hold or mute fence.
        let _transition = route.gate.transition.read().await;
        if !route.live.load(Ordering::Acquire)
            || !route.active.load(Ordering::Acquire)
            || route.gate.state() == InProcessAiLifecycleState::Stopped
        {
            return Err(RvoipError::InvalidState(
                "in-process AI session is not active",
            ));
        }
        if !route.gate.admits_input() {
            return Ok(());
        }
        let permits = input
            .try_reserve_many(events.len())
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(()) => {
                    RvoipError::AdmissionRejected("in-process AI input queue is full")
                }
                mpsc::error::TrySendError::Closed(()) => {
                    RvoipError::InvalidState("in-process AI session is not reading input")
                }
            })?;
        for (permit, event) in permits.zip(events) {
            permit.send(event);
        }
        Ok(())
    }

    fn dtmf_input_support(&self, connection_id: &ConnectionId) -> InputSupport {
        match self.routes.get(connection_id) {
            Some(route) if route.input.is_some() => InputSupport::Supported,
            Some(_) => InputSupport::Unsupported,
            None => InputSupport::Unknown,
        }
    }

    async fn renegotiate_media(
        &self,
        _connection_id: ConnectionId,
        capabilities: CapabilityDescriptor,
    ) -> Result<NegotiatedCodecs> {
        if capabilities
            .audio_codecs
            .iter()
            .any(|codec| codec == &self.config.codec)
        {
            Ok(NegotiatedCodecs {
                audio: Some(self.config.codec.clone()),
                video: None,
            })
        } else {
            Err(RvoipError::UnsupportedCodec(
                "in-process AI codec is fixed".into(),
            ))
        }
    }

    /// Mute one direction of the AI Connection without pausing the
    /// provider session.
    ///
    /// Directions are Connection-scoped, as for other adapters (the Vapi
    /// adapter maps `Receive` to `mute-assistant`):
    ///
    /// - `Receive` fences the AI's output. [`InProcessAiMedia::send`]
    ///   discards frames and returns `Ok(())`, so the provider keeps
    ///   listening, thinking and pacing, but nothing it says reaches the
    ///   caller ("listening only").
    /// - `Send` fences caller audio toward the AI. Queued caller audio is
    ///   flushed, and [`InProcessAiMedia::recv`] delivers nothing until
    ///   unmute.
    /// - `Both` does both.
    ///
    /// The flags change under the same transition fence hold/resume use, so
    /// once this returns no frame in a muted direction crosses until the
    /// matching unmute returns. Agent frames the provider handed over before
    /// the call may already be queued in the media graph. Mute is
    /// idempotent, independent of hold/resume and preserved across them.
    async fn mute(&self, connection_id: ConnectionId, direction: MuteDirection) -> Result<()> {
        self.set_mute(connection_id, direction, true).await
    }

    /// Undo [`Self::mute`] for `direction`. Idempotent.
    async fn unmute(&self, connection_id: ConnectionId, direction: MuteDirection) -> Result<()> {
        self.set_mute(connection_id, direction, false).await
    }

    fn subscribe_events(&self) -> mpsc::Receiver<AdapterEvent> {
        self.event_receiver
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
            .unwrap_or_else(|| mpsc::channel(1).1)
    }

    fn capabilities(&self) -> CapabilityDescriptor {
        self.config.capabilities()
    }

    async fn verify_request_signature(
        &self,
        _connection_id: ConnectionId,
        _signature: SignatureHeaders,
    ) -> Result<IdentityAssurance> {
        Ok(IdentityAssurance::Anonymous)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use bytes::Bytes;
    use chrono::Utc;
    use rvoip_core::conversation::ConversationPolicy;
    use rvoip_core::session::SessionMedium;
    use rvoip_core::{Config, Orchestrator, TenantId};

    use super::*;

    struct RecordingFactory {
        created: Arc<AtomicBool>,
        running: Arc<AtomicBool>,
    }

    struct RecordingSession {
        running: Arc<AtomicBool>,
    }

    struct RequestCapturingFactory {
        request: Mutex<Option<oneshot::Sender<InProcessAiSessionRequest>>>,
        bindings: mpsc::UnboundedSender<AiMediaBinding>,
    }

    struct RebindRecordingSession {
        bindings: mpsc::UnboundedSender<AiMediaBinding>,
    }

    #[async_trait]
    impl InProcessAiSessionFactory for RequestCapturingFactory {
        async fn create(
            &self,
            request: InProcessAiSessionRequest,
        ) -> Result<Box<dyn InProcessAiSession>> {
            if let Some(sender) = self
                .request
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
            {
                let _ = sender.send(request);
            }
            Ok(Box::new(RebindRecordingSession {
                bindings: self.bindings.clone(),
            }))
        }
    }

    #[async_trait]
    impl InProcessAiSession for RebindRecordingSession {
        async fn run(
            self: Box<Self>,
            _media: InProcessAiMedia,
            mut lifecycle: InProcessAiSessionLifecycle,
            cancellation: CancellationToken,
        ) -> Result<()> {
            loop {
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => return Ok(()),
                    request = lifecycle.recv() => {
                        let Some(request) = request else { return Ok(()) };
                        if let Some(binding) = request.binding() {
                            let _ = self.bindings.send(binding.clone());
                        }
                        request.acknowledge();
                    }
                }
            }
        }
    }

    struct BusyInputFactory {
        started: Arc<Notify>,
        release: Arc<Notify>,
        lifecycle: mpsc::UnboundedSender<watch::Receiver<InProcessAiLifecycleState>>,
        observed: mpsc::UnboundedSender<Bytes>,
    }

    struct BusyInputSession {
        started: Arc<Notify>,
        release: Arc<Notify>,
        lifecycle: mpsc::UnboundedSender<watch::Receiver<InProcessAiLifecycleState>>,
        observed: mpsc::UnboundedSender<Bytes>,
    }

    #[async_trait]
    impl InProcessAiSessionFactory for BusyInputFactory {
        async fn create(
            &self,
            _request: InProcessAiSessionRequest,
        ) -> Result<Box<dyn InProcessAiSession>> {
            Ok(Box::new(BusyInputSession {
                started: Arc::clone(&self.started),
                release: Arc::clone(&self.release),
                lifecycle: self.lifecycle.clone(),
                observed: self.observed.clone(),
            }))
        }
    }

    #[async_trait]
    impl InProcessAiSession for BusyInputSession {
        async fn run(
            self: Box<Self>,
            mut media: InProcessAiMedia,
            mut session_lifecycle: InProcessAiSessionLifecycle,
            cancellation: CancellationToken,
        ) -> Result<()> {
            let _ = self.lifecycle.send(media.subscribe_lifecycle());
            self.started.notify_one();
            loop {
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => return Ok(()),
                    request = session_lifecycle.recv() => {
                        let Some(request) = request else { return Ok(()) };
                        request.acknowledge();
                    }
                    _ = self.release.notified() => break,
                }
            }
            if let Some(frame) = media.recv().await {
                let _ = self.observed.send(frame.payload);
            }
            cancellation.cancelled().await;
            Ok(())
        }
    }

    struct CompletingFactory {
        started: Arc<Notify>,
        release: Arc<Notify>,
    }

    struct CompletingSession {
        started: Arc<Notify>,
        release: Arc<Notify>,
    }

    struct RejectPauseFactory;

    struct RejectPauseSession;

    #[async_trait]
    impl InProcessAiSessionFactory for RejectPauseFactory {
        async fn create(
            &self,
            _request: InProcessAiSessionRequest,
        ) -> Result<Box<dyn InProcessAiSession>> {
            Ok(Box::new(RejectPauseSession))
        }
    }

    #[async_trait]
    impl InProcessAiSession for RejectPauseSession {
        async fn run(
            self: Box<Self>,
            mut media: InProcessAiMedia,
            mut lifecycle: InProcessAiSessionLifecycle,
            cancellation: CancellationToken,
        ) -> Result<()> {
            let mut pending: Option<MediaFrame> = None;
            loop {
                if let Some(frame) = pending.take() {
                    tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => return Ok(()),
                        request = lifecycle.recv() => {
                            let Some(request) = request else { return Ok(()) };
                            if request.state() == InProcessAiLifecycleState::Paused {
                                drop(request);
                            } else {
                                request.acknowledge();
                            }
                            pending = Some(frame);
                        }
                        result = media.send(frame.clone()) => result?,
                    }
                } else {
                    tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => return Ok(()),
                        request = lifecycle.recv() => {
                            let Some(request) = request else { return Ok(()) };
                            if request.state() == InProcessAiLifecycleState::Paused {
                                drop(request);
                            } else {
                                request.acknowledge();
                            }
                        }
                        frame = media.recv() => {
                            let Some(frame) = frame else { return Ok(()) };
                            pending = Some(frame);
                        }
                    }
                }
            }
        }
    }

    struct QuiescingFactory {
        provider_started: Arc<Notify>,
        pause_received: Arc<Notify>,
        allow_quiescence: Arc<Notify>,
        provider_cancelled: Arc<AtomicBool>,
    }

    struct QuiescingSession {
        provider_started: Arc<Notify>,
        pause_received: Arc<Notify>,
        allow_quiescence: Arc<Notify>,
        provider_cancelled: Arc<AtomicBool>,
    }

    struct ProviderAttemptGuard(Arc<AtomicBool>);

    impl Drop for ProviderAttemptGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    #[async_trait]
    impl InProcessAiSessionFactory for QuiescingFactory {
        async fn create(
            &self,
            _request: InProcessAiSessionRequest,
        ) -> Result<Box<dyn InProcessAiSession>> {
            Ok(Box::new(QuiescingSession {
                provider_started: Arc::clone(&self.provider_started),
                pause_received: Arc::clone(&self.pause_received),
                allow_quiescence: Arc::clone(&self.allow_quiescence),
                provider_cancelled: Arc::clone(&self.provider_cancelled),
            }))
        }
    }

    #[async_trait]
    impl InProcessAiSession for QuiescingSession {
        async fn run(
            self: Box<Self>,
            mut media: InProcessAiMedia,
            mut lifecycle: InProcessAiSessionLifecycle,
            cancellation: CancellationToken,
        ) -> Result<()> {
            let Some(frame) = media.recv().await else {
                return Ok(());
            };
            let provider_started = Arc::clone(&self.provider_started);
            let provider_cancelled = Arc::clone(&self.provider_cancelled);
            let mut provider_attempt = Box::pin(async move {
                let _guard = ProviderAttemptGuard(provider_cancelled);
                provider_started.notify_one();
                std::future::pending::<()>().await;
            });
            let request = tokio::select! {
                biased;
                _ = cancellation.cancelled() => return Ok(()),
                request = lifecycle.recv() => request,
                _ = &mut provider_attempt => unreachable!("provider attempt is deliberately pending"),
            };
            drop(provider_attempt);
            let Some(request) = request else {
                return Ok(());
            };
            if request.state() != InProcessAiLifecycleState::Paused {
                return Err(RvoipError::InvalidState(
                    "quiescing session expected a pause",
                ));
            }
            self.pause_received.notify_one();
            tokio::select! {
                _ = cancellation.cancelled() => return Ok(()),
                _ = self.allow_quiescence.notified() => {}
            }
            request.acknowledge();
            loop {
                let request = tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => return Ok(()),
                    request = lifecycle.recv() => request,
                };
                let Some(request) = request else {
                    return Ok(());
                };
                let running = request.state() == InProcessAiLifecycleState::Running;
                request.acknowledge();
                if running {
                    break;
                }
            }
            media.send(frame).await?;
            cancellation.cancelled().await;
            Ok(())
        }
    }

    #[async_trait]
    impl InProcessAiSessionFactory for CompletingFactory {
        async fn create(
            &self,
            _request: InProcessAiSessionRequest,
        ) -> Result<Box<dyn InProcessAiSession>> {
            Ok(Box::new(CompletingSession {
                started: Arc::clone(&self.started),
                release: Arc::clone(&self.release),
            }))
        }
    }

    #[async_trait]
    impl InProcessAiSession for CompletingSession {
        async fn run(
            self: Box<Self>,
            _media: InProcessAiMedia,
            _lifecycle: InProcessAiSessionLifecycle,
            cancellation: CancellationToken,
        ) -> Result<()> {
            self.started.notify_one();
            tokio::select! {
                _ = cancellation.cancelled() => {}
                _ = self.release.notified() => {}
            }
            Ok(())
        }
    }

    #[async_trait]
    impl InProcessAiSessionFactory for RecordingFactory {
        async fn create(
            &self,
            _request: InProcessAiSessionRequest,
        ) -> Result<Box<dyn InProcessAiSession>> {
            self.created.store(true, Ordering::Release);
            Ok(Box::new(RecordingSession {
                running: Arc::clone(&self.running),
            }))
        }
    }

    #[async_trait]
    impl InProcessAiSession for RecordingSession {
        async fn run(
            self: Box<Self>,
            _media: InProcessAiMedia,
            _lifecycle: InProcessAiSessionLifecycle,
            cancellation: CancellationToken,
        ) -> Result<()> {
            self.running.store(true, Ordering::Release);
            cancellation.cancelled().await;
            Ok(())
        }
    }

    struct TranscriptFactory;

    struct TranscriptSession {
        session_label: String,
    }

    #[async_trait]
    impl InProcessAiSessionFactory for TranscriptFactory {
        async fn create(
            &self,
            request: InProcessAiSessionRequest,
        ) -> Result<Box<dyn InProcessAiSession>> {
            Ok(Box::new(TranscriptSession {
                session_label: request.ai_session_id.to_string(),
            }))
        }
    }

    #[async_trait]
    impl InProcessAiSession for TranscriptSession {
        async fn run(
            self: Box<Self>,
            mut media: InProcessAiMedia,
            mut lifecycle: InProcessAiSessionLifecycle,
            cancellation: CancellationToken,
        ) -> Result<()> {
            let mut turn = 0_u64;
            loop {
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => return Ok(()),
                    request = lifecycle.recv() => {
                        let Some(request) = request else { return Ok(()) };
                        request.acknowledge();
                    }
                    frame = media.recv() => {
                        let Some(mut frame) = frame else { return Ok(()) };
                        turn += 1;
                        frame.payload = Bytes::from(format!(
                            "{}:{turn}:{}",
                            self.session_label,
                            String::from_utf8_lossy(&frame.payload),
                        ));
                        media.send(frame).await?;
                    }
                }
            }
        }
    }

    fn originate_request(config: &InProcessAiConfig) -> OriginateRequest {
        OriginateRequest::new(
            SessionId::new(),
            ParticipantId::new(),
            "assistant-with-sensitive-options",
            Direction::Outbound,
            config.capabilities(),
        )
        .with_transport(Transport::InProcessAi)
    }

    fn test_frame(stream_id: StreamId, payload: &'static [u8], timestamp_rtp: u32) -> MediaFrame {
        MediaFrame {
            stream_id,
            kind: StreamKind::Audio,
            payload: Bytes::from_static(payload),
            timestamp_rtp,
            captured_at: Utc::now(),
            payload_type: Some(PCM_S16LE_PAYLOAD_TYPE),
        }
    }

    #[tokio::test]
    async fn bounded_provider_output_queue_backpressures_without_dropping() {
        let gate = InProcessAiMediaGate::new();
        let (stream, media, _input_gate, _input_control) = InProcessAiMediaStream::new(
            InProcessAiConfig::default().codec,
            1,
            Arc::clone(&gate),
            None,
        );
        stream.activate();
        let mut output = stream
            .reserve_frames_in()
            .expect("reserve bounded provider output")
            .commit();
        let media = Arc::new(media);
        let first = test_frame(stream.id(), b"first", 320);
        let second = test_frame(stream.id(), b"second", 640);

        media
            .send(first.clone())
            .await
            .expect("fill one-frame provider output queue");
        let blocked = {
            let media = Arc::clone(&media);
            let second = second.clone();
            tokio::spawn(async move { media.send(second).await })
        };
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(
            !blocked.is_finished(),
            "a full bounded provider queue must apply backpressure"
        );
        assert_eq!(
            output.recv().await.expect("first queued frame").payload,
            first.payload
        );
        blocked
            .await
            .expect("backpressured send task")
            .expect("second send resumes after capacity is released");
        assert_eq!(
            output.recv().await.expect("second queued frame").payload,
            second.payload,
            "backpressure must preserve FIFO data without dropping"
        );
        assert!(output.try_recv().is_err(), "queue emitted an extra frame");
    }

    #[tokio::test]
    async fn end_and_reject_before_activation_release_every_resource() {
        let config = InProcessAiConfig::default();
        let adapter = InProcessAiAdapter::echo(config.clone()).expect("valid echo adapter");
        let mut events = adapter.subscribe_events();

        for reject in [false, true] {
            let handle = adapter
                .originate(originate_request(&config))
                .await
                .expect("prepare dormant AI route");
            let connection_id = handle.connection.id;
            assert_eq!(
                adapter.resource_snapshot(),
                InProcessAiResourceSnapshot {
                    live_routes: 1,
                    ..InProcessAiResourceSnapshot::default()
                }
            );
            if reject {
                adapter
                    .reject(connection_id.clone(), RejectReason::Decline)
                    .await
                    .expect("reject dormant route");
            } else {
                adapter
                    .end(connection_id.clone(), EndReason::Cancelled)
                    .await
                    .expect("end dormant route");
            }
            assert_eq!(
                adapter.resource_snapshot(),
                InProcessAiResourceSnapshot::default()
            );
            assert!(!adapter.is_connection_live(&connection_id));
            assert!(matches!(
                events.recv().await,
                Some(AdapterEvent::Ended { connection_id: observed, reason: EndReason::Cancelled })
                    if observed == connection_id
            ));
        }
    }

    #[tokio::test]
    async fn two_sessions_isolate_queues_transcripts_and_lifecycle() {
        let config = InProcessAiConfig {
            media_queue_capacity: 2,
            ..InProcessAiConfig::default()
        };
        let adapter = InProcessAiAdapter::new(config.clone(), Arc::new(TranscriptFactory))
            .expect("valid transcript adapter");
        let mut events = adapter.subscribe_events();
        let first_session = AiSessionId::from_string("aisess_isolation_first");
        let second_session = AiSessionId::from_string("aisess_isolation_second");
        let first = adapter
            .originate(originate_request(&config).with_context(AiOriginateContext {
                ai_session_id: Some(first_session.clone()),
                ..AiOriginateContext::default()
            }))
            .await
            .expect("prepare first transcript session")
            .connection
            .id;
        let second = adapter
            .originate(originate_request(&config).with_context(AiOriginateContext {
                ai_session_id: Some(second_session.clone()),
                ..AiOriginateContext::default()
            }))
            .await
            .expect("prepare second transcript session")
            .connection
            .id;
        adapter
            .activate_outbound(first.clone())
            .await
            .expect("activate first session");
        adapter
            .activate_outbound(second.clone())
            .await
            .expect("activate second session");
        for expected in [&first, &second] {
            assert!(matches!(
                events.recv().await,
                Some(AdapterEvent::Connected { connection_id }) if &connection_id == expected
            ));
        }
        assert_eq!(
            adapter.resource_snapshot(),
            InProcessAiResourceSnapshot {
                live_routes: 2,
                active_sessions: 2,
                held_sessions: 0,
                running_session_tasks: 2,
                running_media_tasks: 2,
            }
        );

        let first_stream = adapter
            .streams(first.clone())
            .await
            .expect("first streams")
            .pop()
            .expect("first audio stream");
        let second_stream = adapter
            .streams(second.clone())
            .await
            .expect("second streams")
            .pop()
            .expect("second audio stream");
        let first_input = first_stream.try_frames_out().expect("first input");
        let second_input = second_stream.try_frames_out().expect("second input");
        let mut first_output = first_stream
            .reserve_frames_in()
            .expect("first output")
            .commit();
        let mut second_output = second_stream
            .reserve_frames_in()
            .expect("second output")
            .commit();

        first_input
            .send(test_frame(first_stream.id(), b"alpha", 320))
            .await
            .expect("first turn one");
        second_input
            .send(test_frame(second_stream.id(), b"beta", 320))
            .await
            .expect("second turn one");
        first_input
            .send(test_frame(first_stream.id(), b"gamma", 640))
            .await
            .expect("first turn two");
        assert_eq!(
            first_output
                .recv()
                .await
                .expect("first response one")
                .payload,
            Bytes::from_static(b"aisess_isolation_first:1:alpha")
        );
        assert_eq!(
            second_output
                .recv()
                .await
                .expect("second response one")
                .payload,
            Bytes::from_static(b"aisess_isolation_second:1:beta")
        );
        assert_eq!(
            first_output
                .recv()
                .await
                .expect("first response two")
                .payload,
            Bytes::from_static(b"aisess_isolation_first:2:gamma")
        );

        adapter
            .hold(first.clone())
            .await
            .expect("hold only first session");
        second_input
            .send(test_frame(second_stream.id(), b"delta", 640))
            .await
            .expect("second session remains writable");
        assert_eq!(
            second_output
                .recv()
                .await
                .expect("second response two")
                .payload,
            Bytes::from_static(b"aisess_isolation_second:2:delta")
        );
        assert_eq!(adapter.resource_snapshot().held_sessions, 1);
        adapter
            .end(first, EndReason::Normal)
            .await
            .expect("end first session");
        assert_eq!(adapter.resource_snapshot().live_routes, 1);
        second_input
            .send(test_frame(second_stream.id(), b"epsilon", 960))
            .await
            .expect("surviving session turn");
        assert_eq!(
            second_output
                .recv()
                .await
                .expect("surviving session response")
                .payload,
            Bytes::from_static(b"aisess_isolation_second:3:epsilon")
        );
        adapter
            .end(second, EndReason::Normal)
            .await
            .expect("end second session");
        assert_eq!(
            adapter.resource_snapshot(),
            InProcessAiResourceSnapshot::default()
        );
        assert!(adapter.session_binding(&first_session).is_none());
        assert!(adapter.session_binding(&second_session).is_none());
    }

    #[tokio::test]
    async fn drain_rejects_admission_and_converges_dormant_and_active_routes() {
        let config = InProcessAiConfig::default();
        let adapter = InProcessAiAdapter::echo(config.clone()).expect("valid echo adapter");
        let _events = adapter.subscribe_events();
        let dormant = adapter
            .originate(originate_request(&config))
            .await
            .expect("prepare dormant route")
            .connection
            .id;
        let active = adapter
            .originate(originate_request(&config))
            .await
            .expect("prepare active route")
            .connection
            .id;
        adapter
            .activate_outbound(active.clone())
            .await
            .expect("activate route before drain");
        assert_eq!(adapter.resource_snapshot().live_routes, 2);

        adapter
            .drain(Duration::from_secs(1))
            .await
            .expect("drain all retained routes");
        assert!(adapter.is_draining());
        assert_eq!(
            adapter.resource_snapshot(),
            InProcessAiResourceSnapshot::default()
        );
        assert!(!adapter.is_connection_live(&dormant));
        assert!(!adapter.is_connection_live(&active));
        assert!(matches!(
            adapter.originate(originate_request(&config)).await,
            Err(RvoipError::AdmissionRejected(
                "in-process AI adapter is draining"
            ))
        ));
        adapter
            .drain(Duration::from_secs(1))
            .await
            .expect("repeated drain is idempotent");
    }

    #[tokio::test]
    async fn outbound_only_adapter_composes_with_fail_closed_ingress() {
        let orchestrator = Orchestrator::new(Config::default());
        let _admissions = orchestrator
            .install_inbound_admission_gate(1, Duration::from_secs(1))
            .expect("install gate before adapters");
        let adapter =
            InProcessAiAdapter::echo(InProcessAiConfig::default()).expect("valid AI adapter");
        assert!(adapter
            .lifecycle_capabilities()
            .supports_fail_closed_inbound());
        orchestrator
            .register(adapter as Arc<dyn ConnectionAdapter>)
            .expect("outbound-only AI adapter should coexist with gated ingress");
        orchestrator.drain_connection_lifecycle_tasks().await;
    }

    #[tokio::test]
    async fn session_remains_dormant_until_outbound_activation() {
        let created = Arc::new(AtomicBool::new(false));
        let running = Arc::new(AtomicBool::new(false));
        let config = InProcessAiConfig::default();
        let adapter = InProcessAiAdapter::new(
            config.clone(),
            Arc::new(RecordingFactory {
                created: Arc::clone(&created),
                running: Arc::clone(&running),
            }),
        )
        .expect("valid adapter");
        let mut events = adapter.subscribe_events();

        let handle = adapter
            .originate(originate_request(&config))
            .await
            .expect("prepare AI connection");
        let connection_id = handle.connection.id;

        assert!(created.load(Ordering::Acquire));
        assert!(!running.load(Ordering::Acquire));
        assert!(adapter
            .streams(connection_id.clone())
            .await
            .expect("query dormant streams")
            .is_empty());

        adapter
            .activate_outbound(connection_id.clone())
            .await
            .expect("activate AI connection");
        assert!(matches!(
            events.recv().await,
            Some(AdapterEvent::Connected { connection_id: observed }) if observed == connection_id
        ));
        tokio::time::timeout(Duration::from_secs(1), async {
            while !running.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("AI session starts after activation");

        adapter
            .end(connection_id.clone(), EndReason::Cancelled)
            .await
            .expect("end AI connection");
        assert!(matches!(
            events.recv().await,
            Some(AdapterEvent::Ended { connection_id: observed, reason: EndReason::Cancelled })
                if observed == connection_id
        ));
        assert!(!adapter.is_connection_live(&connection_id));
    }

    #[tokio::test]
    async fn concurrent_activation_retries_await_the_same_failure() {
        let config = InProcessAiConfig::default();
        let adapter = InProcessAiAdapter::echo(config.clone()).expect("valid AI adapter");
        drop(adapter.subscribe_events());
        let handle = adapter
            .originate(originate_request(&config))
            .await
            .expect("prepare AI connection");
        let connection_id = handle.connection.id;
        let route = adapter
            .routes
            .get(&connection_id)
            .map(|entry| Arc::clone(entry.value()))
            .expect("prepared route");
        let activation_guard = route.activation.lock().await;
        let first_adapter = Arc::clone(&adapter);
        let first_id = connection_id.clone();
        let first = tokio::spawn(async move { first_adapter.activate_outbound(first_id).await });
        let second_adapter = Arc::clone(&adapter);
        let second_id = connection_id.clone();
        let second = tokio::spawn(async move { second_adapter.activate_outbound(second_id).await });
        tokio::time::timeout(Duration::from_secs(1), async {
            while Arc::strong_count(&route) < 4 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("both activation retries reached the shared state");
        drop(activation_guard);

        for result in [first.await.unwrap(), second.await.unwrap()] {
            assert!(matches!(
                result,
                Err(RvoipError::InvalidState(
                    "in-process AI event receiver is unavailable"
                ))
            ));
        }
        assert!(!adapter.is_connection_live(&connection_id));
    }

    #[tokio::test]
    async fn hold_waits_for_provider_quiescence_and_resume_reuses_pending_work() {
        let provider_started = Arc::new(Notify::new());
        let pause_received = Arc::new(Notify::new());
        let allow_quiescence = Arc::new(Notify::new());
        let provider_cancelled = Arc::new(AtomicBool::new(false));
        let config = InProcessAiConfig::default();
        let adapter = InProcessAiAdapter::new(
            config.clone(),
            Arc::new(QuiescingFactory {
                provider_started: Arc::clone(&provider_started),
                pause_received: Arc::clone(&pause_received),
                allow_quiescence: Arc::clone(&allow_quiescence),
                provider_cancelled: Arc::clone(&provider_cancelled),
            }),
        )
        .expect("valid adapter");
        let mut events = adapter.subscribe_events();
        let handle = adapter
            .originate(originate_request(&config))
            .await
            .expect("prepare AI connection");
        let connection_id = handle.connection.id;
        adapter
            .activate_outbound(connection_id.clone())
            .await
            .expect("activate AI connection");
        assert!(matches!(
            events.recv().await,
            Some(AdapterEvent::Connected { .. })
        ));
        let stream = adapter
            .streams(connection_id.clone())
            .await
            .expect("query stream")
            .into_iter()
            .next()
            .expect("one AI stream");
        let mut output = stream
            .reserve_frames_in()
            .expect("reserve provider output")
            .commit();
        let input = stream.try_frames_out().expect("caller input");
        let frame = MediaFrame {
            stream_id: stream.id(),
            kind: StreamKind::Audio,
            payload: Bytes::from_static(b"pending-provider-turn"),
            timestamp_rtp: 320,
            captured_at: Utc::now(),
            payload_type: Some(PCM_S16LE_PAYLOAD_TYPE),
        };
        input
            .send(frame.clone())
            .await
            .expect("send provider input");
        provider_started.notified().await;

        let held_adapter = Arc::clone(&adapter);
        let held_id = connection_id.clone();
        let hold = tokio::spawn(async move { held_adapter.hold(held_id).await });
        pause_received.notified().await;
        assert!(provider_cancelled.load(Ordering::Acquire));
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(
            !hold.is_finished(),
            "hold acknowledged before provider quiescence"
        );
        allow_quiescence.notify_one();
        hold.await.unwrap().expect("provider acknowledged hold");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), output.recv())
                .await
                .is_err(),
            "held provider output crossed the media fence"
        );

        adapter
            .resume(connection_id.clone())
            .await
            .expect("resume quiesced provider");
        let resumed = tokio::time::timeout(Duration::from_secs(1), output.recv())
            .await
            .expect("resumed output deadline")
            .expect("resumed provider output");
        assert_eq!(resumed.payload, frame.payload);
        adapter
            .end(connection_id, EndReason::Normal)
            .await
            .expect("end quiescence test");
    }

    #[tokio::test]
    async fn rejected_hold_rolls_media_and_provider_back_to_running() {
        let config = InProcessAiConfig::default();
        let adapter = InProcessAiAdapter::new(config.clone(), Arc::new(RejectPauseFactory))
            .expect("valid adapter");
        let mut events = adapter.subscribe_events();
        let handle = adapter
            .originate(originate_request(&config))
            .await
            .expect("prepare AI connection");
        let connection_id = handle.connection.id;
        adapter
            .activate_outbound(connection_id.clone())
            .await
            .expect("activate AI connection");
        assert!(matches!(
            events.recv().await,
            Some(AdapterEvent::Connected { .. })
        ));
        let stream = adapter
            .streams(connection_id.clone())
            .await
            .expect("query stream")
            .into_iter()
            .next()
            .expect("one AI stream");
        let mut output = stream
            .reserve_frames_in()
            .expect("reserve provider output")
            .commit();
        let input = stream.try_frames_out().expect("caller input");

        assert!(adapter.hold(connection_id.clone()).await.is_err());
        assert_eq!(
            adapter
                .routes
                .get(&connection_id)
                .expect("live route after rollback")
                .gate
                .state(),
            InProcessAiLifecycleState::Running
        );
        let frame = MediaFrame {
            stream_id: stream.id(),
            kind: StreamKind::Audio,
            payload: Bytes::from_static(b"after-hold-rollback"),
            timestamp_rtp: 640,
            captured_at: Utc::now(),
            payload_type: Some(PCM_S16LE_PAYLOAD_TYPE),
        };
        input
            .send(frame.clone())
            .await
            .expect("send after rollback");
        let echoed = tokio::time::timeout(Duration::from_secs(1), output.recv())
            .await
            .expect("rollback output deadline")
            .expect("rollback provider output");
        assert_eq!(echoed.payload, frame.payload);
        adapter
            .end(connection_id, EndReason::Normal)
            .await
            .expect("end rollback test");
    }

    #[tokio::test]
    async fn echo_session_is_a_bidirectional_media_stream_with_rollback() {
        let config = InProcessAiConfig::default();
        let adapter = InProcessAiAdapter::echo(config.clone()).expect("valid echo adapter");
        let mut events = adapter.subscribe_events();
        let handle = adapter
            .originate(originate_request(&config))
            .await
            .expect("prepare echo connection");
        let connection_id = handle.connection.id;
        adapter
            .activate_outbound(connection_id.clone())
            .await
            .expect("activate echo connection");
        assert!(matches!(
            events.recv().await,
            Some(AdapterEvent::Connected { .. })
        ));

        let stream = adapter
            .streams(connection_id.clone())
            .await
            .expect("query active stream")
            .into_iter()
            .next()
            .expect("one audio stream");
        let reservation = stream
            .reserve_frames_in()
            .expect("reserve AI output receiver");
        drop(reservation);
        let mut agent_output = stream
            .reserve_frames_in()
            .expect("rolled-back receiver is restored")
            .commit();
        let caller_input = stream.try_frames_out().expect("caller input sender");
        let frame = MediaFrame {
            stream_id: stream.id(),
            kind: StreamKind::Audio,
            payload: Bytes::from_static(b"pcm"),
            timestamp_rtp: 320,
            captured_at: Utc::now(),
            payload_type: Some(PCM_S16LE_PAYLOAD_TYPE),
        };
        caller_input
            .send(frame.clone())
            .await
            .expect("send caller PCM");
        let echoed = tokio::time::timeout(Duration::from_secs(1), agent_output.recv())
            .await
            .expect("echo deadline")
            .expect("echo frame");
        assert_eq!(echoed.payload, frame.payload);
        assert_eq!(echoed.timestamp_rtp, frame.timestamp_rtp);
        assert_eq!(echoed.payload_type, frame.payload_type);

        adapter
            .end(connection_id, EndReason::Normal)
            .await
            .expect("end echo connection");
    }

    /// Deliver one caller frame the way a media graph does: through the gated
    /// input when the stream offers one, else through `frames_out` (the input
    /// pump). Returns whether the frame crossed the gate; a frame sent to the
    /// pump counts as crossed here.
    async fn deliver_caller_frame(stream: &Arc<dyn MediaStream>, frame: MediaFrame) -> bool {
        match stream.try_gated_frames_out() {
            Some(input) => match input.admission() {
                GatedFrameAdmission::Open => {
                    let permit = input
                        .channel()
                        .reserve()
                        .await
                        .expect("provider input open");
                    input.commit(permit, frame)
                }
                GatedFrameAdmission::Discard => false,
                GatedFrameAdmission::Closed => panic!("gated input closed while live"),
            },
            None => {
                stream
                    .try_frames_out()
                    .expect("caller input sender")
                    .send(frame)
                    .await
                    .expect("send caller PCM");
                true
            }
        }
    }

    async fn active_echo_route(
        gated_input: bool,
    ) -> (Arc<InProcessAiAdapter>, ConnectionId, Arc<dyn MediaStream>) {
        let config = InProcessAiConfig::default().with_gated_input(gated_input);
        let adapter = InProcessAiAdapter::echo(config.clone()).expect("valid echo adapter");
        let mut events = adapter.subscribe_events();
        let handle = adapter
            .originate(originate_request(&config))
            .await
            .expect("prepare echo connection");
        let connection_id = handle.connection.id;
        let dormant = adapter
            .routes
            .get(&connection_id)
            .map(|route| Arc::clone(&route.stream))
            .expect("dormant route");
        assert!(
            dormant.try_gated_frames_out().is_none(),
            "a dormant stream offers no input"
        );
        adapter
            .activate_outbound(connection_id.clone())
            .await
            .expect("activate echo connection");
        assert!(matches!(
            events.recv().await,
            Some(AdapterEvent::Connected { .. })
        ));
        let stream = adapter
            .streams(connection_id.clone())
            .await
            .expect("query active stream")
            .into_iter()
            .next()
            .expect("one audio stream");
        (adapter, connection_id, stream)
    }

    /// The gated input hands the AI session the same caller frames, in
    /// order, as the input pump. It discards while held (even a frame that
    /// reserved room before the hold), flows again after resume without
    /// replaying held audio, and closes with the route.
    #[tokio::test]
    async fn gated_input_matches_the_input_pump_and_honours_hold_and_end() {
        assert!(!InProcessAiConfig::default().gated_input);
        let mut received_by_mode = Vec::new();
        for gated_input in [false, true] {
            let (adapter, connection_id, stream) = active_echo_route(gated_input).await;
            assert_eq!(stream.try_gated_frames_out().is_some(), gated_input);
            let mut agent_output = stream
                .reserve_frames_in()
                .expect("reserve AI output receiver")
                .commit();
            let mut received = Vec::new();
            for index in 1..=6u32 {
                let frame = test_frame(stream.id(), b"pcm", index * 320);
                assert!(deliver_caller_frame(&stream, frame).await);
                let echoed = tokio::time::timeout(Duration::from_secs(1), agent_output.recv())
                    .await
                    .expect("echo deadline")
                    .expect("echo frame");
                received.push(echoed.timestamp_rtp);
            }

            adapter.hold(connection_id.clone()).await.expect("hold");
            if let Some(input) = stream.try_gated_frames_out() {
                assert_eq!(input.admission(), GatedFrameAdmission::Discard);
                let permit = input.channel().reserve().await.expect("room");
                assert!(
                    !input.commit(permit, test_frame(stream.id(), b"held", 7 * 320)),
                    "a frame crossed a held gate"
                );
            } else {
                deliver_caller_frame(&stream, test_frame(stream.id(), b"held", 7 * 320)).await;
            }
            adapter.resume(connection_id.clone()).await.expect("resume");
            assert!(deliver_caller_frame(&stream, test_frame(stream.id(), b"pcm", 8 * 320)).await);
            let echoed = tokio::time::timeout(Duration::from_secs(1), agent_output.recv())
                .await
                .expect("echo deadline")
                .expect("echo frame");
            assert_eq!(
                echoed.timestamp_rtp,
                8 * 320,
                "held audio was replayed after resume"
            );
            received.push(echoed.timestamp_rtp);

            let gated = stream.try_gated_frames_out();
            adapter
                .end(connection_id, EndReason::Normal)
                .await
                .expect("end echo connection");
            if let Some(input) = gated {
                assert_eq!(input.admission(), GatedFrameAdmission::Closed);
            }
            assert!(stream.try_gated_frames_out().is_none());
            assert_eq!(
                adapter.resource_snapshot(),
                InProcessAiResourceSnapshot::default()
            );
            received_by_mode.push(received);
        }
        assert_eq!(received_by_mode[0], received_by_mode[1]);
    }

    /// No per-frame task hop: the gated input does not go through the route's
    /// input pump task. With that task stopped, `frames_out` has no consumer
    /// left, yet every frame still reaches the AI session, in order, through
    /// the gated input.
    #[tokio::test]
    async fn gated_input_bypasses_the_input_pump_task() {
        for gated_input in [false, true] {
            let (adapter, connection_id, stream) = active_echo_route(gated_input).await;
            let mut agent_output = stream
                .reserve_frames_in()
                .expect("reserve AI output receiver")
                .commit();
            let pump_channel = stream.try_frames_out().expect("caller input sender");
            let route = adapter
                .routes
                .get(&connection_id)
                .map(|route| Arc::clone(route.value()))
                .expect("active route");
            let pump = route
                .input_task
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
                .expect("input pump task");
            pump.abort();
            tokio::time::timeout(Duration::from_secs(1), async {
                while !pump.is_finished() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("input pump stopped");
            assert!(
                pump_channel.is_closed(),
                "the input pump is the only consumer of frames_out"
            );

            if gated_input {
                for index in 1..=4u32 {
                    assert!(
                        deliver_caller_frame(&stream, test_frame(stream.id(), b"pcm", index * 320))
                            .await
                    );
                }
                for index in 1..=4u32 {
                    let echoed = tokio::time::timeout(Duration::from_secs(1), agent_output.recv())
                        .await
                        .expect("echo deadline")
                        .expect("echo frame");
                    assert_eq!(echoed.timestamp_rtp, index * 320);
                }
            } else {
                assert!(pump_channel
                    .send(test_frame(stream.id(), b"pcm", 320))
                    .await
                    .is_err());
            }
            let _ = adapter.end(connection_id, EndReason::Normal).await;
            tokio::time::timeout(Duration::from_secs(1), async {
                while adapter.resource_snapshot() != InProcessAiResourceSnapshot::default() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("route resources released");
        }
    }

    #[tokio::test]
    async fn hold_fences_media_without_restarting_session_and_stop_is_idempotent() {
        let config = InProcessAiConfig {
            lifecycle_ack_timeout: Duration::from_millis(250),
            ..InProcessAiConfig::default()
        };
        let adapter = InProcessAiAdapter::echo(config.clone()).expect("valid echo adapter");
        let mut events = adapter.subscribe_events();
        let handle = adapter
            .originate(originate_request(&config))
            .await
            .expect("prepare echo connection");
        let connection_id = handle.connection.id;
        assert_eq!(
            adapter.resource_snapshot(),
            InProcessAiResourceSnapshot {
                live_routes: 1,
                ..InProcessAiResourceSnapshot::default()
            }
        );
        adapter
            .activate_outbound(connection_id.clone())
            .await
            .expect("activate echo connection");
        assert!(matches!(
            events.recv().await,
            Some(AdapterEvent::Connected { .. })
        ));

        let stream = adapter
            .streams(connection_id.clone())
            .await
            .expect("query active stream")
            .into_iter()
            .next()
            .expect("one audio stream");
        let mut agent_output = stream
            .reserve_frames_in()
            .expect("reserve AI output receiver")
            .commit();
        let caller_input = stream.try_frames_out().expect("caller input sender");
        let frame = |payload: &'static [u8], timestamp_rtp| MediaFrame {
            stream_id: stream.id(),
            kind: StreamKind::Audio,
            payload: Bytes::from_static(payload),
            timestamp_rtp,
            captured_at: Utc::now(),
            payload_type: Some(PCM_S16LE_PAYLOAD_TYPE),
        };

        caller_input
            .send(frame(b"before-hold", 320))
            .await
            .expect("send pre-hold media");
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), agent_output.recv())
                .await
                .expect("pre-hold echo deadline")
                .expect("pre-hold echo")
                .payload,
            Bytes::from_static(b"before-hold")
        );

        tokio::time::timeout(
            config.lifecycle_ack_timeout,
            adapter.hold(connection_id.clone()),
        )
        .await
        .expect("bounded hold acknowledgement")
        .expect("hold");
        adapter
            .hold(connection_id.clone())
            .await
            .expect("repeated hold is idempotent");
        assert_eq!(
            adapter.resource_snapshot(),
            InProcessAiResourceSnapshot {
                live_routes: 1,
                active_sessions: 1,
                held_sessions: 1,
                running_session_tasks: 1,
                running_media_tasks: 1,
            }
        );

        caller_input
            .send(frame(b"during-hold", 640))
            .await
            .expect("held input remains a live bounded route");
        assert!(
            tokio::time::timeout(Duration::from_millis(75), agent_output.recv())
                .await
                .is_err(),
            "no provider media may cross after the hold acknowledgement"
        );

        tokio::time::timeout(
            config.lifecycle_ack_timeout,
            adapter.resume(connection_id.clone()),
        )
        .await
        .expect("bounded resume acknowledgement")
        .expect("resume");
        adapter
            .resume(connection_id.clone())
            .await
            .expect("repeated resume is idempotent");
        caller_input
            .send(frame(b"after-resume", 960))
            .await
            .expect("send resumed media");
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), agent_output.recv())
                .await
                .expect("resumed echo deadline")
                .expect("resumed echo")
                .payload,
            Bytes::from_static(b"after-resume")
        );

        adapter
            .end(connection_id.clone(), EndReason::Normal)
            .await
            .expect("stop session");
        adapter
            .end(connection_id.clone(), EndReason::Normal)
            .await
            .expect("repeated stop is idempotent");
        assert_eq!(
            adapter.resource_snapshot(),
            InProcessAiResourceSnapshot::default()
        );
        assert!(matches!(
            events.recv().await,
            Some(AdapterEvent::Ended { connection_id: observed, reason: EndReason::Normal })
                if observed == connection_id
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), events.recv())
                .await
                .is_err(),
            "idempotent stop must not emit a duplicate terminal event"
        );
    }

    #[tokio::test]
    async fn hold_discards_input_while_provider_is_busy_and_publishes_lifecycle() {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (lifecycle_tx, mut lifecycle_rx) = mpsc::unbounded_channel();
        let (observed_tx, mut observed_rx) = mpsc::unbounded_channel();
        let config = InProcessAiConfig::default();
        let adapter = InProcessAiAdapter::new(
            config.clone(),
            Arc::new(BusyInputFactory {
                started: Arc::clone(&started),
                release: Arc::clone(&release),
                lifecycle: lifecycle_tx,
                observed: observed_tx,
            }),
        )
        .expect("valid adapter");
        let mut events = adapter.subscribe_events();
        let handle = adapter
            .originate(originate_request(&config))
            .await
            .expect("prepare AI connection");
        let connection_id = handle.connection.id;
        adapter
            .activate_outbound(connection_id.clone())
            .await
            .expect("activate AI connection");
        assert!(matches!(
            events.recv().await,
            Some(AdapterEvent::Connected { .. })
        ));
        started.notified().await;
        let mut lifecycle = lifecycle_rx
            .recv()
            .await
            .expect("provider lifecycle receiver");
        assert_eq!(
            *lifecycle.borrow_and_update(),
            InProcessAiLifecycleState::Running
        );

        let stream = adapter
            .streams(connection_id.clone())
            .await
            .expect("query active stream")
            .into_iter()
            .next()
            .expect("one audio stream");
        let caller_input = stream.try_frames_out().expect("caller input sender");
        let frame = |payload: &'static [u8], timestamp_rtp| MediaFrame {
            stream_id: stream.id(),
            kind: StreamKind::Audio,
            payload: Bytes::from_static(payload),
            timestamp_rtp,
            captured_at: Utc::now(),
            payload_type: Some(PCM_S16LE_PAYLOAD_TYPE),
        };

        adapter
            .hold(connection_id.clone())
            .await
            .expect("hold busy provider");
        lifecycle.changed().await.expect("paused lifecycle update");
        assert_eq!(
            *lifecycle.borrow_and_update(),
            InProcessAiLifecycleState::Paused
        );
        caller_input
            .send(frame(b"held-input", 320))
            .await
            .expect("send held caller media");
        adapter
            .resume(connection_id.clone())
            .await
            .expect("resume busy provider");
        lifecycle.changed().await.expect("resumed lifecycle update");
        assert_eq!(
            *lifecycle.borrow_and_update(),
            InProcessAiLifecycleState::Running
        );

        release.notify_one();
        caller_input
            .send(frame(b"resumed-input", 640))
            .await
            .expect("send resumed caller media");
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), observed_rx.recv())
                .await
                .expect("provider input deadline")
                .expect("provider observed one frame"),
            Bytes::from_static(b"resumed-input"),
            "media captured while held must not replay after resume"
        );

        adapter
            .end(connection_id, EndReason::Normal)
            .await
            .expect("end AI connection");
        lifecycle.changed().await.expect("stopped lifecycle update");
        assert_eq!(
            *lifecycle.borrow_and_update(),
            InProcessAiLifecycleState::Stopped
        );
    }

    #[tokio::test]
    async fn end_waits_for_natural_cleanup_owner_instead_of_aborting_it() {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let config = InProcessAiConfig::default();
        let adapter = InProcessAiAdapter::new(
            config.clone(),
            Arc::new(CompletingFactory {
                started: Arc::clone(&started),
                release: Arc::clone(&release),
            }),
        )
        .expect("valid adapter");
        let mut events = adapter.subscribe_events();
        let handle = adapter
            .originate(originate_request(&config))
            .await
            .expect("prepare AI connection");
        let connection_id = handle.connection.id;
        adapter
            .activate_outbound(connection_id.clone())
            .await
            .expect("activate AI connection");
        assert!(matches!(
            events.recv().await,
            Some(AdapterEvent::Connected { .. })
        ));
        started.notified().await;

        let route = adapter
            .routes
            .get(&connection_id)
            .map(|entry| Arc::clone(entry.value()))
            .expect("live route");
        let transition = route.gate.transition.write().await;
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(1), async {
            while !route.terminal.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("natural completion claimed cleanup");

        let ending_adapter = Arc::clone(&adapter);
        let ending_connection = connection_id.clone();
        let ending = tokio::spawn(async move {
            ending_adapter
                .end(ending_connection, EndReason::Cancelled)
                .await
        });
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(
            !ending.is_finished(),
            "end must wait while the natural terminal owner is cleaning up"
        );
        drop(transition);
        ending.await.expect("end task").expect("end connection");

        assert!(!adapter.is_connection_live(&connection_id));
        assert_eq!(
            adapter.resource_snapshot(),
            InProcessAiResourceSnapshot::default()
        );
        assert!(matches!(
            events.recv().await,
            Some(AdapterEvent::Ended { connection_id: observed, reason: EndReason::Normal })
                if observed == connection_id
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), events.recv())
                .await
                .is_err(),
            "cleanup race must still emit exactly one terminal event"
        );
    }

    #[tokio::test]
    async fn orchestrator_originates_and_retires_ai_as_a_normal_connection() {
        let config = InProcessAiConfig::default();
        let adapter = InProcessAiAdapter::echo(config.clone()).expect("valid echo adapter");
        let orchestrator = Orchestrator::new(Config::default());
        orchestrator
            .register(Arc::clone(&adapter) as Arc<dyn ConnectionAdapter>)
            .expect("register AI adapter");
        let conversation_id = orchestrator
            .open_conversation(
                TenantId::new(),
                ConversationPolicy::default(),
                HashMap::new(),
            )
            .await
            .expect("open conversation");
        let session_id = orchestrator
            .start_session(conversation_id, SessionMedium::Voice, vec![])
            .await
            .expect("start voice session");
        let participant_id = ParticipantId::new();
        let handle = orchestrator
            .originate_connection(
                OriginateRequest::new(
                    session_id.clone(),
                    participant_id,
                    "assistant-profile",
                    Direction::Outbound,
                    config.capabilities(),
                )
                .with_transport(Transport::InProcessAi),
            )
            .await
            .expect("originate AI through core");
        let connection_id = handle.connection.id;
        assert_eq!(orchestrator.session_of(&connection_id), Some(session_id));
        assert_eq!(
            orchestrator
                .connection_transport(&connection_id)
                .expect("registered connection"),
            Transport::InProcessAi
        );

        orchestrator
            .end_connection(connection_id.clone(), EndReason::Normal)
            .await
            .expect("end AI through core");
        tokio::time::timeout(Duration::from_secs(1), async {
            while orchestrator.session_of(&connection_id).is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("core consumes AI terminal lifecycle");
    }

    #[tokio::test]
    async fn typed_session_context_rebind_and_events_fail_closed() {
        let config = InProcessAiConfig::default();
        let (request_tx, request_rx) = oneshot::channel();
        let (binding_tx, mut binding_rx) = mpsc::unbounded_channel();
        let adapter = InProcessAiAdapter::new(
            config.clone(),
            Arc::new(RequestCapturingFactory {
                request: Mutex::new(Some(request_tx)),
                bindings: binding_tx,
            }),
        )
        .expect("valid AI adapter");
        let mut adapter_events = adapter.subscribe_events();
        let mut ai_events = adapter.subscribe_ai_events();
        let ai_session_id = AiSessionId::from_string("aisess_external-1");
        let context = AiOriginateContext {
            ai_session_id: Some(ai_session_id.clone()),
            providers: AiProviderReferences {
                asr: Some("asr:fixture-v1".into()),
                dialogue: Some("dialogue:fixture-v1".into()),
                tts: Some("tts:fixture-v1".into()),
                tools: Some("tools:fixture-v1".into()),
            },
            resume_policy: AiResumePolicy::ResumeRetained,
            trace: AiTraceContext {
                application_call_id: Some("call_external-1".into()),
            },
        };
        let handle = adapter
            .originate(originate_request(&config).with_context(context.clone()))
            .await
            .expect("prepare typed AI session");
        let connection_id = handle.connection.id;
        let captured = request_rx.await.expect("factory receives typed request");
        assert_eq!(captured.ai_session_id, ai_session_id);
        assert_eq!(captured.providers, context.providers);
        assert_eq!(captured.resume_policy, AiResumePolicy::ResumeRetained);
        assert_eq!(captured.trace, context.trace);
        assert_eq!(
            ai_events.recv().await.expect("created event").kind,
            InProcessAiEventKind::Created
        );

        assert!(matches!(
            adapter
                .originate(originate_request(&config).with_context(context.clone()))
                .await,
            Err(RvoipError::AdmissionRejected(
                "in-process AI session ID is already live"
            ))
        ));
        assert!(matches!(
            adapter
                .originate(originate_request(&config).with_context(AiOriginateContext {
                    providers: AiProviderReferences {
                        asr: Some("invalid provider value".into()),
                        ..AiProviderReferences::default()
                    },
                    ..AiOriginateContext::default()
                }))
                .await,
            Err(RvoipError::AdmissionRejected(
                "in-process AI provider references must be bounded identifiers"
            ))
        ));
        assert!(matches!(
            adapter
                .originate(originate_request(&config).with_context("application-value"))
                .await,
            Err(RvoipError::AdmissionRejected(
                "in-process AI originate context type mismatch"
            ))
        ));

        adapter
            .activate_outbound(connection_id.clone())
            .await
            .expect("activate typed AI session");
        assert!(matches!(
            adapter_events.recv().await,
            Some(AdapterEvent::Connected { connection_id: observed }) if observed == connection_id
        ));
        assert_eq!(
            ai_events.recv().await.expect("activated event").kind,
            InProcessAiEventKind::Activated
        );
        adapter
            .hold(connection_id.clone())
            .await
            .expect("pause typed AI session");
        assert_eq!(
            ai_events.recv().await.expect("paused event").kind,
            InProcessAiEventKind::Paused
        );

        let initial = adapter
            .session_binding(&ai_session_id)
            .expect("stable session binding");
        assert_eq!(initial.binding_generation, 1);
        let next = AiMediaBinding {
            connection_id: ConnectionId::new(),
            binding_generation: 2,
        };
        assert!(matches!(
            adapter
                .rebind_session(&AiSessionId::new(), initial.clone(), next.clone())
                .await,
            Err(RvoipError::InvalidState(
                "in-process AI session is not live"
            ))
        ));
        assert!(matches!(
            adapter
                .rebind_session(
                    &ai_session_id,
                    initial.clone(),
                    AiMediaBinding {
                        connection_id: ConnectionId::from_string(""),
                        binding_generation: 2,
                    },
                )
                .await,
            Err(RvoipError::InvalidState(
                "in-process AI media binding is invalid"
            ))
        ));
        assert!(matches!(
            adapter
                .rebind_session(
                    &ai_session_id,
                    initial.clone(),
                    AiMediaBinding {
                        connection_id: next.connection_id.clone(),
                        binding_generation: 3,
                    },
                )
                .await,
            Err(RvoipError::InvalidState(
                "in-process AI rebind generation is stale or non-monotonic"
            ))
        ));
        let rebound = adapter
            .rebind_session(&ai_session_id, initial.clone(), next.clone())
            .await
            .expect("provider acknowledges exact next binding");
        assert_eq!(
            binding_rx.recv().await.expect("provider observed rebind"),
            next
        );
        assert_eq!(rebound, next);
        assert_ne!(rebound.connection_id, connection_id);
        assert_eq!(adapter.session_binding(&ai_session_id), Some(next.clone()));
        let rebound_event = ai_events.recv().await.expect("rebound event");
        assert_eq!(rebound_event.kind, InProcessAiEventKind::Rebound);
        assert_eq!(rebound_event.binding_generation, 2);
        assert_eq!(rebound_event.media_binding, next);
        assert!(matches!(
            adapter.rebind_session(&ai_session_id, initial, next).await,
            Err(RvoipError::InvalidState(
                "in-process AI rebind generation is stale or non-monotonic"
            ))
        ));

        adapter
            .resume(connection_id.clone())
            .await
            .expect("resume rebound AI session");
        assert_eq!(
            ai_events.recv().await.expect("resumed event").kind,
            InProcessAiEventKind::Resumed
        );
        adapter
            .end(connection_id.clone(), EndReason::Normal)
            .await
            .expect("stop rebound AI session");
        let stopped = ai_events.recv().await.expect("stopped event");
        assert_eq!(stopped.kind, InProcessAiEventKind::Stopped);
        assert_eq!(stopped.ai_session_id, ai_session_id);
        assert_eq!(stopped.connection_id, connection_id);
        assert_eq!(stopped.binding_generation, 2);
        assert_eq!(stopped.media_binding.binding_generation, 2);
        assert!(adapter.session_binding(&ai_session_id).is_none());
    }

    const MUTATION_STRESS_SEEDS: u64 = 256;

    fn stress_delay(seed: u64, lane: u64) -> u8 {
        let mut value = seed ^ lane.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((value ^ (value >> 31)) & 0x0f) as u8
    }

    async fn yield_for_seed(seed: u64, lane: u64) {
        for _ in 0..stress_delay(seed, lane) {
            tokio::task::yield_now().await;
        }
    }

    fn record_high_water(
        high_water: &mut InProcessAiResourceSnapshot,
        snapshot: InProcessAiResourceSnapshot,
    ) {
        high_water.live_routes = high_water.live_routes.max(snapshot.live_routes);
        high_water.active_sessions = high_water.active_sessions.max(snapshot.active_sessions);
        high_water.held_sessions = high_water.held_sessions.max(snapshot.held_sessions);
        high_water.running_session_tasks = high_water
            .running_session_tasks
            .max(snapshot.running_session_tasks);
        high_water.running_media_tasks = high_water
            .running_media_tasks
            .max(snapshot.running_media_tasks);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn seeded_lifecycle_rebind_races_are_fenced_and_converge() {
        let mut high_water = InProcessAiResourceSnapshot::default();

        for seed in 1..=MUTATION_STRESS_SEEDS {
            let config = InProcessAiConfig::default();
            let adapter = InProcessAiAdapter::echo(config.clone()).expect("valid echo adapter");
            let mut events = adapter.subscribe_events();
            let ai_session_id = AiSessionId::from_string(format!("aisess_stress_{seed}"));
            let handle = adapter
                .originate(originate_request(&config).with_context(AiOriginateContext {
                    ai_session_id: Some(ai_session_id.clone()),
                    ..AiOriginateContext::default()
                }))
                .await
                .unwrap_or_else(|error| panic!("seed {seed}: originate failed: {error}"));
            let connection_id = handle.connection.id;
            adapter
                .activate_outbound(connection_id.clone())
                .await
                .unwrap_or_else(|error| panic!("seed {seed}: activation failed: {error}"));
            assert!(matches!(
                events.recv().await,
                Some(AdapterEvent::Connected { connection_id: observed }) if observed == connection_id
            ));

            let active = adapter.resource_snapshot();
            assert_eq!(
                active,
                InProcessAiResourceSnapshot {
                    live_routes: 1,
                    active_sessions: 1,
                    held_sessions: 0,
                    running_session_tasks: 1,
                    running_media_tasks: 1,
                },
                "seed {seed}: active resource baseline"
            );
            record_high_water(&mut high_water, active);

            let initial = adapter
                .session_binding(&ai_session_id)
                .unwrap_or_else(|| panic!("seed {seed}: initial binding missing"));
            let next_a = AiMediaBinding {
                connection_id: ConnectionId::from_string(format!("stress_a_{seed}")),
                binding_generation: 2,
            };
            let next_b = AiMediaBinding {
                connection_id: ConnectionId::from_string(format!("stress_b_{seed}")),
                binding_generation: 2,
            };
            let race_with_end = seed % 4 == 0;
            let barrier = Arc::new(tokio::sync::Barrier::new(if race_with_end { 5 } else { 4 }));

            let hold = {
                let adapter = Arc::clone(&adapter);
                let connection_id = connection_id.clone();
                let barrier = Arc::clone(&barrier);
                tokio::spawn(async move {
                    barrier.wait().await;
                    yield_for_seed(seed, 1).await;
                    adapter.hold(connection_id).await
                })
            };
            let resume = {
                let adapter = Arc::clone(&adapter);
                let connection_id = connection_id.clone();
                let barrier = Arc::clone(&barrier);
                tokio::spawn(async move {
                    barrier.wait().await;
                    yield_for_seed(seed, 2).await;
                    adapter.resume(connection_id).await
                })
            };
            let rebind_a = {
                let adapter = Arc::clone(&adapter);
                let ai_session_id = ai_session_id.clone();
                let initial = initial.clone();
                let next = next_a.clone();
                let barrier = Arc::clone(&barrier);
                tokio::spawn(async move {
                    barrier.wait().await;
                    yield_for_seed(seed, 3).await;
                    adapter.rebind_session(&ai_session_id, initial, next).await
                })
            };
            let rebind_b = {
                let adapter = Arc::clone(&adapter);
                let ai_session_id = ai_session_id.clone();
                let initial = initial.clone();
                let next = next_b.clone();
                let barrier = Arc::clone(&barrier);
                tokio::spawn(async move {
                    barrier.wait().await;
                    yield_for_seed(seed, 4).await;
                    adapter.rebind_session(&ai_session_id, initial, next).await
                })
            };
            let ending = if race_with_end {
                let adapter = Arc::clone(&adapter);
                let connection_id = connection_id.clone();
                let barrier = Arc::clone(&barrier);
                Some(tokio::spawn(async move {
                    barrier.wait().await;
                    yield_for_seed(seed, 5).await;
                    adapter.end(connection_id, EndReason::Cancelled).await
                }))
            } else {
                None
            };

            let hold_result = hold
                .await
                .unwrap_or_else(|error| panic!("seed {seed}: hold task panicked: {error}"));
            let resume_result = resume
                .await
                .unwrap_or_else(|error| panic!("seed {seed}: resume task panicked: {error}"));
            let rebind_results = [
                rebind_a
                    .await
                    .unwrap_or_else(|error| panic!("seed {seed}: rebind A panicked: {error}")),
                rebind_b
                    .await
                    .unwrap_or_else(|error| panic!("seed {seed}: rebind B panicked: {error}")),
            ];
            let successful_rebinds = rebind_results
                .iter()
                .filter(|result| result.is_ok())
                .count();

            if let Some(ending) = ending {
                ending
                    .await
                    .unwrap_or_else(|error| panic!("seed {seed}: end task panicked: {error}"))
                    .unwrap_or_else(|error| panic!("seed {seed}: end failed: {error}"));
                assert!(
                    successful_rebinds <= 1,
                    "seed {seed}: competing generation-2 rebinds both committed"
                );
            } else {
                hold_result.unwrap_or_else(|error| panic!("seed {seed}: hold failed: {error}"));
                resume_result.unwrap_or_else(|error| panic!("seed {seed}: resume failed: {error}"));
                assert_eq!(
                    successful_rebinds, 1,
                    "seed {seed}: exactly one competing generation-2 rebind must commit: {rebind_results:?}"
                );
                let current = adapter
                    .session_binding(&ai_session_id)
                    .unwrap_or_else(|| panic!("seed {seed}: live binding disappeared"));
                assert_eq!(current.binding_generation, 2, "seed {seed}");
                assert!(
                    current.connection_id == next_a.connection_id
                        || current.connection_id == next_b.connection_id,
                    "seed {seed}: unexpected committed binding {current:?}"
                );
                adapter
                    .hold(connection_id.clone())
                    .await
                    .unwrap_or_else(|error| panic!("seed {seed}: final hold failed: {error}"));
                record_high_water(&mut high_water, adapter.resource_snapshot());
                adapter
                    .resume(connection_id.clone())
                    .await
                    .unwrap_or_else(|error| panic!("seed {seed}: final resume failed: {error}"));
            }

            record_high_water(&mut high_water, adapter.resource_snapshot());
            adapter
                .end(connection_id.clone(), EndReason::Normal)
                .await
                .unwrap_or_else(|error| panic!("seed {seed}: final end failed: {error}"));
            assert_eq!(
                adapter.resource_snapshot(),
                InProcessAiResourceSnapshot::default(),
                "seed {seed}: adapter resources did not converge"
            );
            assert!(
                adapter.session_binding(&ai_session_id).is_none(),
                "seed {seed}: terminal session retained a media binding"
            );
        }

        assert_eq!(
            high_water,
            InProcessAiResourceSnapshot {
                live_routes: 1,
                active_sessions: 1,
                held_sessions: 1,
                running_session_tasks: 1,
                running_media_tasks: 1,
            }
        );
        println!(
            "{{\"kind\":\"seeded_rvoip_lifecycle_rebind_stress\",\"seeds\":{MUTATION_STRESS_SEEDS},\"endRaceEvery\":4,\"resourceHighWater\":{{\"liveRoutes\":{},\"activeSessions\":{},\"heldSessions\":{},\"runningSessionTasks\":{},\"runningMediaTasks\":{}}}}}",
            high_water.live_routes,
            high_water.active_sessions,
            high_water.held_sessions,
            high_water.running_session_tasks,
            high_water.running_media_tasks,
        );
    }

    #[test]
    fn session_request_debug_redacts_target() {
        let request = InProcessAiSessionRequest {
            ai_session_id: AiSessionId::new(),
            session_id: SessionId::new(),
            participant_id: ParticipantId::new(),
            target: "secret-assistant-and-provider-token".into(),
            codec: InProcessAiConfig::default().codec,
            providers: AiProviderReferences {
                asr: Some("secret-provider-reference".into()),
                ..AiProviderReferences::default()
            },
            resume_policy: AiResumePolicy::ResumeRetained,
            trace: AiTraceContext::default(),
        };
        let debug = format!("{request:?}");
        assert!(debug.contains("[redacted]"));
        assert!(!debug.contains("secret-assistant"));
        assert!(!debug.contains("provider-token"));
        assert!(!debug.contains("secret-provider-reference"));
    }

    /// Echoes caller audio and reports every frame it heard, plus whether
    /// its output was muted when it heard it.
    struct TapFactory {
        heard: mpsc::UnboundedSender<(Bytes, bool)>,
    }

    struct TapSession {
        heard: mpsc::UnboundedSender<(Bytes, bool)>,
    }

    #[async_trait]
    impl InProcessAiSessionFactory for TapFactory {
        async fn create(
            &self,
            _request: InProcessAiSessionRequest,
        ) -> Result<Box<dyn InProcessAiSession>> {
            Ok(Box::new(TapSession {
                heard: self.heard.clone(),
            }))
        }
    }

    #[async_trait]
    impl InProcessAiSession for TapSession {
        async fn run(
            self: Box<Self>,
            mut media: InProcessAiMedia,
            mut lifecycle: InProcessAiSessionLifecycle,
            cancellation: CancellationToken,
        ) -> Result<()> {
            loop {
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => return Ok(()),
                    request = lifecycle.recv() => {
                        let Some(request) = request else { return Ok(()); };
                        request.acknowledge();
                    }
                    frame = media.recv() => {
                        let Some(frame) = frame else { return Ok(()); };
                        let _ = self.heard.send((frame.payload.clone(), media.is_output_muted()));
                        media.send(frame).await?;
                    }
                }
            }
        }
    }

    async fn active_tap_route(
        config: &InProcessAiConfig,
    ) -> (
        Arc<InProcessAiAdapter>,
        ConnectionId,
        Arc<dyn MediaStream>,
        mpsc::Receiver<MediaFrame>,
        mpsc::Sender<MediaFrame>,
        mpsc::UnboundedReceiver<(Bytes, bool)>,
    ) {
        let (heard, heard_rx) = mpsc::unbounded_channel();
        let adapter = InProcessAiAdapter::new(config.clone(), Arc::new(TapFactory { heard }))
            .expect("valid tap adapter");
        let handle = adapter
            .originate(originate_request(config))
            .await
            .expect("prepare tap connection");
        let connection_id = handle.connection.id;
        adapter
            .activate_outbound(connection_id.clone())
            .await
            .expect("activate tap connection");
        let stream = adapter
            .streams(connection_id.clone())
            .await
            .expect("query active stream")
            .into_iter()
            .next()
            .expect("one audio stream");
        let agent_output = stream
            .reserve_frames_in()
            .expect("reserve AI output receiver")
            .commit();
        let caller_input = stream.try_frames_out().expect("caller input sender");
        (
            adapter,
            connection_id,
            stream,
            agent_output,
            caller_input,
            heard_rx,
        )
    }

    async fn expect_echo(output: &mut mpsc::Receiver<MediaFrame>, payload: &'static [u8]) {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), output.recv())
                .await
                .expect("echo deadline")
                .expect("echo")
                .payload,
            Bytes::from_static(payload)
        );
    }

    async fn expect_silence(output: &mut mpsc::Receiver<MediaFrame>, what: &str) {
        assert!(
            tokio::time::timeout(Duration::from_millis(75), output.recv())
                .await
                .is_err(),
            "{what}"
        );
    }

    #[tokio::test]
    async fn mute_receive_silences_output_while_the_ai_keeps_listening() {
        let config = InProcessAiConfig {
            lifecycle_ack_timeout: Duration::from_millis(250),
            ..InProcessAiConfig::default()
        };
        let (adapter, connection_id, stream, mut output, input, mut heard) =
            active_tap_route(&config).await;
        let mut ai_events = adapter.subscribe_ai_events();

        input
            .send(test_frame(stream.id(), b"before-mute", 320))
            .await
            .expect("send");
        expect_echo(&mut output, b"before-mute").await;
        assert_eq!(
            heard.recv().await,
            Some((Bytes::from_static(b"before-mute"), false))
        );

        adapter
            .mute(connection_id.clone(), MuteDirection::Receive)
            .await
            .expect("mute output");
        adapter
            .mute(connection_id.clone(), MuteDirection::Receive)
            .await
            .expect("repeated mute is idempotent");

        input
            .send(test_frame(stream.id(), b"while-muted", 640))
            .await
            .expect("send");
        // The AI still hears the caller (context is kept) and knows it is muted ...
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), heard.recv())
                .await
                .expect("heard deadline"),
            Some((Bytes::from_static(b"while-muted"), true))
        );
        // ... but nothing it says crosses the fence.
        expect_silence(&mut output, "no AI output may cross after mute returns").await;

        adapter
            .unmute(connection_id.clone(), MuteDirection::Receive)
            .await
            .expect("unmute output");
        input
            .send(test_frame(stream.id(), b"after-unmute", 960))
            .await
            .expect("send");
        // The muted frame was discarded, not queued for replay.
        expect_echo(&mut output, b"after-unmute").await;

        // Mute changes neither the session nor its lifecycle.
        assert!(
            ai_events.try_recv().is_err(),
            "mute must not pause or restart the AI session"
        );
        assert_eq!(adapter.resource_snapshot().held_sessions, 0);
        assert_eq!(adapter.resource_snapshot().running_session_tasks, 1);
        adapter
            .end(connection_id, EndReason::Normal)
            .await
            .expect("end");
    }

    #[tokio::test]
    async fn mute_send_stops_the_ai_hearing_without_replay() {
        let config = InProcessAiConfig {
            lifecycle_ack_timeout: Duration::from_millis(250),
            ..InProcessAiConfig::default()
        };
        let (adapter, connection_id, stream, mut output, input, mut heard) =
            active_tap_route(&config).await;

        adapter
            .mute(connection_id.clone(), MuteDirection::Send)
            .await
            .expect("mute input");
        input
            .send(test_frame(stream.id(), b"unheard", 320))
            .await
            .expect("muted input remains a live bounded route");
        expect_silence(&mut output, "muted caller audio must not reach the AI").await;
        assert!(
            heard.try_recv().is_err(),
            "the AI must not hear muted input"
        );

        adapter
            .unmute(connection_id.clone(), MuteDirection::Send)
            .await
            .expect("unmute input");
        input
            .send(test_frame(stream.id(), b"heard-again", 640))
            .await
            .expect("send");
        expect_echo(&mut output, b"heard-again").await;
        assert_eq!(
            heard.recv().await,
            Some((Bytes::from_static(b"heard-again"), false)),
            "input muted before unmute must not be replayed"
        );
        adapter
            .end(connection_id, EndReason::Normal)
            .await
            .expect("end");
    }

    #[tokio::test]
    async fn mute_is_independent_of_hold_and_survives_resume() {
        let config = InProcessAiConfig {
            lifecycle_ack_timeout: Duration::from_millis(250),
            ..InProcessAiConfig::default()
        };
        let (adapter, connection_id, stream, mut output, input, _heard) =
            active_tap_route(&config).await;

        adapter
            .mute(connection_id.clone(), MuteDirection::Both)
            .await
            .expect("mute both");
        adapter.hold(connection_id.clone()).await.expect("hold");
        adapter.resume(connection_id.clone()).await.expect("resume");
        input
            .send(test_frame(stream.id(), b"still-muted", 320))
            .await
            .expect("send");
        expect_silence(&mut output, "resume must not clear a mute").await;

        // Unmuting one direction leaves the other muted.
        adapter
            .unmute(connection_id.clone(), MuteDirection::Send)
            .await
            .expect("unmute input");
        input
            .send(test_frame(stream.id(), b"heard-not-said", 640))
            .await
            .expect("send");
        expect_silence(&mut output, "output stays muted").await;

        adapter
            .unmute(connection_id.clone(), MuteDirection::Both)
            .await
            .expect("unmute both");
        input
            .send(test_frame(stream.id(), b"live", 960))
            .await
            .expect("send");
        expect_echo(&mut output, b"live").await;

        adapter
            .end(connection_id.clone(), EndReason::Normal)
            .await
            .expect("end");
        assert!(adapter
            .mute(connection_id.clone(), MuteDirection::Receive)
            .await
            .is_err());
        assert!(matches!(
            adapter
                .mute(ConnectionId::new(), MuteDirection::Receive)
                .await,
            Err(RvoipError::ConnectionNotFound(_))
        ));
    }
}
