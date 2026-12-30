//! P5 — provider trait surface for the recording / transcription / AI
//! harness paths. Per `INTERFACE_DESIGN.md` §2.1 these trait shapes
//! live in `rvoip-core` so the Orchestrator can dispatch generically;
//! concrete impls (Whisper, Claude, S3, …) ship in consumer crates or
//! in `rvoip-harness` (which re-exports these and supplies no-op
//! defaults).

use crate::capability::CodecInfo;
use crate::error::Result;
use crate::ids::{
    AiAttachmentId, ConnectionId, ConversationId, ParticipantId, RecordingId, SessionId, StreamId,
};
use crate::stream::MediaFrame;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

mod tools;
pub use tools::*;

// --- ASR ---------------------------------------------------------------

#[derive(Clone, Default)]
pub struct AsrConfig {
    pub language: Option<String>,
    pub model: Option<String>,
    /// Whether results with `is_final: false` are wanted. A provider that
    /// cannot turn them off may send them anyway.
    pub partial_results: bool,
}

impl fmt::Debug for AsrConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AsrConfig")
            .field("language_present", &self.language.is_some())
            .field("model_present", &self.model.is_some())
            .field("partial_results", &self.partial_results)
            .finish()
    }
}

#[derive(Clone)]
pub struct AsrResult {
    pub stream_id: StreamId,
    pub speaker: Option<ParticipantId>,
    pub text: String,
    pub confidence: f32,
    pub is_final: bool,
}

impl fmt::Debug for AsrResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AsrResult")
            .field("stream_id", &self.stream_id)
            .field("speaker_present", &self.speaker.is_some())
            .field("text_present", &!self.text.is_empty())
            .field("text_bytes", &self.text.len())
            .field("confidence", &self.confidence)
            .field("is_final", &self.is_final)
            .finish()
    }
}

/// One result as the engine records it: the [`AsrResult`] plus the timing,
/// language and model a provider may report. Built with [`AsrSegment::new`]
/// and the `with_*` setters; the struct is `#[non_exhaustive]`.
///
/// Every field a provider does not report is `None`, and the engine then
/// fills in what it knows: the arrival time, the configured language and
/// model.
#[derive(Clone)]
#[non_exhaustive]
pub struct AsrSegment {
    pub result: AsrResult,
    /// When the speech started, if the provider knows it.
    pub started_at: Option<DateTime<Utc>>,
    /// How long the speech lasted, if the provider knows it.
    pub duration: Option<Duration>,
    /// The language the provider recognised, if it reports one.
    pub language: Option<String>,
    /// The model that produced this result, if the provider reports it.
    pub model: Option<String>,
}

impl AsrSegment {
    /// A segment with only the result; timing, language and model unset.
    pub fn new(result: AsrResult) -> Self {
        Self {
            result,
            started_at: None,
            duration: None,
            language: None,
            model: None,
        }
    }

    #[must_use]
    pub fn with_started_at(mut self, started_at: DateTime<Utc>) -> Self {
        self.started_at = Some(started_at);
        self
    }

    #[must_use]
    pub fn with_duration(mut self, duration: Duration) -> Self {
        self.duration = Some(duration);
        self
    }

    #[must_use]
    pub fn with_language(mut self, language: impl Into<String>) -> Self {
        self.language = Some(language.into());
        self
    }

    #[must_use]
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }
}

impl From<AsrResult> for AsrSegment {
    fn from(result: AsrResult) -> Self {
        Self::new(result)
    }
}

impl fmt::Debug for AsrSegment {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AsrSegment")
            .field("result", &self.result)
            .field("started_at_present", &self.started_at.is_some())
            .field("duration_present", &self.duration.is_some())
            .field("language_present", &self.language.is_some())
            .field("model_present", &self.model.is_some())
            .finish()
    }
}

/// One open ASR stream.
///
/// # Cancellation
///
/// `next` and `next_segment` may be dropped at any await point, and rvoip
/// does so: when a push completes first, when a stop is signalled, or at a
/// teardown deadline. A call that is dropped must not lose a result: the
/// next call returns it. A stream must therefore keep results it has
/// produced until they are returned by one of these calls, and must not
/// treat the drop of a pending call as consumed.
///
/// `push`, `next` and `next_segment` may run concurrently with each other.
/// In particular, `next` and `next_segment` may be pending while a `push`
/// is in progress, so results are not starved by a slow push.
#[async_trait]
pub trait AsrStream: Send + Sync {
    async fn push(&self, frame: MediaFrame) -> Result<()>;
    async fn next(&self) -> Option<AsrResult>;
    /// The next result with its timing, language and model.
    ///
    /// The default returns what [`Self::next`] returns, wrapped with no
    /// timing, language or model. A provider that reports any of them
    /// overrides this method. The cancellation and concurrency rules of
    /// [`AsrStream`] apply to it as they do to `next`.
    async fn next_segment(&self) -> Option<AsrSegment> {
        self.next().await.map(AsrSegment::new)
    }
    async fn close(&self) -> Result<()>;
}

#[async_trait]
pub trait AsrProvider: Send + Sync {
    async fn open_stream(
        &self,
        conn: ConnectionId,
        config: AsrConfig,
    ) -> Result<Box<dyn AsrStream>>;
}

// --- TTS ---------------------------------------------------------------

/// One synthesis request.
///
/// `destination_codec` is the codec negotiated on the stream the audio will
/// be played into, when there is one (`Orchestrator::play_audio` always sets
/// it; offline synthesis leaves it `None`). A provider that can synthesize
/// directly in that codec may do so and report
/// [`TtsAudioFormat::Encoded`]; every other provider reports
/// [`TtsAudioFormat::PcmS16Le`] and rvoip encodes for the destination.
///
/// `sample_rate_hz` is an optional PCM-rate *preference* and is never derived
/// from the destination codec: an RTP clock rate is not a PCM rate (Opus is
/// always 48000 on the wire, G.722 is 8000 on the wire but 16 kHz audio).
/// `play_audio` leaves it `None`, so the provider picks its native rate.
#[derive(Clone, Default)]
pub struct TtsRequest {
    pub voice: Option<String>,
    pub text: String,
    pub sample_rate_hz: Option<u32>,
    pub destination_codec: Option<CodecInfo>,
}

impl fmt::Debug for TtsRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TtsRequest")
            .field("voice_present", &self.voice.is_some())
            .field("text_present", &!self.text.is_empty())
            .field("text_bytes", &self.text.len())
            .field("sample_rate_hz", &self.sample_rate_hz)
            .field("destination_codec", &self.destination_codec)
            .finish()
    }
}

/// What the payloads of a [`TtsPlayback`]'s frames contain.
///
/// rvoip never forwards TTS payloads it cannot describe: the format decides
/// whether frames are encoded for the destination or only re-labelled, and
/// in both cases delivery is paced at real time (one 20 ms frame per 20 ms).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TtsAudioFormat {
    /// Mono signed 16-bit little-endian PCM at `sample_rate_hz` (8, 16, 24,
    /// 32 or 48 kHz). Frames may carry any number of samples; rvoip
    /// re-frames them into 20 ms chunks, zero-pads the final chunk, and
    /// encodes through the same encoder as `Orchestrator::play_pcm`.
    PcmS16Le { sample_rate_hz: u32 },
    /// Already encoded in `codec`, which must match the request's
    /// `destination_codec` by name, clock rate and channel count. Each frame
    /// must hold exactly one 20 ms packet. rvoip stamps the destination
    /// stream id, negotiated payload type and RTP timestamps.
    Encoded { codec: CodecInfo },
}

#[async_trait]
pub trait TtsPlayback: Send + Sync {
    /// The format of every frame this playback yields. Must not change
    /// during the playback.
    fn audio_format(&self) -> TtsAudioFormat;
    async fn next_frame(&self) -> Option<MediaFrame>;
    async fn cancel(&self) -> Result<()>;
}

#[async_trait]
pub trait TtsProvider: Send + Sync {
    async fn synthesize(&self, request: TtsRequest) -> Result<Box<dyn TtsPlayback>>;
}

// --- Dialog sessions ---------------------------------------------------

/// What a [`DialogSession`] wants to happen next.
#[derive(Clone)]
#[non_exhaustive]
pub enum DialogAction {
    /// Speak `text` to the caller. The caller can interrupt it.
    Say { text: String, voice: Option<String> },
    /// Say nothing and wait for the caller.
    Listen,
    /// Run these tools, then call [`DialogSession::on_tool_results`] with the
    /// result of each. `say` is spoken meanwhile, for example "One moment
    /// while I check", and the caller can interrupt it.
    CallTools {
        calls: Vec<ToolCall>,
        say: Option<Speech>,
    },
    /// End the attachment. The call itself goes on.
    End,
    /// Say `say`, if any, to the end, then hang up this agent's call.
    ///
    /// The caller cannot cut the goodbye off: speech and keypresses that come
    /// while it plays are dropped, and the session is not called again. The
    /// attachment then ends as with [`Self::End`], and the agent's own
    /// Connection is ended with [`EndReason::Normal`]; other Connections of
    /// the Session stay up. If the Connection ends first, or the attachment is
    /// stopped while the goodbye plays (detached or drained), nothing is hung
    /// up.
    ///
    /// The goodbye may take at most the attachment's dialog timeout. If that
    /// runs out the call is hung up anyway and the attachment ends as
    /// [`AiTerminalOutcome::TimedOut`]; if speech synthesis fails it is hung
    /// up as well and ends as [`AiTerminalFailure::Provider`].
    ///
    /// [`EndReason::Normal`]: crate::adapter::EndReason::Normal
    HangUp { say: Option<Speech> },
}

impl fmt::Debug for DialogAction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Say { text, voice } => formatter
                .debug_struct("Say")
                .field("text_present", &!text.is_empty())
                .field("text_bytes", &text.len())
                .field("voice_present", &voice.is_some())
                .finish(),
            Self::Listen => formatter.write_str("Listen"),
            Self::CallTools { calls, say } => formatter
                .debug_struct("CallTools")
                .field("calls", &calls.len())
                .field("say_present", &say.is_some())
                .finish(),
            Self::End => formatter.write_str("End"),
            Self::HangUp { say } => formatter
                .debug_struct("HangUp")
                .field("say_present", &say.is_some())
                .field("say_bytes", &say.as_ref().map_or(0, |say| say.text.len()))
                .finish(),
        }
    }
}

/// A kind of caller input other than speech.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum DialogInputKind {
    /// DTMF keypresses.
    Dtmf,
}

/// One caller input other than speech.
///
/// `Debug` never prints the input itself: digits may be a PIN or a card
/// number. Take the same care when logging or storing them.
#[derive(Clone, Eq, PartialEq)]
#[non_exhaustive]
pub enum DialogInputEvent {
    /// One completed keypress. A key held for a long time, or signalled by
    /// several RFC 4733 packets, is still one event; pressing the same key
    /// twice is two. Build one with [`DialogInputEvent::dtmf`].
    #[non_exhaustive]
    Dtmf {
        /// `0`-`9`, `*`, `#` or `A`-`D`.
        digit: char,
        /// How long the key was held, as the transport reported it. Some
        /// transports report a nominal value.
        duration_ms: u32,
    },
}

impl DialogInputEvent {
    /// A keypress, or `None` when `digit` is not a DTMF digit. `a`-`d` are
    /// normalized to upper case.
    #[must_use]
    pub fn dtmf(digit: char, duration_ms: u32) -> Option<Self> {
        let digit = digit.to_ascii_uppercase();
        matches!(digit, '0'..='9' | '*' | '#' | 'A'..='D')
            .then_some(Self::Dtmf { digit, duration_ms })
    }

    #[must_use]
    pub fn kind(&self) -> DialogInputKind {
        match self {
            Self::Dtmf { .. } => DialogInputKind::Dtmf,
        }
    }
}

impl fmt::Debug for DialogInputEvent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dtmf { duration_ms, .. } => formatter
                .debug_struct("Dtmf")
                .field("digit", &"[redacted]")
                .field("duration_ms", duration_ms)
                .finish(),
        }
    }
}

/// Caller input handed to [`DialogSession::on_input`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct DialogInput {
    /// The Connection the caller is on.
    pub connection_id: ConnectionId,
    /// The caller's audio stream, when the Connection has one. It is the id on
    /// the frames the ASR stream was given, so an ASR provider that copies it
    /// to its results makes the two comparable.
    pub stream_id: Option<StreamId>,
    pub event: DialogInputEvent,
}

impl DialogInput {
    #[must_use]
    pub fn new(connection_id: ConnectionId, event: DialogInputEvent) -> Self {
        Self {
            connection_id,
            stream_id: None,
            event,
        }
    }

    #[must_use]
    pub fn with_stream_id(mut self, stream_id: Option<StreamId>) -> Self {
        self.stream_id = stream_id;
        self
    }
}

/// Whether the far side of a Connection accepts a kind of input.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum InputSupport {
    /// The adapter does not say.
    #[default]
    Unknown,
    Supported,
    Unsupported,
}

/// How an AI attachment ended, given to [`DialogSession::close`] and reported
/// by rvoip-core's `Event::AiTerminated`.
///
/// A fixed category that is the same for every provider. It never carries
/// provider text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum AiTerminalOutcome {
    /// The attachment ended normally: its Connection or Session ended, its
    /// media source closed, AI attachments were drained, or the agent ended
    /// the dialog itself.
    Ended,
    /// The application detached the agent while it was still running.
    Cancelled,
    /// The attachment ended because something failed.
    Failed(AiTerminalFailure),
    /// The attachment ended because a time limit ran out: a call to its
    /// [`DialogSession`] took longer than the attachment's dialog timeout, or
    /// a provider enforced a limit of its own.
    TimedOut,
}

/// What failed when an AI attachment ended with
/// [`AiTerminalOutcome::Failed`]. A fixed, redacted category.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum AiTerminalFailure {
    /// A provider failed: ASR refused audio, or the dialog session returned
    /// an error.
    Provider,
    /// The attachment's media route failed (the graph evicted it as a slow
    /// consumer or aborted).
    Media,
}

impl AiTerminalOutcome {
    /// Stable lowercase name, used by the cross-crate projection:
    /// `ended`, `cancelled`, `failed` or `timed_out`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ended => "ended",
            Self::Cancelled => "cancelled",
            Self::Failed(_) => "failed",
            Self::TimedOut => "timed_out",
        }
    }

    /// The failure category when the attachment failed, otherwise `None`.
    pub fn failure(self) -> Option<AiTerminalFailure> {
        match self {
            Self::Failed(failure) => Some(failure),
            _ => None,
        }
    }
}

impl AiTerminalFailure {
    /// Stable lowercase name, used by the cross-crate projection:
    /// `provider` or `media`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Provider => "provider",
            Self::Media => "media",
        }
    }
}

/// A reply the caller cut off, given to [`DialogSession::reply_interrupted`].
///
/// `Debug` reports the size of the text, never its content.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct InterruptedReply {
    /// The whole reply, as [`DialogAction::Say`] gave it.
    pub text: String,
    /// How many milliseconds of the reply's audio were sent toward the caller,
    /// counted in 20 ms frames. 0 when the reply was dropped before any of it
    /// was sent.
    ///
    /// This is close to what the caller heard, not a measurement of it. Frames
    /// still on their way are counted, the network may lose some, and a last
    /// frame filled up with silence counts in full. It does not say which
    /// words were spoken.
    pub played_ms: u64,
}

impl InterruptedReply {
    #[must_use]
    pub fn new(text: impl Into<String>, played_ms: u64) -> Self {
        Self {
            text: text.into(),
            played_ms,
        }
    }
}

impl fmt::Debug for InterruptedReply {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InterruptedReply")
            .field("text_present", &!self.text.is_empty())
            .field("text_bytes", &self.text.len())
            .field("played_ms", &self.played_ms)
            .finish()
    }
}

/// Which call a [`DialogSession`] is opened for.
///
/// `Debug` reports how many `metadata` entries there are, never their content.
#[derive(Clone)]
#[non_exhaustive]
pub struct DialogContext {
    pub attachment_id: AiAttachmentId,
    /// The Connection the caller is on.
    pub connection_id: ConnectionId,
    /// `None` when the Connection is not bound to a Session.
    pub session_id: Option<SessionId>,
    /// The Conversation of `session_id`.
    pub conversation_id: Option<ConversationId>,
    /// The Participant on `connection_id`.
    pub caller: Option<ParticipantId>,
    /// What the application passed when it attached the agent.
    pub metadata: HashMap<String, String>,
}

impl DialogContext {
    /// A context with only the required ids; set the other fields directly.
    #[must_use]
    pub fn new(attachment_id: AiAttachmentId, connection_id: ConnectionId) -> Self {
        Self {
            attachment_id,
            connection_id,
            session_id: None,
            conversation_id: None,
            caller: None,
            metadata: HashMap::new(),
        }
    }
}

impl fmt::Debug for DialogContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DialogContext")
            .field("attachment_id", &self.attachment_id)
            .field("connection_id", &self.connection_id)
            .field("session_id", &self.session_id)
            .field("conversation_id", &self.conversation_id)
            .field("caller_present", &self.caller.is_some())
            .field("metadata_entries", &self.metadata.len())
            .finish()
    }
}

/// Opens one [`DialogSession`] for each AI attachment.
///
/// One provider serves many calls at once. Keep what belongs to one call on
/// its session. For an agent that keeps no state, see [`dialog_fn`].
#[async_trait]
pub trait DialogProvider: Send + Sync {
    /// Open the session for one attachment. An error fails the attach and
    /// leaves nothing behind; [`DialogSession::close`] is then not called.
    ///
    /// The returned future is dropped if it exceeds the attachment's dialog
    /// timeout, or if the application gives up on the attach.
    async fn open(&self, context: DialogContext) -> Result<Box<dyn DialogSession>>;

    /// Whether sessions handle `kind` of input through
    /// [`DialogSession::on_input`]. Asked once for each attachment. The
    /// default is `false`: no input is delivered and the attachment does no
    /// extra work.
    fn supports_input(&self, _kind: DialogInputKind) -> bool {
        false
    }
}

/// The agent's side of one call.
///
/// Calls to one session never overlap, so a session needs no locks.
///
/// [`Self::start`], [`Self::turn`], [`Self::on_partial`], [`Self::on_input`] and
/// [`Self::on_tool_results`] share these rules:
///
/// - An error ends the attachment as [`AiTerminalFailure::Provider`].
/// - A call that exceeds the attachment's dialog timeout (30 seconds unless
///   the application sets another) ends it as [`AiTerminalOutcome::TimedOut`].
/// - When the attachment ends while a call is in progress, or the call times
///   out, its future is dropped at an await point and [`Self::close`] follows.
///   Leave `self` usable at every await.
#[async_trait]
pub trait DialogSession: Send {
    /// Called once, before any caller input. Return [`DialogAction::Say`] to
    /// greet the caller. If the caller speaks while this is in progress, the
    /// greeting is not spoken.
    async fn start(&mut self) -> Result<DialogAction> {
        Ok(DialogAction::Listen)
    }

    /// Handle one final caller utterance.
    async fn turn(&mut self, transcript: &AsrResult) -> Result<DialogAction>;

    /// What the caller has said so far in an utterance that is not final yet.
    /// Called only when the application attached the agent with partial
    /// results turned on, and never for a result without text.
    ///
    /// Use it to prepare, for example to start a lookup. The final text
    /// follows in [`Self::turn`] and may differ.
    ///
    /// A partial result is replaced by a newer one, so not every one is
    /// delivered: while this runs, only the latest is kept for the next call.
    /// A final result is never replaced by another, and none is delivered out of order.
    /// Speech that comes while this runs waits for it, so return quickly.
    ///
    /// The default does nothing.
    async fn on_partial(&mut self, _partial: &AsrResult) {}

    /// Handle one caller input other than speech. Called only for the kinds
    /// [`DialogProvider::supports_input`] accepts.
    ///
    /// Inputs arrive in the order the caller made them:
    ///
    /// - An input made while a call is in progress waits for it to return.
    ///   If that call returned [`DialogAction::Say`], the reply is not spoken.
    /// - An input made while a reply is being synthesized or played cuts the
    ///   reply off.
    /// - [`DialogAction::End`] and [`DialogAction::HangUp`] end the
    ///   attachment; waiting inputs are discarded.
    /// - A bounded number of inputs can wait (64 keypresses in rvoip-core's
    ///   `attach_ai`). When that many wait, a further one is dropped, logged
    ///   as a warning without its content, and counted in
    ///   `rvoip_ai_input_dropped_total`.
    ///
    /// The default returns [`DialogAction::Listen`].
    async fn on_input(&mut self, _input: &DialogInput) -> Result<DialogAction> {
        Ok(DialogAction::Listen)
    }

    /// The results of the last [`DialogAction::CallTools`], one for each call
    /// and in the same order.
    ///
    /// They arrive once every call has ended and what the action said has been
    /// spoken or cut off. The caller may have spoken in the meantime: their
    /// words follow in [`Self::turn`], and a reply returned here is then not
    /// spoken. A call that timed out or was cancelled may still have taken
    /// effect.
    ///
    /// This can ask for more tools, up to [`MAX_TOOL_ROUNDS`] times in a row.
    /// The calls of the next round fail as [`ToolFailure::TooManyRounds`];
    /// asking once more ends the attachment as
    /// [`AiTerminalFailure::Provider`].
    ///
    /// The default returns [`DialogAction::Listen`].
    async fn on_tool_results(&mut self, _results: Vec<ToolResult>) -> Result<DialogAction> {
        Ok(DialogAction::Listen)
    }

    /// The caller cut off a reply, by speaking or by pressing a key, while it
    /// played or before any of it was sent. A reply dropped that early is
    /// reported with [`InterruptedReply::played_ms`] 0: the caller heard none
    /// of it. What was said while tools run counts as a reply. Called once for
    /// that reply, before the input that cut it off is delivered, so that the
    /// session can correct its history.
    ///
    /// Not called for a reply that played to its end, that failed, that
    /// stopped because the attachment ended, or for the goodbye of
    /// [`DialogAction::HangUp`], which cannot be cut off. A reply whose audio
    /// was all sent can still be reported when its TTS provider had not
    /// signalled the end yet.
    ///
    /// Not async, and it must not block: the caller is waiting.
    fn reply_interrupted(&mut self, _reply: InterruptedReply) {}

    /// The attachment ended. Called exactly once for every session that
    /// opened, after any call in progress was dropped. It must finish within
    /// the provider teardown timeout, or its future is dropped too.
    async fn close(&mut self, _outcome: AiTerminalOutcome) {}
}

/// A [`DialogProvider`] for an agent that keeps no state between turns: every
/// session calls `turn` with the caller's transcript and does what it returns.
/// It ignores tool results, so an agent that uses tools needs a
/// [`DialogSession`].
///
/// ```
/// use rvoip_core_traits::harness::{dialog_fn, AsrResult, DialogAction};
///
/// let echo = dialog_fn(|transcript: AsrResult| async move {
///     Ok(DialogAction::Say { text: transcript.text, voice: None })
/// });
/// # let _: &dyn rvoip_core_traits::harness::DialogProvider = &echo;
/// ```
pub fn dialog_fn<F, Fut>(turn: F) -> DialogFn<F>
where
    F: Fn(AsrResult) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<DialogAction>> + Send + 'static,
{
    DialogFn {
        turn: Arc::new(turn),
    }
}

/// The provider [`dialog_fn`] returns.
pub struct DialogFn<F> {
    turn: Arc<F>,
}

struct DialogFnSession<F> {
    turn: Arc<F>,
}

#[async_trait]
impl<F, Fut> DialogProvider for DialogFn<F>
where
    F: Fn(AsrResult) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<DialogAction>> + Send + 'static,
{
    async fn open(&self, _context: DialogContext) -> Result<Box<dyn DialogSession>> {
        Ok(Box::new(DialogFnSession {
            turn: Arc::clone(&self.turn),
        }))
    }
}

#[async_trait]
impl<F, Fut> DialogSession for DialogFnSession<F>
where
    F: Fn(AsrResult) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<DialogAction>> + Send + 'static,
{
    async fn turn(&mut self, transcript: &AsrResult) -> Result<DialogAction> {
        (self.turn)(transcript.clone()).await
    }
}

// --- RecordingSink -----------------------------------------------------

/// What a [`RecordingSink`] produced, returned by [`RecordingSink::close`].
///
/// Build one with [`Self::new`] and the `with_*` methods; new fields can then
/// be added without breaking sinks.
#[derive(Clone)]
#[non_exhaustive]
pub struct RecordingArtifact {
    /// Where the recording was written.
    pub url: String,
    pub bytes_written: u64,
    pub duration_ms: u64,
    /// Content hash of the stored bytes, or empty when the sink has none.
    pub content_hash: String,
}

impl RecordingArtifact {
    /// An artifact at `url` with nothing counted yet.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            bytes_written: 0,
            duration_ms: 0,
            content_hash: String::new(),
        }
    }

    pub fn with_bytes_written(mut self, bytes_written: u64) -> Self {
        self.bytes_written = bytes_written;
        self
    }

    pub fn with_duration_ms(mut self, duration_ms: u64) -> Self {
        self.duration_ms = duration_ms;
        self
    }

    pub fn with_content_hash(mut self, content_hash: impl Into<String>) -> Self {
        self.content_hash = content_hash.into();
        self
    }
}

impl fmt::Debug for RecordingArtifact {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RecordingArtifact")
            .field("url_present", &!self.url.is_empty())
            .field("url_bytes", &self.url.len())
            .field("bytes_written", &self.bytes_written)
            .field("duration_ms", &self.duration_ms)
            .field("content_hash_present", &!self.content_hash.is_empty())
            .field("content_hash_bytes", &self.content_hash.len())
            .finish()
    }
}

/// Outcome of [`RecordingSink::try_write_now`].
#[derive(Debug)]
#[non_exhaustive]
pub enum RecordingWrite {
    /// The sink took the frame (or refused it) without waiting.
    Done(Result<()>),
    /// The sink cannot take the frame without waiting; the caller hands it
    /// back to [`RecordingSink::write`].
    Pending(MediaFrame),
}

impl RecordingWrite {
    /// `Ok(result)` when the write finished, `Err(frame)` when the frame
    /// still has to go through [`RecordingSink::write`].
    pub fn into_result(self) -> std::result::Result<Result<()>, MediaFrame> {
        match self {
            Self::Done(result) => Ok(result),
            Self::Pending(frame) => Err(frame),
        }
    }
}

/// Where a recording's frames go.
///
/// Every frame is first offered to [`Self::try_write_now`], which takes it
/// without waiting. Only a frame it hands back as
/// [`RecordingWrite::Pending`] goes through the slower [`Self::write`].
#[async_trait]
pub trait RecordingSink: Send + Sync {
    /// Take `frame` without waiting. This is the per-frame path: answering
    /// here saves the boxed future [`Self::write`] costs on every frame.
    ///
    /// An implementation must never block: no file or network I/O, no
    /// waiting on a contended lock. Accept the frame into memory you already
    /// own (a buffer, or a bounded channel drained by your writer) and return
    /// `Pending(frame)` when that is full. A sink that can only write by
    /// waiting returns `Pending(frame)` every time. Frames taken here and
    /// frames written through [`Self::write`] must land in the order they
    /// were offered.
    ///
    /// The Orchestrator offers one connection's frames in order and awaits
    /// [`Self::write`] for a `Pending` frame before it offers the next one,
    /// so no later frame overtakes a pending one.
    fn try_write_now(&self, frame: MediaFrame) -> RecordingWrite;

    /// Write a frame [`Self::try_write_now`] handed back, waiting as long as
    /// the sink needs.
    async fn write(&self, frame: MediaFrame) -> Result<()>;

    async fn close(&self) -> Result<RecordingArtifact>;
}

/// Opens one sink per recording.
///
/// A registered [`RecordingSink`] is a single shared instance, which is
/// sufficient only while at most one recording is ever in flight: two
/// concurrent recordings on the same registered name write into the same
/// sink, and the first `stop_recording` closes it out from under the second.
/// For a deployment recording many calls at once — and especially for many
/// tenants at once — that mixes audio and attributes it to whichever
/// recording stopped first.
///
/// Registering a factory instead gives every [`start_recording`] its own
/// sink instance, so writes and the closing artifact belong to exactly one
/// recording. The `recording_id` is supplied so an implementation can name
/// its destination deterministically.
///
/// [`start_recording`]: https://docs.rs/rvoip-core
#[async_trait]
pub trait RecordingSinkFactory: Send + Sync {
    async fn open(&self, recording_id: &RecordingId) -> Result<Arc<dyn RecordingSink>>;
}

#[cfg(test)]
mod diagnostic_tests {
    use super::*;

    #[test]
    fn dtmf_input_is_validated_and_never_rendered() {
        for digit in "0123456789*#ABCD".chars() {
            let event = DialogInputEvent::dtmf(digit, 70).expect("DTMF digit");
            assert_eq!(event.kind(), DialogInputKind::Dtmf);
            assert_eq!(
                event,
                DialogInputEvent::Dtmf {
                    digit,
                    duration_ms: 70
                }
            );
        }
        assert_eq!(
            DialogInputEvent::dtmf('d', 70),
            DialogInputEvent::dtmf('D', 70)
        );
        for other in ['E', '?', 'w', ' ', '\u{0661}'] {
            assert_eq!(DialogInputEvent::dtmf(other, 70), None);
        }

        let connection_id = ConnectionId::from_string("connection");
        let render = |digit| {
            let event = DialogInputEvent::dtmf(digit, 70).expect("DTMF digit");
            format!("{:?}", DialogInput::new(connection_id.clone(), event))
        };
        assert_eq!(render('3'), render('8'));
    }

    #[test]
    fn harness_diagnostics_never_render_provider_or_media_text() {
        const CANARY: &str = "harness-canary\r\nAuthorization: exposed";
        let values = [
            format!(
                "{:?}",
                AsrConfig {
                    language: Some(CANARY.into()),
                    model: Some(CANARY.into()),
                    partial_results: true,
                }
            ),
            format!(
                "{:?}",
                AsrResult {
                    stream_id: StreamId::from_string(CANARY),
                    speaker: Some(ParticipantId::from_string(CANARY)),
                    text: CANARY.into(),
                    confidence: 0.9,
                    is_final: true,
                }
            ),
            format!(
                "{:?}",
                TtsRequest {
                    voice: Some(CANARY.into()),
                    text: CANARY.into(),
                    sample_rate_hz: Some(48_000),
                    destination_codec: Some(CodecInfo {
                        name: CANARY.into(),
                        clock_rate_hz: 8_000,
                        channels: 1,
                        fmtp: Some(CANARY.into()),
                        payload_type: Some(0),
                    }),
                }
            ),
            format!(
                "{:?}",
                DialogAction::Say {
                    text: CANARY.into(),
                    voice: Some(CANARY.into()),
                }
            ),
            format!(
                "{:?}",
                DialogAction::HangUp {
                    say: Some(Speech::new(CANARY).with_voice(CANARY)),
                }
            ),
            format!("{:?}", {
                let mut context = DialogContext::new(
                    AiAttachmentId::from_string(CANARY),
                    ConnectionId::from_string(CANARY),
                );
                context.session_id = Some(SessionId::from_string(CANARY));
                context.conversation_id = Some(ConversationId::from_string(CANARY));
                context.caller = Some(ParticipantId::from_string(CANARY));
                context.metadata.insert(CANARY.into(), CANARY.into());
                context
            }),
            format!("{:?}", InterruptedReply::new(CANARY, 40)),
            format!(
                "{:?}",
                RecordingArtifact {
                    url: CANARY.into(),
                    bytes_written: 10,
                    duration_ms: 20,
                    content_hash: CANARY.into(),
                }
            ),
        ];
        for debug in values {
            assert!(!debug.contains(CANARY), "harness value leaked: {debug}");
        }
    }

    #[tokio::test]
    async fn dialog_fn_turns_each_transcript_into_an_action() {
        let provider = dialog_fn(|transcript: AsrResult| async move {
            Ok(DialogAction::Say {
                text: format!("heard {}", transcript.text),
                voice: None,
            })
        });
        assert!(!provider.supports_input(DialogInputKind::Dtmf));
        let mut session = provider
            .open(DialogContext::new(
                AiAttachmentId::new(),
                ConnectionId::new(),
            ))
            .await
            .expect("open");
        assert!(matches!(session.start().await, Ok(DialogAction::Listen)));
        let transcript = AsrResult {
            stream_id: StreamId::new(),
            speaker: None,
            text: "hello".into(),
            confidence: 1.0,
            is_final: true,
        };
        let Ok(DialogAction::Say { text, .. }) = session.turn(&transcript).await else {
            panic!("expected a reply");
        };
        assert_eq!(text, "heard hello");
        session.close(AiTerminalOutcome::Ended).await;
    }
}
