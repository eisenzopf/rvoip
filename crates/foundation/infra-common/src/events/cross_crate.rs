//! Cross-Crate Event Definitions
//!
//! Defines all events that cross crate boundaries, enabling event-driven
//! communication between session-core, dialog-core, media-core, etc.

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;

use crate::events::types::{Event, EventPriority};
use crate::planes::routing::RoutableEvent;
use crate::planes::PlaneType;
use std::any::Any;

/// Event type identifier for cross-crate events
pub type EventTypeId = &'static str;

/// All cross-crate events in the RVOIP system
#[derive(Clone, Serialize, Deserialize)]
pub enum RvoipCrossCrateEvent {
    /// Session-core to dialog-core events
    SessionToDialog(SessionToDialogEvent),

    /// Dialog-core to session-core events
    DialogToSession(DialogToSessionEvent),

    /// Session-core to media-core events
    SessionToMedia(SessionToMediaEvent),

    /// Media-core to session-core events
    MediaToSession(MediaToSessionEvent),

    /// Dialog-core to sip-transport events
    DialogToTransport(DialogToTransportEvent),

    /// Sip-transport to dialog-core events
    TransportToDialog(TransportToDialogEvent),

    /// Sip-transport/dialog transport boundary to session-core diagnostics
    TransportToSession(SipTraceEvent),

    /// Media-core to rtp-core events
    MediaToRtp(MediaToRtpEvent),

    /// Rtp-core to media-core events
    RtpToMedia(RtpToMediaEvent),

    /// Orchestration-plane events (orchestration-core / future rvoip-core).
    /// Per-fine-grained-variant `event_type` so subscribers get separate
    /// per-type broadcast channels in `GlobalEventCoordinator`.
    Orchestration(OrchestrationCrossCrateEvent),

    /// rvoip-core spine events (cross-transport `Connection*` / `Bridge*` /
    /// `Conversation*` / `Session*` vocabulary). Lives on its own variant so
    /// the rvoip-core spine doesn't piggy-back on the legacy `Orchestration`
    /// variant (which is workforce-flavored and disappears with
    /// orchestration-core in PRD §13.3 step 7). Per-fine-grained-variant
    /// `event_type` per the same pattern as `Orchestration`.
    Core(RvoipCoreCrossCrateEvent),
}

impl fmt::Debug for RvoipCrossCrateEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SessionToDialog(event) => f.debug_tuple("SessionToDialog").field(event).finish(),
            Self::DialogToSession(event) => f.debug_tuple("DialogToSession").field(event).finish(),
            Self::SessionToMedia(event) => f.debug_tuple("SessionToMedia").field(event).finish(),
            Self::MediaToSession(event) => f.debug_tuple("MediaToSession").field(event).finish(),
            Self::DialogToTransport(event) => {
                f.debug_tuple("DialogToTransport").field(event).finish()
            }
            Self::TransportToDialog(event) => {
                f.debug_tuple("TransportToDialog").field(event).finish()
            }
            Self::TransportToSession(event) => {
                f.debug_tuple("TransportToSession").field(event).finish()
            }
            Self::MediaToRtp(event) => f.debug_tuple("MediaToRtp").field(event).finish(),
            Self::RtpToMedia(event) => f.debug_tuple("RtpToMedia").field(event).finish(),
            Self::Orchestration(event) => f.debug_tuple("Orchestration").field(event).finish(),
            Self::Core(event) => f.debug_tuple("Core").field(event).finish(),
        }
    }
}

/// Trait for cross-crate events
pub trait CrossCrateEvent: Send + Sync + std::fmt::Debug {
    fn event_type(&self) -> EventTypeId;
    fn source_plane(&self) -> PlaneType;
    fn target_plane(&self) -> PlaneType;
    fn priority(&self) -> EventPriority;

    /// Convert to Any for downcasting (trait-based approach)
    fn as_any(&self) -> &dyn Any;
}

impl CrossCrateEvent for RvoipCrossCrateEvent {
    fn event_type(&self) -> EventTypeId {
        match self {
            RvoipCrossCrateEvent::SessionToDialog(_) => "session_to_dialog",
            RvoipCrossCrateEvent::DialogToSession(_) => "dialog_to_session",
            RvoipCrossCrateEvent::SessionToMedia(_) => "session_to_media",
            RvoipCrossCrateEvent::MediaToSession(_) => "media_to_session",
            RvoipCrossCrateEvent::DialogToTransport(_) => "dialog_to_transport",
            RvoipCrossCrateEvent::TransportToDialog(_) => "transport_to_dialog",
            RvoipCrossCrateEvent::TransportToSession(_) => "transport_to_session",
            RvoipCrossCrateEvent::MediaToRtp(_) => "media_to_rtp",
            RvoipCrossCrateEvent::RtpToMedia(_) => "rtp_to_media",
            RvoipCrossCrateEvent::Orchestration(inner) => inner.event_type(),
            RvoipCrossCrateEvent::Core(inner) => inner.event_type(),
        }
    }

    fn source_plane(&self) -> PlaneType {
        match self {
            RvoipCrossCrateEvent::SessionToDialog(_) => PlaneType::Signaling,
            RvoipCrossCrateEvent::DialogToSession(_) => PlaneType::Signaling,
            RvoipCrossCrateEvent::SessionToMedia(_) => PlaneType::Signaling,
            RvoipCrossCrateEvent::MediaToSession(_) => PlaneType::Media,
            RvoipCrossCrateEvent::DialogToTransport(_) => PlaneType::Signaling,
            RvoipCrossCrateEvent::TransportToDialog(_) => PlaneType::Transport,
            RvoipCrossCrateEvent::TransportToSession(_) => PlaneType::Transport,
            RvoipCrossCrateEvent::MediaToRtp(_) => PlaneType::Media,
            RvoipCrossCrateEvent::RtpToMedia(_) => PlaneType::Transport,
            RvoipCrossCrateEvent::Orchestration(_) => PlaneType::Signaling,
            RvoipCrossCrateEvent::Core(_) => PlaneType::Signaling,
        }
    }

    fn target_plane(&self) -> PlaneType {
        match self {
            RvoipCrossCrateEvent::SessionToDialog(_) => PlaneType::Signaling,
            RvoipCrossCrateEvent::DialogToSession(_) => PlaneType::Signaling,
            RvoipCrossCrateEvent::SessionToMedia(_) => PlaneType::Media,
            RvoipCrossCrateEvent::MediaToSession(_) => PlaneType::Signaling,
            RvoipCrossCrateEvent::DialogToTransport(_) => PlaneType::Transport,
            RvoipCrossCrateEvent::TransportToDialog(_) => PlaneType::Signaling,
            RvoipCrossCrateEvent::TransportToSession(_) => PlaneType::Signaling,
            RvoipCrossCrateEvent::MediaToRtp(_) => PlaneType::Transport,
            RvoipCrossCrateEvent::RtpToMedia(_) => PlaneType::Media,
            RvoipCrossCrateEvent::Orchestration(_) => PlaneType::Signaling,
            RvoipCrossCrateEvent::Core(_) => PlaneType::Signaling,
        }
    }

    fn priority(&self) -> EventPriority {
        match self {
            RvoipCrossCrateEvent::SessionToDialog(_) => EventPriority::High,
            RvoipCrossCrateEvent::DialogToSession(_) => EventPriority::High,
            RvoipCrossCrateEvent::SessionToMedia(_) => EventPriority::High,
            RvoipCrossCrateEvent::MediaToSession(_) => EventPriority::Normal,
            RvoipCrossCrateEvent::DialogToTransport(_) => EventPriority::High,
            RvoipCrossCrateEvent::TransportToDialog(_) => EventPriority::High,
            RvoipCrossCrateEvent::TransportToSession(_) => EventPriority::Normal,
            RvoipCrossCrateEvent::MediaToRtp(_) => EventPriority::Normal,
            RvoipCrossCrateEvent::RtpToMedia(_) => EventPriority::Normal,
            RvoipCrossCrateEvent::Orchestration(_) => EventPriority::Normal,
            RvoipCrossCrateEvent::Core(_) => EventPriority::Normal,
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl Event for RvoipCrossCrateEvent {
    fn event_type() -> &'static str {
        "rvoip_cross_crate_event"
    }

    fn priority() -> EventPriority {
        EventPriority::High // Cross-crate events are high priority by default
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl RoutableEvent for RvoipCrossCrateEvent {
    fn event_type(&self) -> &'static str {
        CrossCrateEvent::event_type(self)
    }

    fn session_id(&self) -> Option<&str> {
        // Extract session ID from the event if present
        match self {
            RvoipCrossCrateEvent::SessionToDialog(event) => match event {
                SessionToDialogEvent::InitiateCall { session_id, .. } => Some(session_id),
                SessionToDialogEvent::TerminateSession { session_id, .. } => Some(session_id),
                SessionToDialogEvent::HoldSession { session_id, .. } => Some(session_id),
                SessionToDialogEvent::ResumeSession { session_id, .. } => Some(session_id),
                SessionToDialogEvent::TransferCall { session_id, .. } => Some(session_id),
                SessionToDialogEvent::SendDtmf { session_id, .. } => Some(session_id),
                SessionToDialogEvent::StoreDialogMapping { session_id, .. } => Some(session_id),
                SessionToDialogEvent::ReferResponse { .. } => None, // No session_id in ReferResponse
                SessionToDialogEvent::SendRegisterResponse { .. } => None, // Transaction-based, no session_id
            },
            RvoipCrossCrateEvent::DialogToSession(event) => match event {
                DialogToSessionEvent::IncomingCall { session_id, .. } => Some(session_id),
                DialogToSessionEvent::CallStateChanged { session_id, .. } => Some(session_id),
                DialogToSessionEvent::CallProgress { session_id, .. } => Some(session_id),
                DialogToSessionEvent::CallEstablished { session_id, .. } => Some(session_id),
                DialogToSessionEvent::ByeReceived { session_id, .. } => Some(session_id),
                DialogToSessionEvent::CallTerminated { session_id, .. } => Some(session_id),
                DialogToSessionEvent::CallFailed { session_id, .. } => Some(session_id),
                DialogToSessionEvent::CallCancelled { session_id, .. } => Some(session_id),
                DialogToSessionEvent::SessionRefreshed { session_id, .. } => Some(session_id),
                DialogToSessionEvent::SessionRefreshFailed { session_id, .. } => Some(session_id),
                DialogToSessionEvent::AuthRequired { session_id, .. } => Some(session_id),
                DialogToSessionEvent::OutboundRequestCompleted { session_id, .. } => {
                    Some(session_id)
                }
                DialogToSessionEvent::CallRedirected { session_id, .. } => Some(session_id),
                DialogToSessionEvent::ReinviteGlare { session_id, .. } => Some(session_id),
                DialogToSessionEvent::SessionIntervalTooSmall { session_id, .. } => {
                    Some(session_id)
                }
                DialogToSessionEvent::DtmfReceived { session_id, .. } => Some(session_id),
                DialogToSessionEvent::DialogError { session_id, .. } => Some(session_id),
                DialogToSessionEvent::DialogCreated { .. } => None, // No session_id in DialogCreated
                DialogToSessionEvent::DialogStateChanged { session_id, .. } => Some(session_id),
                DialogToSessionEvent::ReinviteReceived { session_id, .. } => Some(session_id),
                DialogToSessionEvent::TransferRequested { session_id, .. } => Some(session_id),
                DialogToSessionEvent::AckReceived { session_id, .. } => Some(session_id),
                DialogToSessionEvent::RegistrationSuccess { session_id, .. } => Some(session_id),
                DialogToSessionEvent::RegistrationFailed { session_id, .. } => Some(session_id),
                DialogToSessionEvent::SubscriptionAccepted { session_id, .. } => Some(session_id),
                DialogToSessionEvent::SubscriptionFailed { session_id, .. } => Some(session_id),
                DialogToSessionEvent::NotifyReceived { session_id, .. } => Some(session_id),
                DialogToSessionEvent::MessageDelivered { session_id, .. } => Some(session_id),
                DialogToSessionEvent::MessageFailed { session_id, .. } => Some(session_id),
                DialogToSessionEvent::IncomingRegister { .. } => None, // No session_id yet for incoming REGISTER
                DialogToSessionEvent::OutboundFlowFailed { .. } => None, // Flow-level, not session-level
                DialogToSessionEvent::RegisteredFlowClosed { .. } => None, // Flow-level, not session-level
                DialogToSessionEvent::InfoReceived { session_id, .. } => Some(session_id),
                DialogToSessionEvent::MessageReceived { session_id, .. } => Some(session_id),
                DialogToSessionEvent::OptionsReceived { session_id, .. } => {
                    if session_id.is_empty() {
                        None
                    } else {
                        Some(session_id)
                    }
                }
            },
            RvoipCrossCrateEvent::SessionToMedia(event) => match event {
                SessionToMediaEvent::StartMediaStream { session_id, .. } => Some(session_id),
                SessionToMediaEvent::StopMediaStream { session_id, .. } => Some(session_id),
                SessionToMediaEvent::UpdateMediaStream { session_id, .. } => Some(session_id),
                SessionToMediaEvent::HoldMedia { session_id, .. } => Some(session_id),
                SessionToMediaEvent::ResumeMedia { session_id, .. } => Some(session_id),
                SessionToMediaEvent::StartRecording { session_id, .. } => Some(session_id),
                SessionToMediaEvent::StopRecording { session_id, .. } => Some(session_id),
                SessionToMediaEvent::PlayAudio { session_id, .. } => Some(session_id),
                SessionToMediaEvent::StopAudio { session_id, .. } => Some(session_id),
            },
            RvoipCrossCrateEvent::MediaToSession(event) => match event {
                MediaToSessionEvent::MediaStreamStarted { session_id, .. } => Some(session_id),
                MediaToSessionEvent::MediaStreamStopped { session_id, .. } => Some(session_id),
                MediaToSessionEvent::MediaQualityUpdate { session_id, .. } => Some(session_id),
                MediaToSessionEvent::RecordingStarted { session_id, .. } => Some(session_id),
                MediaToSessionEvent::RecordingStopped { session_id, .. } => Some(session_id),
                MediaToSessionEvent::AudioPlaybackFinished { session_id, .. } => Some(session_id),
                MediaToSessionEvent::MediaError { session_id, .. } => Some(session_id),
                MediaToSessionEvent::MediaFlowEstablished { session_id, .. } => Some(session_id),
                MediaToSessionEvent::MediaQualityDegraded { session_id, .. } => Some(session_id),
                MediaToSessionEvent::DtmfDetected { session_id, .. } => Some(session_id),
                MediaToSessionEvent::RtpTimeout { session_id, .. } => Some(session_id),
                MediaToSessionEvent::PacketLossThresholdExceeded { session_id, .. } => {
                    Some(session_id)
                }
            },
            RvoipCrossCrateEvent::DialogToTransport(_) => None, // Transport events don't have session context
            RvoipCrossCrateEvent::TransportToDialog(_) => None,
            RvoipCrossCrateEvent::TransportToSession(event) => event.session_id.as_deref(),
            RvoipCrossCrateEvent::MediaToRtp(event) => match event {
                MediaToRtpEvent::StartRtpStream { session_id, .. } => Some(session_id),
                MediaToRtpEvent::StopRtpStream { session_id, .. } => Some(session_id),
                MediaToRtpEvent::SendRtpPacket { session_id, .. } => Some(session_id),
                MediaToRtpEvent::UpdateRtpStream { session_id, .. } => Some(session_id),
            },
            RvoipCrossCrateEvent::RtpToMedia(event) => match event {
                RtpToMediaEvent::RtpStreamStarted { session_id, .. } => Some(session_id),
                RtpToMediaEvent::RtpStreamStopped { session_id, .. } => Some(session_id),
                RtpToMediaEvent::RtpPacketReceived { session_id, .. } => Some(session_id),
                RtpToMediaEvent::RtpStatisticsUpdate { session_id, .. } => Some(session_id),
                RtpToMediaEvent::RtpError { session_id, .. } => Some(session_id),
            },
            // Orchestration events use call_id, not SIP session_id, so no
            // session-bound routing is offered. Subscribers route by event_type.
            RvoipCrossCrateEvent::Orchestration(_) => None,
            // rvoip-core spine events use cross-transport ConnectionId /
            // SessionId / ConversationId vocabulary, not the SIP session_id
            // dispatched by RoutableEvent. Subscribers route by event_type.
            RvoipCrossCrateEvent::Core(_) => None,
        }
    }
}

// =============================================================================
// SIP TRACE EVENTS
// =============================================================================

/// Direction of a traced SIP message at the transport boundary.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum SipTraceDirection {
    /// Message received from a remote peer.
    Inbound,
    /// Message sent to a remote peer.
    Outbound,
}

impl SipTraceDirection {
    /// Compact arrow used by CLIs and logs.
    pub fn arrow(&self) -> &'static str {
        match self {
            Self::Inbound => "<",
            Self::Outbound => ">",
        }
    }
}

/// Runtime policy for SIP trace emission.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct SipTraceConfig {
    /// Whether SIP trace events should be emitted.
    pub enabled: bool,
    /// Suggested in-memory capacity for consumers that keep a trace ring.
    pub capacity: usize,
    /// Whether SIP request targets and non-allowlisted header values should be
    /// redacted.
    ///
    /// Disabling this is a sensitive development/operator override. Use
    /// [`Self::verbatim_for_development`] to make that intent explicit.
    pub redact_sensitive_headers: bool,
    /// Whether the trace may retain a body after the active redaction policy is
    /// applied. The safe redactor-less default emits only a fixed marker. A
    /// custom policy must explicitly retain body bytes, while fully verbatim
    /// built-in tracing also requires sensitive redaction to be disabled.
    pub include_body: bool,
}

impl SipTraceConfig {
    /// Default bounded trace capacity.
    pub const DEFAULT_CAPACITY: usize = 256;

    /// Create an enabled trace config with default redaction.
    pub fn enabled() -> Self {
        Self {
            enabled: true,
            ..Self::default()
        }
    }

    /// Explicitly permit verbatim request targets, headers, and included body
    /// bytes for controlled development diagnostics.
    ///
    /// This can disclose credentials, application metadata, telephone numbers,
    /// and SDP keying material. Production configurations must not select it.
    pub fn verbatim_for_development(mut self) -> Self {
        self.redact_sensitive_headers = false;
        self.include_body = true;
        self
    }
}

impl Default for SipTraceConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            capacity: Self::DEFAULT_CAPACITY,
            redact_sensitive_headers: true,
            include_body: true,
        }
    }
}

/// SIP message observed at the transport boundary.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SipTraceEvent {
    /// Coordinator-specific owner id used to filter global trace events.
    pub owner_id: String,
    /// Inbound or outbound at the local transport boundary.
    pub direction: SipTraceDirection,
    /// Transport flavour, for example `UDP`, `TCP`, or `TLS`.
    pub transport: String,
    /// Local socket address.
    pub local_addr: String,
    /// Remote socket address.
    pub remote_addr: String,
    /// Milliseconds since Unix epoch when the trace event was created.
    pub timestamp_unix_millis: u64,
    /// SIP start line, for example `INVITE sip:bob@example.com SIP/2.0`.
    pub start_line: String,
    /// Trace-policy result for the SIP `Call-ID` header when present. This is
    /// the original only when the active policy keeps or passes it through.
    pub sip_call_id: Option<String>,
    /// Session-core session id after mapping, when known.
    pub session_id: Option<String>,
    /// Redacted, optionally body-stripped SIP message text.
    pub raw_message: String,
    /// Original rendered message byte length before redaction/body stripping/truncation.
    pub original_len: usize,
    /// Whether `raw_message` was truncated for bounded diagnostics.
    pub truncated: bool,
    /// Whether headers or body content were redacted.
    pub redacted: bool,
}

impl fmt::Debug for SipTraceEvent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let safe_start_line = redact_sip_trace_start_line(&self.start_line);
        formatter
            .debug_struct("SipTraceEvent")
            .field("direction", &self.direction)
            .field("start_line", &safe_start_line)
            .field("original_len", &self.original_len)
            .field("raw_message_bytes", &self.raw_message.len())
            .field("truncated", &self.truncated)
            .field("redacted", &self.redacted)
            .field("session_present", &self.session_id.is_some())
            .finish()
    }
}

/// Transport metadata for SIP requests that are promoted from the transport
/// boundary to higher-level dialog/session events.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SipTransportContext {
    /// Transport flavor, for example `UDP`, `TCP`, `TLS`, `WS`, or `WSS`.
    pub transport: String,
    /// Local socket address that received or sent the SIP message.
    pub local_addr: String,
    /// Remote socket address for the SIP peer.
    pub remote_addr: String,
    /// Whether this hop used a credential-protecting transport such as TLS or
    /// WSS.
    pub secure: bool,
    /// Exact process-local connection flow that carried the message, when the
    /// transport is connection-oriented.
    ///
    /// This value is routing metadata, not an authorization credential and not
    /// a durable cluster identity. A consumer may return it only to the same
    /// live transport owner that produced it.
    #[serde(default)]
    pub flow_id: Option<u64>,
}

impl SipTransportContext {
    /// Construct a SIP transport context from wire-boundary metadata.
    pub fn new(
        transport: impl Into<String>,
        local_addr: impl Into<String>,
        remote_addr: impl Into<String>,
        secure: bool,
    ) -> Self {
        Self {
            transport: transport.into(),
            local_addr: local_addr.into(),
            remote_addr: remote_addr.into(),
            secure,
            flow_id: None,
        }
    }

    /// Attach the exact process-local connection flow observed at ingress.
    pub const fn with_flow_id(mut self, flow_id: u64) -> Self {
        self.flow_id = Some(flow_id);
        self
    }
}

/// Maximum rendered SIP message bytes kept in one trace event.
pub const SIP_TRACE_MAX_MESSAGE_BYTES: usize = 64 * 1024;

/// Fixed replacement for a request target in safe trace output.
pub const SIP_TRACE_REDACTED_REQUEST_URI: &str = "<redacted-request-uri>";

/// Fixed replacement for an untrusted SIP response reason phrase.
pub const SIP_TRACE_REDACTED_RESPONSE_REASON: &str = "<redacted-reason>";

/// Fixed replacement for a non-allowlisted SIP header value.
pub const SIP_TRACE_REDACTED_HEADER_VALUE: &str = "<redacted>";

/// Fixed replacement for a non-empty SIP message body.
pub const SIP_TRACE_REDACTED_BODY: &str = "<redacted body>";

/// Apply trace policy to a rendered SIP message.
pub fn format_sip_trace_message(raw: &str, config: &SipTraceConfig) -> (String, bool) {
    let original_len = raw.len();
    let mut message = normalize_line_endings(raw);

    if config.redact_sensitive_headers {
        message = redact_sip_message(&message);
    }

    if !config.include_body {
        message = strip_sip_body(&message);
    }

    let (message, truncated) = truncate_at_char_boundary(&message, SIP_TRACE_MAX_MESSAGE_BYTES);
    (
        format_truncation(message, original_len, truncated),
        truncated,
    )
}

/// Apply the configured trace policy to a separately retained SIP start line.
///
/// Request methods and the SIP version remain visible, while the complete
/// Request-URI is replaced. Response versions and status codes remain visible,
/// while the arbitrary reason phrase is replaced. Verbatim start lines require
/// sensitive redaction to be explicitly disabled.
pub fn format_sip_trace_start_line(start_line: &str, config: &SipTraceConfig) -> String {
    if config.redact_sensitive_headers {
        redact_sip_trace_start_line(start_line)
    } else {
        start_line.to_string()
    }
}

/// Replace untrusted fields in a rendered SIP start line.
///
/// The complete Request-URI and response reason phrase are replaced while the
/// method/version or version/status remain available for diagnostics. Both
/// malformed request and malformed response lines fail closed to a fixed
/// marker so parser errors cannot reflect attacker-controlled text.
pub fn redact_sip_trace_start_line(start_line: &str) -> String {
    if start_line.bytes().any(|byte| matches!(byte, b'\r' | b'\n')) {
        return "<redacted start line>".to_string();
    }

    if let Some(after_version) = strip_ascii_case_prefix(start_line, "SIP/2.0 ") {
        let Some((status, _reason)) = after_version.split_once(' ') else {
            return "<redacted start line>".to_string();
        };
        if status.len() == 3
            && status.bytes().all(|byte| byte.is_ascii_digit())
            && status
                .parse::<u16>()
                .is_ok_and(|status| (100..=699).contains(&status))
        {
            return format!("SIP/2.0 {status} {SIP_TRACE_REDACTED_RESPONSE_REASON}");
        }
        return "<redacted start line>".to_string();
    }

    let mut fields = start_line.split(' ');
    let (Some(method), Some(request_uri), Some(version), None) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return "<redacted start line>".to_string();
    };
    if is_sip_token(method) && !request_uri.is_empty() && version.eq_ignore_ascii_case("SIP/2.0") {
        let method = safe_auth_method_debug_label(method);
        format!("{method} {SIP_TRACE_REDACTED_REQUEST_URI} SIP/2.0")
    } else {
        "<redacted start line>".to_string()
    }
}

fn strip_ascii_case_prefix<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    value
        .get(..prefix.len())
        .filter(|candidate| candidate.eq_ignore_ascii_case(prefix))
        .map(|_| &value[prefix.len()..])
}

fn is_sip_token(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'-' | b'.' | b'!' | b'%' | b'*' | b'_' | b'+' | b'`' | b'\'' | b'~'
                )
        })
}

/// Produce a safe diagnostic rendering of a SIP message.
///
/// The Request-URI, every non-allowlisted header value, folded continuations
/// belonging to redacted headers, and every non-empty body are replaced with
/// fixed markers. This is intentionally conservative: new or application
/// headers are redacted until they are deliberately added to the allowlist.
/// It operates only on a diagnostic string and never changes wire bytes.
pub fn redact_sip_message(raw: &str) -> String {
    let normalized = normalize_line_endings(raw);
    let mut in_headers = true;
    let mut first_line = true;
    // A continuation is safe only after an explicitly allowlisted owning
    // header. Fail closed for an orphan fold before the first header.
    let mut redact_continuation = true;
    let mut body_redacted = false;
    let mut redacted = Vec::new();

    for line in normalized.lines() {
        let trimmed = line.trim_end_matches('\r');
        if first_line {
            redacted.push(redact_sip_trace_start_line(trimmed));
            first_line = false;
            continue;
        }
        if in_headers && trimmed.is_empty() {
            in_headers = false;
            redacted.push(String::new());
            continue;
        }

        if in_headers {
            if matches!(trimmed.as_bytes().first(), Some(b' ' | b'\t')) {
                if redact_continuation {
                    let leading_whitespace_len =
                        trimmed.len().saturating_sub(trimmed.trim_start().len());
                    redacted.push(format!(
                        "{}{SIP_TRACE_REDACTED_HEADER_VALUE}",
                        &trimmed[..leading_whitespace_len]
                    ));
                } else {
                    redacted.push(trimmed.to_string());
                }
                continue;
            }
            if let Some((name, _value)) = trimmed.split_once(':') {
                redact_continuation = !is_safe_sip_trace_header(name);
                if redact_continuation {
                    redacted.push(format!(
                        "{}: {SIP_TRACE_REDACTED_HEADER_VALUE}",
                        name.trim()
                    ));
                    continue;
                }
            } else {
                // A rendered SIP message should contain only the start line and
                // `name: value` header lines. Fail closed for malformed input.
                redact_continuation = true;
                redacted.push(SIP_TRACE_REDACTED_HEADER_VALUE.to_string());
                continue;
            }
        } else {
            if !body_redacted {
                redacted.push(SIP_TRACE_REDACTED_BODY.to_string());
                body_redacted = true;
            }
            continue;
        }

        redacted.push(trimmed.to_string());
    }

    redacted.join("\n")
}

fn normalize_line_endings(raw: &str) -> String {
    raw.replace("\r\n", "\n").replace('\r', "\n")
}

fn strip_sip_body(raw: &str) -> String {
    if let Some((headers, body)) = raw.split_once("\n\n") {
        if body.is_empty() {
            headers.to_string()
        } else {
            format!("{headers}\n\n<body omitted>")
        }
    } else {
        raw.to_string()
    }
}

/// Whether a free-text SIP header name is deliberately safe to retain in
/// production trace output.
///
/// Values of every unlisted or application-defined header are redacted. Keep
/// this allowlist synchronized with the typed policy in `rvoip-sip`.
pub fn is_safe_sip_trace_header(name: &str) -> bool {
    let name = name.trim().to_ascii_lowercase();
    matches!(
        name.as_str(),
        "call-id"
            | "i"
            | "content-length"
            | "l"
            | "content-type"
            | "c"
            | "cseq"
            | "max-forwards"
            | "allow"
            | "expires"
            | "min-expires"
            | "supported"
            | "k"
            | "rack"
            | "accept"
            | "accept-encoding"
            | "content-encoding"
            | "e"
            | "require"
            | "timestamp"
            | "priority"
            | "date"
            | "mime-version"
            | "proxy-require"
            | "unsupported"
            | "session-expires"
            | "min-se"
            | "rseq"
            | "allow-events"
            | "u"
    )
}

fn truncate_at_char_boundary(raw: &str, max_bytes: usize) -> (String, bool) {
    if raw.len() <= max_bytes {
        return (raw.to_string(), false);
    }

    let mut end = max_bytes;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    (raw[..end].to_string(), true)
}

fn format_truncation(mut message: String, original_len: usize, truncated: bool) -> String {
    if truncated {
        message.push_str(&format!(
            "\n\n<truncated: original message was {original_len} bytes>"
        ));
    }
    message
}

// =============================================================================
// SESSION-CORE ↔ DIALOG-CORE EVENTS
// =============================================================================

/// Events sent from session-core to dialog-core
#[derive(Clone, Serialize, Deserialize)]
pub enum SessionToDialogEvent {
    /// Request to initiate a new call
    InitiateCall {
        session_id: String,
        from: String,
        to: String,
        sdp_offer: Option<String>,
        headers: HashMap<String, String>,
    },

    /// Request to terminate a session
    TerminateSession { session_id: String, reason: String },

    /// Request to hold a session
    HoldSession { session_id: String },

    /// Request to resume a session from hold
    ResumeSession {
        session_id: String,
        sdp_offer: Option<String>,
    },

    /// Request to transfer a call
    TransferCall {
        session_id: String,
        target: String,
        transfer_type: TransferType,
    },

    /// Send DTMF tones
    SendDtmf { session_id: String, tones: String },

    /// Store dialog mapping (response to DialogCreated)
    StoreDialogMapping {
        session_id: String,
        dialog_id: String,
    },

    /// Response to REFER request (Accept/Reject decision)
    ReferResponse {
        transaction_id: String,
        accept: bool,
        status_code: u16,
        reason: String,
    },

    /// Send REGISTER response (401/200) - server-side
    SendRegisterResponse {
        transaction_id: String,
        status_code: u16,
        reason: String,
        www_authenticate: Option<String>, // For 401 challenge
        contact: Option<String>,          // For 200 OK
        expires: Option<u32>,             // For 200 OK
        /// SIP_API_DESIGN_2 Phase D — RFC 3261 §20.23 `Min-Expires` for
        /// 423 Interval Too Brief responses.
        min_expires: Option<u32>,
        /// SIP_API_DESIGN_2 Phase D — RFC 3608 `Service-Route` URIs
        /// returned on REGISTER 2xx; out-of-dialog requests within the
        /// registration binding SHOULD pre-load these as Route headers.
        service_route: Vec<String>,
        /// SIP_API_DESIGN_2 Phase D — RFC 3327 `Path` echo flag. When
        /// true, the registrar echoes any `Path:` headers seen on the
        /// inbound REGISTER back on the 2xx so subsequent re-targeted
        /// requests reach the UA through the same waypoints.
        path_echo: bool,
        /// SIP_API_DESIGN_2 Phase D — RFC 3455 `P-Associated-URI` list
        /// returned on REGISTER 2xx so the UA learns the additional
        /// AORs the registrar has provisioned for the same subscriber.
        associated_uri: Vec<String>,
        /// SIP_API_DESIGN_2 Phase D — additional application-staged
        /// headers as `(name, value)` wire-format tuples. The
        /// receiving dialog-core handler reconstructs `TypedHeader`s
        /// via sip-core; infra-common stays SIP-agnostic by carrying
        /// only strings here.
        extra_headers: Vec<(String, String)>,
    },
}

impl fmt::Debug for SessionToDialogEvent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InitiateCall {
                from,
                to,
                sdp_offer,
                headers,
                ..
            } => formatter
                .debug_struct("InitiateCall")
                .field("from_bytes", &from.len())
                .field("to_bytes", &to.len())
                .field("sdp_present", &sdp_offer.is_some())
                .field("sdp_bytes", &sdp_offer.as_ref().map_or(0, String::len))
                .field("header_count", &headers.len())
                .finish(),
            Self::TerminateSession { reason, .. } => formatter
                .debug_struct("TerminateSession")
                .field("reason_bytes", &reason.len())
                .finish(),
            Self::HoldSession { .. } => formatter.write_str("HoldSession"),
            Self::ResumeSession { sdp_offer, .. } => formatter
                .debug_struct("ResumeSession")
                .field("sdp_present", &sdp_offer.is_some())
                .field("sdp_bytes", &sdp_offer.as_ref().map_or(0, String::len))
                .finish(),
            Self::TransferCall { transfer_type, .. } => formatter
                .debug_struct("TransferCall")
                .field("transfer_type", transfer_type)
                .finish(),
            Self::SendDtmf { tones, .. } => formatter
                .debug_struct("SendDtmf")
                .field("tone_count", &tones.chars().count())
                .finish(),
            Self::StoreDialogMapping {
                session_id,
                dialog_id,
            } => formatter
                .debug_struct("StoreDialogMapping")
                .field("session_bytes", &session_id.len())
                .field("dialog_bytes", &dialog_id.len())
                .finish(),
            Self::ReferResponse {
                transaction_id,
                accept,
                status_code,
                reason,
            } => formatter
                .debug_struct("ReferResponse")
                .field("transaction_bytes", &transaction_id.len())
                .field("accept", accept)
                .field("status_code", status_code)
                .field("reason_bytes", &reason.len())
                .finish(),
            Self::SendRegisterResponse {
                status_code,
                reason,
                www_authenticate,
                contact,
                expires,
                min_expires,
                service_route,
                path_echo,
                associated_uri,
                extra_headers,
                ..
            } => formatter
                .debug_struct("SendRegisterResponse")
                .field("status_code", status_code)
                .field("reason_bytes", &reason.len())
                .field("www_authenticate_present", &www_authenticate.is_some())
                .field(
                    "www_authenticate_bytes",
                    &www_authenticate.as_ref().map_or(0, String::len),
                )
                .field("contact_present", &contact.is_some())
                .field("contact_bytes", &contact.as_ref().map_or(0, String::len))
                .field("expires", expires)
                .field("min_expires", min_expires)
                .field("service_route_count", &service_route.len())
                .field("path_echo", path_echo)
                .field("associated_uri_count", &associated_uri.len())
                .field("extra_header_count", &extra_headers.len())
                .finish(),
        }
    }
}

/// RFC 8224 STIR/SHAKEN PASSporT verification status, surfaced from
/// the dialog adapter to session-core through `IncomingCall`. Kept as
/// a plain SIP-agnostic enum so `infra-common` does not pull rvoip
/// types in. The dialog crate maps its richer `VerificationOutcome`
/// onto this enum via `IdentityVerificationStatus::from(&outcome)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum IdentityVerificationStatus {
    /// Signature verified, certificate chain trusted, claims match
    /// the SIP request, iat within the freshness window.
    Valid,
    /// `iat` outside the freshness window. RFC 8224 § 6.2.2 — 403.
    Stale,
    /// JWS signature did not verify. RFC 8224 § 6.2.2 — 438.
    BadSignature,
    /// Certificate chain failed to validate. RFC 8224 § 6.2.2 — 437.
    BadChain,
    /// PASSporT claim does not match the SIP request. RFC 8224
    /// § 6.2.2 — 438.
    ClaimMismatch,
    /// `info=` URL malformed or unsupported. RFC 8224 § 6.2.2 — 436.
    BadInfo,
    /// Inbound request had no `Identity:` header.
    NoIdentity,
}

/// Events sent from dialog-core to session-core
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutboundRequestOutcome {
    /// The peer returned a final SIP response for the exact request attempt.
    FinalResponse { status_code: u16 },
    /// The client transaction response timer expired without a final response.
    Timeout,
    /// The selected transport failed before a final response was received.
    TransportFailure,
}

/// Events sent from dialog-core to session-core
#[derive(Clone, Serialize, Deserialize)]
pub enum DialogToSessionEvent {
    /// Incoming call notification
    IncomingCall {
        session_id: String,
        call_id: String,
        from: String,
        to: String,
        sdp_offer: Option<String>,
        headers: HashMap<String, String>,
        /// Transaction ID for sending responses
        transaction_id: String,
        /// Source address for responses
        source_addr: String,
        /// SIP_API_DESIGN_2 Phase A: original inbound INVITE bytes,
        /// preserved end-to-end so `IncomingCall::raw_request()` can
        /// expose the parsed `Arc<Request>`. `infra-common` stays
        /// SIP-agnostic by carrying `Bytes`, not the typed Request.
        /// `None` for legacy publish sites that haven't been migrated
        /// yet.
        #[serde(skip)]
        raw_request: Option<Bytes>,
        /// Actual transport metadata from the inbound SIP hop, when available.
        #[serde(default)]
        transport: Option<SipTransportContext>,
        /// STIR/SHAKEN Phase 1: outcome of `PASSporTVerifier::verify`
        /// on the inbound INVITE. `None` when no verifier is
        /// installed (the default), so existing callers see no
        /// behaviour change. Reject paths (RFC 8224 §6.2.2 4xx)
        /// short-circuit at the dialog adapter and never reach this
        /// event — by the time session-core sees the call, the
        /// outcome is `Valid`, `NoIdentity`, or whatever the
        /// configured `VerificationPolicy` chose to annotate without
        /// rejecting.
        #[serde(default)]
        identity_verification: Option<IdentityVerificationStatus>,
    },

    /// Call state change notification
    CallStateChanged {
        session_id: String,
        new_state: CallState,
        reason: Option<String>,
    },

    /// Provisional 1xx call progress response received for an outgoing call.
    CallProgress {
        session_id: String,
        /// SIP provisional status code.
        status_code: u16,
        /// SIP reason phrase.
        reason_phrase: String,
        /// SDP body carried by the provisional response, if present.
        sdp: Option<String>,
        /// SIP_API_DESIGN_2 Phase A: original inbound response bytes
        /// so B2BUA callers can build an `IncomingResponse` view
        /// (`Allow` / `Supported` / `Server` carry-through to the
        /// downstream 183).
        #[serde(skip)]
        raw_response: Option<Bytes>,
    },

    /// Call successfully established
    CallEstablished {
        session_id: String,
        sdp_answer: Option<String>,
        /// SIP_API_DESIGN_2 Phase A: original inbound 200 OK bytes
        /// for downstream carry-through.
        #[serde(skip)]
        raw_response: Option<Bytes>,
    },

    /// Call terminated notification
    CallTerminated {
        session_id: String,
        reason: TerminationReason,
    },

    /// Inbound BYE received. The dialog layer has already sent the SIP 200 OK;
    /// session-core uses this method-specific event to run BYE cleanup.
    ByeReceived { session_id: String },

    /// Final failure response received for an outgoing request
    /// (3xx redirect, 4xx client error, 5xx server error, 6xx global failure).
    /// RFC 3261 §8.1.3 — the UAC transaction is complete on a final response.
    CallFailed {
        session_id: String,
        status_code: u16,
        reason_phrase: String,
        /// SIP_API_DESIGN_2 Phase A: original inbound failure response
        /// bytes so applications can inspect `Retry-After`, `Warning`,
        /// `Reason`, and friends via `IncomingResponse::raw_response()`.
        #[serde(skip)]
        raw_response: Option<Bytes>,
    },

    /// Caller cancelled before the call was answered (RFC 3261 §15.1.2 —
    /// 487 Request Terminated after CANCEL). Distinct from CallFailed so
    /// applications can render "missed call" UX rather than "call failed".
    CallCancelled { session_id: String },

    /// RFC 4028 session-timer refresh succeeded (UPDATE or re-INVITE
    /// completed round-trip). Emitted once per successful refresh.
    SessionRefreshed {
        session_id: String,
        expires_secs: u32,
    },

    /// RFC 4028 session-timer refresh failed; the dialog has been torn
    /// down with BYE (§10). A subsequent CallTerminated will also fire.
    SessionRefreshFailed { session_id: String, reason: String },

    /// RFC 3261 §22.2 — server challenged the UAC request. Emitted on any
    /// 401 Unauthorized or 407 Proxy Authentication Required that carries a
    /// parseable challenge header. Method-agnostic: INVITE, REGISTER, and
    /// future auth-challenged requests all route through this variant. If
    /// the caller has credentials on file, session-core computes the
    /// digest response and retries; otherwise this converts to a final
    /// `CallFailed` / `RegistrationFailed` at the app level.
    AuthRequired {
        session_id: String,
        /// Exact client transaction that received the challenge. This is an
        /// internal correlation token; consumers must not log its value.
        #[serde(default)]
        transaction_id: String,
        /// Exact Request-URI from the challenged outbound request. Digest
        /// authentication signs this URI, so it must never be reconstructed
        /// from session or dialog metadata.
        #[serde(default)]
        request_uri: String,
        /// 401 or 407.
        status_code: u16,
        /// Raw challenge header value (e.g. `Digest realm="...", nonce="..."`).
        /// Passed verbatim to `auth-core::DigestAuthenticator::parse_challenge`.
        challenge: String,
        /// Pre-extracted realm, convenience for logging / app-level routing.
        /// Authoritative parse is still done by auth-core.
        realm: Option<String>,
        /// SIP method of the challenged request, extracted from the
        /// response `CSeq:` header (`"INVITE"`, `"REGISTER"`, `"BYE"`,
        /// `"SUBSCRIBE"`, …). Empty string for legacy publish paths
        /// that haven't been updated to populate this field; the
        /// session-side handler treats `""` as "method-agnostic" and
        /// falls back to inspecting which `pending_*_options` stash
        /// is set on the session. Populated by
        /// `rvoip-sip-dialog/src/events/event_hub.rs` for the canonical
        /// 401/407 response path.
        method: String,
        /// Post-send transport telemetry for the challenged outbound request,
        /// when available. This is used by auth policy code to decide whether
        /// credential-bearing schemes such as Basic or Bearer may be sent on
        /// the retry. Older producers leave this as `None`.
        outbound_transport: Option<SipTransportContext>,
    },

    /// Exact terminal result for an outbound non-INVITE request attempt.
    ///
    /// Authentication challenges with a usable challenge are represented by
    /// [`Self::AuthRequired`] instead, so the retained request snapshot can be
    /// reused by the authenticated retry. Every other final response, timeout,
    /// or transport failure reaches this event.
    OutboundRequestCompleted {
        session_id: String,
        /// Exact client transaction correlation token. Its value is private
        /// signaling metadata and is redacted by the custom `Debug` impl.
        transaction_id: String,
        /// SIP method for the completed request attempt.
        method: String,
        outcome: OutboundRequestOutcome,
        /// Transaction-correlated SDP answer, when present.
        #[serde(default)]
        response_sdp: Option<String>,
    },

    /// 3xx redirect response received (RFC 3261 §8.1.3.4 / §21.3). The UAC
    /// SHOULD retry the INVITE against the first URI in `targets`. `q_values`
    /// carries the relative priority from Contact headers (RFC 3261 §20.10);
    /// each entry defaults to 1.0 when the server omits it.
    CallRedirected {
        session_id: String,
        status_code: u16,
        targets: Vec<String>,
        q_values: Vec<f32>,
    },

    /// 491 Request Pending for an outbound re-INVITE (RFC 3261 §14.1). The
    /// UAC SHOULD wait a random interval and retry the re-INVITE.
    ///
    /// An outbound UPDATE that receives 491 does **not** emit this event. It
    /// emits [`Self::OutboundRequestCompleted`] for the exact UPDATE client
    /// transaction so UPDATE-owned retained state is released without
    /// entering the re-INVITE retry state machine.
    ReinviteGlare { session_id: String },

    /// RFC 4028 §6 — 422 Session Interval Too Small on INVITE. The UAS
    /// requires a longer session interval than the UAC offered; its
    /// `Min-SE:` header (extracted into `min_se_secs`) carries the required
    /// floor. The UAC should resend the INVITE with a `Session-Expires`
    /// bumped to at least `min_se_secs`.
    ///
    /// session-core handles this transparently with a two-retry cap
    /// mirroring the 423 REGISTER-retry pattern. If the response is
    /// missing a parseable `Min-SE` header the event falls through to
    /// generic `CallFailed`.
    SessionIntervalTooSmall {
        session_id: String,
        /// Required minimum session interval, in seconds, parsed from the
        /// server's `Min-SE:` header.
        min_se_secs: u32,
    },

    /// DTMF tones received
    DtmfReceived { session_id: String, tones: String },

    /// Dialog error occurred
    DialogError {
        session_id: String,
        error: String,
        error_code: Option<u32>,
    },

    /// Dialog created (for session-core to track)
    DialogCreated { dialog_id: String, call_id: String },

    /// Dialog state changed
    DialogStateChanged {
        session_id: String,
        old_state: DialogState,
        new_state: DialogState,
    },

    /// Re-INVITE or UPDATE received (mid-dialog request). `method` is the
    /// uppercase SIP method string ("INVITE" or "UPDATE"); session-core
    /// uses it to dispatch to the correct state-table event.
    ReinviteReceived {
        session_id: String,
        sdp: Option<String>,
        method: String,
        /// SIP_API_DESIGN_2 Phase E: original inbound re-INVITE / UPDATE
        /// bytes so applications can build an `IncomingRequest` view
        /// for B2BUA carry-through to the downstream leg.
        #[serde(skip)]
        raw_request: Option<Bytes>,
        /// Actual transport metadata from the inbound SIP hop, when available.
        #[serde(default)]
        transport: Option<SipTransportContext>,
    },

    /// Transfer requested
    TransferRequested {
        session_id: String,
        refer_to: String,
        transfer_type: TransferType,
        transaction_id: String,
        /// Optional Referred-By header value from the REFER request.
        referred_by: Option<String>,
        /// Optional Replaces value, either from a Replaces header or the
        /// Refer-To URI for attended-transfer primitives.
        replaces: Option<String>,
        /// SIP_API_DESIGN_2 Phase E: original inbound REFER bytes so
        /// applications can inspect History-Info / Diversion / custom
        /// headers via the `IncomingRequest` view.
        #[serde(skip)]
        raw_request: Option<Bytes>,
        /// Actual transport metadata from the inbound SIP hop, when available.
        #[serde(default)]
        transport: Option<SipTransportContext>,
    },

    /// ACK received (for UAS state transitions)
    AckReceived {
        session_id: String,
        sdp: Option<String>,
    },

    /// Registration successful
    RegistrationSuccess { session_id: String },

    /// Registration failed
    RegistrationFailed {
        session_id: String,
        status_code: u16,
    },

    /// Subscription accepted
    SubscriptionAccepted { session_id: String },

    /// Subscription failed
    SubscriptionFailed {
        session_id: String,
        status_code: u16,
    },

    /// NOTIFY received.
    ///
    /// Published by dialog-core after validating an inbound NOTIFY and
    /// sending the 200 OK (RFC 6665). Session-core uses this to surface
    /// `Event::NotifyReceived` on the public event stream; for REFER
    /// subscriptions (`event_package == "refer"`) with a
    /// `message/sipfrag` body it also parses the sipfrag status line
    /// into `Event::TransferProgress` / `TransferCompleted` / `TransferFailed`
    /// so the transferor (including b2bua wrappers) can observe the
    /// transferee's progress.
    NotifyReceived {
        session_id: String,
        event_package: String,
        /// Raw `Subscription-State:` header value (unparsed), e.g.
        /// `"active;expires=3600"` or `"terminated;reason=noresource"`.
        subscription_state: Option<String>,
        /// Raw `Content-Type:` header value, e.g. `"message/sipfrag"`.
        content_type: Option<String>,
        body: Option<String>,
        /// SIP_API_DESIGN_2 Phase E: original inbound NOTIFY bytes
        /// for `IncomingRequest`-style typed inspection.
        #[serde(skip)]
        raw_request: Option<Bytes>,
        /// Actual transport metadata from the inbound SIP hop, when available.
        #[serde(default)]
        transport: Option<SipTransportContext>,
    },

    /// SIP_API_DESIGN_2 Phase E — in-dialog INFO (RFC 6086) received.
    /// Today's stack drops inbound INFO at the dialog-core layer; this
    /// variant bridges it to session-core so applications can wire
    /// SIP-INFO DTMF, fax flow control, and other mid-dialog
    /// signalling through a typed `IncomingRequest`.
    InfoReceived {
        session_id: String,
        /// Exact inbound server transaction. Older serialized events omit
        /// this field and remain observable, but cannot author an exact
        /// response.
        #[serde(default)]
        transaction_id: String,
        /// Raw inbound INFO bytes; subscribers reconstruct an
        /// `Arc<Request>` via `parse_message`.
        #[serde(skip)]
        raw_request: Option<Bytes>,
        /// Actual transport metadata from the inbound SIP hop, when available.
        #[serde(default)]
        transport: Option<SipTransportContext>,
    },

    /// SIP_API_DESIGN_2 Phase E — in-dialog MESSAGE (RFC 3428)
    /// received.
    MessageReceived {
        session_id: String,
        #[serde(skip)]
        raw_request: Option<Bytes>,
        /// Actual transport metadata from the inbound SIP hop, when available.
        #[serde(default)]
        transport: Option<SipTransportContext>,
    },

    /// SIP_API_DESIGN_2 Phase E — OPTIONS received. May arrive
    /// in-dialog (keep-alive probe on an established call) or
    /// out-of-dialog (capability query against the AOR); `session_id`
    /// is empty when out-of-dialog.
    OptionsReceived {
        session_id: String,
        #[serde(skip)]
        raw_request: Option<Bytes>,
        /// Actual transport metadata from the inbound SIP hop, when available.
        #[serde(default)]
        transport: Option<SipTransportContext>,
    },

    /// MESSAGE delivered
    MessageDelivered { session_id: String },

    /// MESSAGE delivery failed
    MessageFailed {
        session_id: String,
        status_code: u16,
    },

    /// Incoming REGISTER request (server-side)
    IncomingRegister {
        transaction_id: String,
        from_uri: String,
        to_uri: String,
        contact_uri: String,
        expires: u32,
        authorization: Option<String>, // Authorization header if present
        call_id: String,
        /// SIP_API_DESIGN_2 Phase A: original inbound REGISTER bytes,
        /// preserved so registrar surfaces can build an
        /// `IncomingRegister::raw_request()` view. `None` for legacy
        /// publish sites until migration.
        #[serde(skip)]
        raw_request: Option<Bytes>,
        /// Actual transport metadata from the inbound SIP hop, when available.
        #[serde(default)]
        transport: Option<SipTransportContext>,
    },

    /// RFC 5626 outbound flow has failed — the keep-alive ping either
    /// timed out, saw a transport-level connection close, or hit an
    /// unrecoverable send error. Session-core debounces this event per
    /// AoR and triggers a fresh REGISTER to re-establish the flow
    /// without waiting for registration expiry (§4.4.1 flow recovery).
    ///
    /// Flow-level, not session-level: `session_id()` returns `None`.
    OutboundFlowFailed {
        /// AoR (To URI of the REGISTER that established the flow,
        /// normalized to string form).
        aor: String,
        /// RFC 5626 §4.2 `reg-id` of the failed flow.
        reg_id: u32,
        /// RFC 5626 §4.1 instance URN of the UA.
        instance: String,
        /// Human-readable failure cause (`"PongTimeout"`,
        /// `"ConnectionClosed"`, or `"SendError"`) — used for
        /// telemetry and log correlation.
        reason: String,
    },

    /// Exact process-local flow closure used by a co-located registrar to
    /// degrade owned RFC 5626 bindings. The value is never persisted or
    /// rendered in diagnostics.
    RegisteredFlowClosed {
        /// Opaque process-local transport identity.
        flow_id: u64,
    },
}

fn safe_auth_method_debug_label(method: &str) -> &'static str {
    match method.trim().to_ascii_uppercase().as_str() {
        "INVITE" => "INVITE",
        "ACK" => "ACK",
        "REGISTER" => "REGISTER",
        "BYE" => "BYE",
        "CANCEL" => "CANCEL",
        "REFER" => "REFER",
        "NOTIFY" => "NOTIFY",
        "INFO" => "INFO",
        "UPDATE" => "UPDATE",
        "MESSAGE" => "MESSAGE",
        "OPTIONS" => "OPTIONS",
        "SUBSCRIBE" => "SUBSCRIBE",
        "PRACK" => "PRACK",
        "PUBLISH" => "PUBLISH",
        _ => "extension",
    }
}

fn safe_registration_status_debug_label(status: &RegistrationStatus) -> &'static str {
    match status {
        RegistrationStatus::Registered => "registered",
        RegistrationStatus::Unregistered => "unregistered",
        RegistrationStatus::Failed(_) => "failed",
    }
}

macro_rules! debug_dialog_variant {
    ($formatter:expr, $name:literal, $( $field:ident ),* $(,)?) => {{
        // Bindings remain explicit in each arm so new fields cannot be added
        // without reviewing the formatter, but arbitrary signaling values do
        // not cross the diagnostics boundary.
        $(let _ = $field;)*
        $formatter.write_str($name)
    }};
}

impl fmt::Debug for DialogToSessionEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IncomingCall {
                session_id,
                call_id,
                from,
                to,
                sdp_offer,
                headers,
                transaction_id,
                source_addr,
                raw_request,
                transport,
                identity_verification,
            } => debug_dialog_variant!(
                f,
                "IncomingCall",
                session_id,
                call_id,
                from,
                to,
                sdp_offer,
                headers,
                transaction_id,
                source_addr,
                raw_request,
                transport,
                identity_verification,
            ),
            Self::CallStateChanged {
                session_id,
                new_state,
                reason,
            } => debug_dialog_variant!(f, "CallStateChanged", session_id, new_state, reason),
            Self::CallProgress {
                session_id,
                status_code,
                reason_phrase,
                sdp,
                raw_response,
            } => debug_dialog_variant!(
                f,
                "CallProgress",
                session_id,
                status_code,
                reason_phrase,
                sdp,
                raw_response,
            ),
            Self::CallEstablished {
                session_id,
                sdp_answer,
                raw_response,
            } => debug_dialog_variant!(f, "CallEstablished", session_id, sdp_answer, raw_response,),
            Self::CallTerminated { session_id, reason } => {
                debug_dialog_variant!(f, "CallTerminated", session_id, reason)
            }
            Self::ByeReceived { session_id } => {
                debug_dialog_variant!(f, "ByeReceived", session_id)
            }
            Self::CallFailed {
                session_id,
                status_code,
                reason_phrase,
                raw_response,
            } => debug_dialog_variant!(
                f,
                "CallFailed",
                session_id,
                status_code,
                reason_phrase,
                raw_response,
            ),
            Self::CallCancelled { session_id } => {
                debug_dialog_variant!(f, "CallCancelled", session_id)
            }
            Self::SessionRefreshed {
                session_id,
                expires_secs,
            } => debug_dialog_variant!(f, "SessionRefreshed", session_id, expires_secs),
            Self::SessionRefreshFailed { session_id, reason } => {
                debug_dialog_variant!(f, "SessionRefreshFailed", session_id, reason)
            }
            Self::AuthRequired {
                session_id: _,
                transaction_id,
                request_uri,
                status_code,
                challenge,
                realm,
                method,
                outbound_transport,
            } => f
                .debug_struct("AuthRequired")
                .field("status_code", status_code)
                .field("challenge_present", &!challenge.is_empty())
                .field("challenge_bytes", &challenge.len())
                .field(
                    "realm_present",
                    &realm.as_ref().is_some_and(|value| !value.is_empty()),
                )
                .field(
                    "realm_bytes",
                    &realm.as_ref().map_or(0, |value| value.len()),
                )
                .field("method", &safe_auth_method_debug_label(method))
                .field("transaction_id_present", &!transaction_id.is_empty())
                .field("transaction_id_bytes", &transaction_id.len())
                .field("request_uri_present", &!request_uri.is_empty())
                .field("request_uri_bytes", &request_uri.len())
                .field("outbound_transport_present", &outbound_transport.is_some())
                .finish(),
            Self::OutboundRequestCompleted {
                session_id: _,
                transaction_id,
                method,
                outcome,
                response_sdp,
            } => f
                .debug_struct("OutboundRequestCompleted")
                .field("transaction_id_present", &!transaction_id.is_empty())
                .field("transaction_id_bytes", &transaction_id.len())
                .field("method", &safe_auth_method_debug_label(method))
                .field("outcome", outcome)
                .field("response_sdp_present", &response_sdp.is_some())
                .field(
                    "response_sdp_bytes",
                    &response_sdp.as_ref().map_or(0, String::len),
                )
                .finish(),
            Self::CallRedirected {
                session_id,
                status_code,
                targets,
                q_values,
            } => debug_dialog_variant!(
                f,
                "CallRedirected",
                session_id,
                status_code,
                targets,
                q_values,
            ),
            Self::ReinviteGlare { session_id } => {
                debug_dialog_variant!(f, "ReinviteGlare", session_id)
            }
            Self::SessionIntervalTooSmall {
                session_id,
                min_se_secs,
            } => debug_dialog_variant!(f, "SessionIntervalTooSmall", session_id, min_se_secs),
            Self::DtmfReceived { session_id, tones } => {
                debug_dialog_variant!(f, "DtmfReceived", session_id, tones)
            }
            Self::DialogError {
                session_id,
                error,
                error_code,
            } => debug_dialog_variant!(f, "DialogError", session_id, error, error_code),
            Self::DialogCreated { dialog_id, call_id } => {
                debug_dialog_variant!(f, "DialogCreated", dialog_id, call_id)
            }
            Self::DialogStateChanged {
                session_id,
                old_state,
                new_state,
            } => debug_dialog_variant!(f, "DialogStateChanged", session_id, old_state, new_state,),
            Self::ReinviteReceived {
                session_id,
                sdp,
                method,
                raw_request,
                transport,
            } => debug_dialog_variant!(
                f,
                "ReinviteReceived",
                session_id,
                sdp,
                method,
                raw_request,
                transport,
            ),
            Self::TransferRequested {
                session_id,
                refer_to,
                transfer_type,
                transaction_id,
                referred_by,
                replaces,
                raw_request,
                transport,
            } => debug_dialog_variant!(
                f,
                "TransferRequested",
                session_id,
                refer_to,
                transfer_type,
                transaction_id,
                referred_by,
                replaces,
                raw_request,
                transport,
            ),
            Self::AckReceived { session_id, sdp } => {
                debug_dialog_variant!(f, "AckReceived", session_id, sdp)
            }
            Self::RegistrationSuccess { session_id } => {
                debug_dialog_variant!(f, "RegistrationSuccess", session_id)
            }
            Self::RegistrationFailed {
                session_id,
                status_code,
            } => debug_dialog_variant!(f, "RegistrationFailed", session_id, status_code),
            Self::SubscriptionAccepted { session_id } => {
                debug_dialog_variant!(f, "SubscriptionAccepted", session_id)
            }
            Self::SubscriptionFailed {
                session_id,
                status_code,
            } => debug_dialog_variant!(f, "SubscriptionFailed", session_id, status_code),
            Self::NotifyReceived {
                session_id,
                event_package,
                subscription_state,
                content_type,
                body,
                raw_request,
                transport,
            } => debug_dialog_variant!(
                f,
                "NotifyReceived",
                session_id,
                event_package,
                subscription_state,
                content_type,
                body,
                raw_request,
                transport,
            ),
            Self::InfoReceived {
                session_id,
                transaction_id,
                raw_request,
                transport,
            } => debug_dialog_variant!(
                f,
                "InfoReceived",
                session_id,
                transaction_id,
                raw_request,
                transport,
            ),
            Self::MessageReceived {
                session_id,
                raw_request,
                transport,
            } => debug_dialog_variant!(f, "MessageReceived", session_id, raw_request, transport,),
            Self::OptionsReceived {
                session_id,
                raw_request,
                transport,
            } => debug_dialog_variant!(f, "OptionsReceived", session_id, raw_request, transport,),
            Self::MessageDelivered { session_id } => {
                debug_dialog_variant!(f, "MessageDelivered", session_id)
            }
            Self::MessageFailed {
                session_id,
                status_code,
            } => debug_dialog_variant!(f, "MessageFailed", session_id, status_code),
            Self::IncomingRegister {
                expires,
                authorization,
                raw_request,
                transport,
                ..
            } => f
                .debug_struct("IncomingRegister")
                .field("expires", expires)
                .field("authorization_present", &authorization.is_some())
                .field(
                    "authorization_bytes",
                    &authorization.as_ref().map_or(0, |value| value.len()),
                )
                .field("raw_request_present", &raw_request.is_some())
                .field(
                    "raw_request_bytes",
                    &raw_request.as_ref().map_or(0, Bytes::len),
                )
                .field("transport_present", &transport.is_some())
                .finish(),
            Self::OutboundFlowFailed {
                aor,
                reg_id,
                instance,
                reason,
            } => debug_dialog_variant!(f, "OutboundFlowFailed", aor, reg_id, instance, reason,),
            Self::RegisteredFlowClosed { flow_id: _ } => f
                .debug_struct("RegisteredFlowClosed")
                .field("flow_present", &true)
                .finish(),
        }
    }
}

// =============================================================================
// SESSION-CORE ↔ MEDIA-CORE EVENTS
// =============================================================================

/// Events sent from session-core to media-core
#[derive(Clone, Serialize, Deserialize)]
pub enum SessionToMediaEvent {
    /// Start media stream for session
    StartMediaStream {
        session_id: String,
        local_sdp: Option<String>,
        remote_sdp: Option<String>,
        media_config: MediaStreamConfig,
    },

    /// Stop media stream for session
    StopMediaStream { session_id: String },

    /// Update media stream configuration
    UpdateMediaStream {
        session_id: String,
        local_sdp: Option<String>,
        remote_sdp: Option<String>,
    },

    /// Hold media stream
    HoldMedia { session_id: String },

    /// Resume media stream
    ResumeMedia { session_id: String },

    /// Start recording
    StartRecording {
        session_id: String,
        file_path: String,
        format: RecordingFormat,
    },

    /// Stop recording
    StopRecording { session_id: String },

    /// Play audio file
    PlayAudio {
        session_id: String,
        file_path: String,
        loop_count: Option<u32>,
    },

    /// Stop audio playback
    StopAudio { session_id: String },
}

impl fmt::Debug for SessionToMediaEvent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StartMediaStream {
                local_sdp,
                remote_sdp,
                ..
            } => formatter
                .debug_struct("StartMediaStream")
                .field("local_sdp_present", &local_sdp.is_some())
                .field(
                    "local_sdp_bytes",
                    &local_sdp.as_ref().map_or(0, String::len),
                )
                .field("remote_sdp_present", &remote_sdp.is_some())
                .field(
                    "remote_sdp_bytes",
                    &remote_sdp.as_ref().map_or(0, String::len),
                )
                .finish(),
            Self::StopMediaStream { .. } => formatter.write_str("StopMediaStream"),
            Self::UpdateMediaStream {
                local_sdp,
                remote_sdp,
                ..
            } => formatter
                .debug_struct("UpdateMediaStream")
                .field("local_sdp_present", &local_sdp.is_some())
                .field(
                    "local_sdp_bytes",
                    &local_sdp.as_ref().map_or(0, String::len),
                )
                .field("remote_sdp_present", &remote_sdp.is_some())
                .field(
                    "remote_sdp_bytes",
                    &remote_sdp.as_ref().map_or(0, String::len),
                )
                .finish(),
            Self::HoldMedia { .. } => formatter.write_str("HoldMedia"),
            Self::ResumeMedia { .. } => formatter.write_str("ResumeMedia"),
            Self::StartRecording { .. } => formatter.write_str("StartRecording"),
            Self::StopRecording { .. } => formatter.write_str("StopRecording"),
            Self::PlayAudio { loop_count, .. } => formatter
                .debug_struct("PlayAudio")
                .field("loop_count", loop_count)
                .finish(),
            Self::StopAudio { .. } => formatter.write_str("StopAudio"),
        }
    }
}

/// Events sent from media-core to session-core
#[derive(Clone, Serialize, Deserialize)]
pub enum MediaToSessionEvent {
    /// Media stream started successfully
    MediaStreamStarted {
        session_id: String,
        local_port: u16,
        codec: String,
    },

    /// Media stream stopped
    MediaStreamStopped { session_id: String, reason: String },

    /// Media quality update
    MediaQualityUpdate {
        session_id: String,
        quality_metrics: MediaQualityMetrics,
    },

    /// Recording started
    RecordingStarted {
        session_id: String,
        file_path: String,
    },

    /// Recording stopped
    RecordingStopped {
        session_id: String,
        file_path: String,
        duration_ms: u64,
    },

    /// Audio playback finished
    AudioPlaybackFinished { session_id: String },

    /// Media error occurred
    MediaError {
        session_id: String,
        error: String,
        error_code: Option<u32>,
    },

    /// Media flow established
    MediaFlowEstablished { session_id: String },

    /// Media quality degraded
    MediaQualityDegraded {
        session_id: String,
        metrics: MediaQualityMetrics,
        severity: QualitySeverity,
    },

    /// DTMF detected
    DtmfDetected {
        session_id: String,
        digit: char,
        duration_ms: u32,
    },

    /// RTP timeout
    RtpTimeout {
        session_id: String,
        last_packet_time: u64,
    },

    /// Packet loss threshold exceeded
    PacketLossThresholdExceeded {
        session_id: String,
        loss_percentage: f32,
    },
}

impl fmt::Debug for MediaToSessionEvent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MediaStreamStarted {
                local_port, codec, ..
            } => formatter
                .debug_struct("MediaStreamStarted")
                .field("local_port", local_port)
                .field("codec_bytes", &codec.len())
                .finish(),
            Self::MediaStreamStopped { reason, .. } => formatter
                .debug_struct("MediaStreamStopped")
                .field("reason_bytes", &reason.len())
                .finish(),
            Self::MediaQualityUpdate {
                quality_metrics, ..
            } => formatter
                .debug_struct("MediaQualityUpdate")
                .field("quality_metrics", quality_metrics)
                .finish(),
            Self::RecordingStarted { file_path, .. } => formatter
                .debug_struct("RecordingStarted")
                .field("file_path_bytes", &file_path.len())
                .finish(),
            Self::RecordingStopped {
                file_path,
                duration_ms,
                ..
            } => formatter
                .debug_struct("RecordingStopped")
                .field("file_path_bytes", &file_path.len())
                .field("duration_ms", duration_ms)
                .finish(),
            Self::AudioPlaybackFinished { .. } => formatter.write_str("AudioPlaybackFinished"),
            Self::MediaError {
                error, error_code, ..
            } => formatter
                .debug_struct("MediaError")
                .field("error_bytes", &error.len())
                .field("error_code", error_code)
                .finish(),
            Self::MediaFlowEstablished { .. } => formatter.write_str("MediaFlowEstablished"),
            Self::MediaQualityDegraded {
                metrics, severity, ..
            } => formatter
                .debug_struct("MediaQualityDegraded")
                .field("metrics", metrics)
                .field("severity", severity)
                .finish(),
            Self::DtmfDetected { duration_ms, .. } => formatter
                .debug_struct("DtmfDetected")
                .field("duration_ms", duration_ms)
                .finish(),
            Self::RtpTimeout {
                last_packet_time, ..
            } => formatter
                .debug_struct("RtpTimeout")
                .field("last_packet_time", last_packet_time)
                .finish(),
            Self::PacketLossThresholdExceeded {
                loss_percentage, ..
            } => formatter
                .debug_struct("PacketLossThresholdExceeded")
                .field("loss_percentage", loss_percentage)
                .finish(),
        }
    }
}

// =============================================================================
// DIALOG-CORE ↔ SIP-TRANSPORT EVENTS
// =============================================================================

/// Events sent from dialog-core to sip-transport
#[derive(Clone, Serialize, Deserialize)]
pub enum DialogToTransportEvent {
    /// Send SIP message
    SendSipMessage {
        destination: String,
        method: String,
        headers: HashMap<String, String>,
        body: Option<String>,
        transaction_id: Option<String>,
    },

    /// Send SIP response
    SendSipResponse {
        transaction_id: String,
        status_code: u16,
        reason_phrase: String,
        headers: HashMap<String, String>,
        body: Option<String>,
    },

    /// Register SIP endpoint
    RegisterEndpoint {
        uri: String,
        expires: Option<u32>,
        contact: Option<String>,
    },

    /// Unregister SIP endpoint
    UnregisterEndpoint { uri: String },
}

impl fmt::Debug for DialogToTransportEvent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SendSipMessage {
                destination,
                method,
                headers,
                body,
                transaction_id,
            } => formatter
                .debug_struct("SendSipMessage")
                .field("destination_bytes", &destination.len())
                .field("method", &safe_auth_method_debug_label(method))
                .field("header_count", &headers.len())
                .field("body_present", &body.is_some())
                .field("body_bytes", &body.as_ref().map_or(0, String::len))
                .field("transaction_present", &transaction_id.is_some())
                .field(
                    "transaction_bytes",
                    &transaction_id.as_ref().map_or(0, String::len),
                )
                .finish(),
            Self::SendSipResponse {
                status_code,
                reason_phrase,
                headers,
                body,
                ..
            } => formatter
                .debug_struct("SendSipResponse")
                .field("status_code", status_code)
                .field("reason_phrase_bytes", &reason_phrase.len())
                .field("header_count", &headers.len())
                .field("body_present", &body.is_some())
                .field("body_bytes", &body.as_ref().map_or(0, String::len))
                .finish(),
            Self::RegisterEndpoint {
                uri,
                expires,
                contact,
            } => formatter
                .debug_struct("RegisterEndpoint")
                .field("uri_bytes", &uri.len())
                .field("expires", expires)
                .field("contact_present", &contact.is_some())
                .field("contact_bytes", &contact.as_ref().map_or(0, String::len))
                .finish(),
            Self::UnregisterEndpoint { uri } => formatter
                .debug_struct("UnregisterEndpoint")
                .field("uri_bytes", &uri.len())
                .finish(),
        }
    }
}

/// Events sent from sip-transport to dialog-core
#[derive(Clone, Serialize, Deserialize)]
pub enum TransportToDialogEvent {
    /// SIP message received
    SipMessageReceived {
        source: String,
        method: String,
        headers: HashMap<String, String>,
        body: Option<String>,
        transaction_id: String,
    },

    /// SIP response received
    SipResponseReceived {
        transaction_id: String,
        status_code: u16,
        reason_phrase: String,
        headers: HashMap<String, String>,
        body: Option<String>,
    },

    /// Transport error occurred
    TransportError {
        error: String,
        transaction_id: Option<String>,
    },

    /// Registration status update
    RegistrationStatusUpdate {
        uri: String,
        status: RegistrationStatus,
        expires: Option<u32>,
    },
}

impl fmt::Debug for TransportToDialogEvent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SipMessageReceived {
                source,
                method,
                headers,
                body,
                transaction_id,
            } => formatter
                .debug_struct("SipMessageReceived")
                .field("source_bytes", &source.len())
                .field("method", &safe_auth_method_debug_label(method))
                .field("header_count", &headers.len())
                .field("body_present", &body.is_some())
                .field("body_bytes", &body.as_ref().map_or(0, String::len))
                .field("transaction_bytes", &transaction_id.len())
                .finish(),
            Self::SipResponseReceived {
                status_code,
                reason_phrase,
                headers,
                body,
                ..
            } => formatter
                .debug_struct("SipResponseReceived")
                .field("status_code", status_code)
                .field("reason_phrase_bytes", &reason_phrase.len())
                .field("header_count", &headers.len())
                .field("body_present", &body.is_some())
                .field("body_bytes", &body.as_ref().map_or(0, String::len))
                .finish(),
            Self::TransportError {
                error,
                transaction_id,
            } => formatter
                .debug_struct("TransportError")
                .field("error_bytes", &error.len())
                .field("transaction_present", &transaction_id.is_some())
                .field(
                    "transaction_bytes",
                    &transaction_id.as_ref().map_or(0, String::len),
                )
                .finish(),
            Self::RegistrationStatusUpdate {
                uri,
                status,
                expires,
            } => formatter
                .debug_struct("RegistrationStatusUpdate")
                .field("uri_bytes", &uri.len())
                .field("status", &safe_registration_status_debug_label(status))
                .field("expires", expires)
                .finish(),
        }
    }
}

// =============================================================================
// MEDIA-CORE ↔ RTP-CORE EVENTS
// =============================================================================

/// Events sent from media-core to rtp-core
#[derive(Clone, Serialize, Deserialize)]
pub enum MediaToRtpEvent {
    /// Start RTP stream
    StartRtpStream {
        session_id: String,
        local_port: u16,
        remote_address: String,
        remote_port: u16,
        payload_type: u8,
        codec: String,
    },

    /// Stop RTP stream
    StopRtpStream { session_id: String },

    /// Send RTP packet
    SendRtpPacket {
        session_id: String,
        payload: Vec<u8>,
        timestamp: u32,
        sequence_number: u16,
    },

    /// Update RTP stream parameters
    UpdateRtpStream {
        session_id: String,
        remote_address: Option<String>,
        remote_port: Option<u16>,
    },
}

impl fmt::Debug for MediaToRtpEvent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StartRtpStream {
                local_port,
                remote_address,
                remote_port,
                payload_type,
                codec,
                ..
            } => formatter
                .debug_struct("StartRtpStream")
                .field("local_port", local_port)
                .field("remote_address_bytes", &remote_address.len())
                .field("remote_port", remote_port)
                .field("payload_type", payload_type)
                .field("codec_bytes", &codec.len())
                .finish(),
            Self::StopRtpStream { .. } => formatter.write_str("StopRtpStream"),
            Self::SendRtpPacket {
                payload,
                timestamp,
                sequence_number,
                ..
            } => formatter
                .debug_struct("SendRtpPacket")
                .field("payload_bytes", &payload.len())
                .field("timestamp", timestamp)
                .field("sequence_number", sequence_number)
                .finish(),
            Self::UpdateRtpStream {
                remote_address,
                remote_port,
                ..
            } => formatter
                .debug_struct("UpdateRtpStream")
                .field("remote_address_present", &remote_address.is_some())
                .field(
                    "remote_address_bytes",
                    &remote_address.as_ref().map_or(0, String::len),
                )
                .field("remote_port", remote_port)
                .finish(),
        }
    }
}

/// Events sent from rtp-core to media-core
#[derive(Clone, Serialize, Deserialize)]
pub enum RtpToMediaEvent {
    /// RTP stream started
    RtpStreamStarted { session_id: String, local_port: u16 },

    /// RTP stream stopped
    RtpStreamStopped { session_id: String, reason: String },

    /// RTP packet received
    RtpPacketReceived {
        session_id: String,
        payload: Vec<u8>,
        timestamp: u32,
        sequence_number: u16,
        payload_type: u8,
    },

    /// RTP statistics update
    RtpStatisticsUpdate {
        session_id: String,
        stats: RtpStatistics,
    },

    /// RTP error occurred
    RtpError { session_id: String, error: String },
}

impl fmt::Debug for RtpToMediaEvent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RtpStreamStarted { local_port, .. } => formatter
                .debug_struct("RtpStreamStarted")
                .field("local_port", local_port)
                .finish(),
            Self::RtpStreamStopped { reason, .. } => formatter
                .debug_struct("RtpStreamStopped")
                .field("reason_bytes", &reason.len())
                .finish(),
            Self::RtpPacketReceived {
                payload,
                timestamp,
                sequence_number,
                payload_type,
                ..
            } => formatter
                .debug_struct("RtpPacketReceived")
                .field("payload_bytes", &payload.len())
                .field("timestamp", timestamp)
                .field("sequence_number", sequence_number)
                .field("payload_type", payload_type)
                .finish(),
            Self::RtpStatisticsUpdate { stats, .. } => formatter
                .debug_struct("RtpStatisticsUpdate")
                .field("stats", stats)
                .finish(),
            Self::RtpError { error, .. } => formatter
                .debug_struct("RtpError")
                .field("error_bytes", &error.len())
                .finish(),
        }
    }
}

// =============================================================================
// SUPPORTING TYPES
// =============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum CallState {
    Initiating,
    Ringing,
    Active,
    OnHold,
    Transferring,
    Terminating,
    Terminated,
}

#[derive(Clone, Serialize, Deserialize)]
pub enum TerminationReason {
    LocalHangup,
    RemoteHangup,
    Rejected(String),
    Error(String),
    Timeout,
}

impl fmt::Debug for TerminationReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LocalHangup => formatter.write_str("LocalHangup"),
            Self::RemoteHangup => formatter.write_str("RemoteHangup"),
            Self::Rejected(reason) => formatter
                .debug_struct("Rejected")
                .field("reason_bytes", &reason.len())
                .finish(),
            Self::Error(error) => formatter
                .debug_struct("Error")
                .field("error_bytes", &error.len())
                .finish(),
            Self::Timeout => formatter.write_str("Timeout"),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum DialogState {
    Initial,
    Early,
    Confirmed,
    Recovering,
    Terminated,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum QualitySeverity {
    Low,
    Medium,
    High,
    Critical,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum TransferType {
    Blind,
    Attended,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MediaStreamConfig {
    pub codec: String,
    pub sample_rate: u32,
    pub channels: u8,
    pub enable_dtx: bool,
    pub enable_fec: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum RecordingFormat {
    Wav,
    Mp3,
    Flac,
}

/// Per-call media quality carried by
/// [`MediaToSessionEvent::MediaQualityUpdate`] and
/// [`MediaToSessionEvent::MediaQualityDegraded`].
///
/// "Local" values describe the stream this endpoint *receives* (measured
/// from arriving RTP). `remote_*` values are what the peer reported, in RTCP
/// receiver/sender report blocks, about the stream this endpoint *sends*;
/// they are `None` until such a report arrives, and stay `None` for a call
/// whose RTCP never reaches this endpoint.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MediaQualityMetrics {
    /// Estimated MOS (1.0–5.0) of the received stream. `0.0` means no
    /// estimate is available yet (nothing has been received).
    pub mos_score: f64,
    /// Locally observed loss on the received stream, as a fraction
    /// (`0.0..=1.0`).
    pub packet_loss: f64,
    /// Locally measured interarrival jitter of the received stream, ms.
    pub jitter_ms: f64,
    /// One-way delay estimate in ms (half the RTCP round-trip time), or `0`
    /// when no RTT has been measured.
    pub delay_ms: u64,
    /// RTP packets sent on this call.
    #[serde(default)]
    pub packets_sent: u64,
    /// RTP packets received on this call.
    #[serde(default)]
    pub packets_received: u64,
    /// RTP packets missing from the received stream (sequence gaps).
    #[serde(default)]
    pub packets_lost: u64,
    /// RTCP round-trip time in ms (from a report block's LSR/DLSR).
    #[serde(default)]
    pub rtt_ms: Option<f64>,
    /// Loss the peer reported on our sent stream, as a fraction
    /// (`0.0..=1.0`) over the peer's last reporting interval.
    #[serde(default)]
    pub remote_packet_loss: Option<f64>,
    /// Cumulative number of our packets the peer reported lost.
    #[serde(default)]
    pub remote_packets_lost: Option<i64>,
    /// Interarrival jitter the peer reported on our sent stream, ms.
    #[serde(default)]
    pub remote_jitter_ms: Option<f64>,
}

#[derive(Clone, Serialize, Deserialize)]
pub enum RegistrationStatus {
    Registered,
    Unregistered,
    Failed(String),
}

impl fmt::Debug for RegistrationStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Registered => formatter.write_str("Registered"),
            Self::Unregistered => formatter.write_str("Unregistered"),
            Self::Failed(error) => formatter
                .debug_struct("Failed")
                .field("error_bytes", &error.len())
                .finish(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RtpStatistics {
    pub packets_sent: u64,
    pub packets_received: u64,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub packet_loss_rate: f64,
    pub jitter_ms: f64,
}

/// Helper functions for creating cross-crate events
impl RvoipCrossCrateEvent {
    /// Create a session to dialog initiate call event
    pub fn initiate_call(
        session_id: String,
        from: String,
        to: String,
        sdp_offer: Option<String>,
    ) -> Self {
        RvoipCrossCrateEvent::SessionToDialog(SessionToDialogEvent::InitiateCall {
            session_id,
            from,
            to,
            sdp_offer,
            headers: HashMap::new(),
        })
    }

    /// Create an incoming call event
    pub fn incoming_call(
        session_id: String,
        call_id: String,
        from: String,
        to: String,
        sdp_offer: Option<String>,
    ) -> Self {
        RvoipCrossCrateEvent::DialogToSession(DialogToSessionEvent::IncomingCall {
            session_id,
            call_id,
            from,
            to,
            sdp_offer,
            headers: HashMap::new(),
            transaction_id: String::new(), // Must be set by caller
            source_addr: String::new(),    // Must be set by caller
            raw_request: None,
            transport: None,
            identity_verification: None,
        })
    }

    /// Create a call state changed event
    pub fn call_state_changed(
        session_id: String,
        new_state: CallState,
        reason: Option<String>,
    ) -> Self {
        RvoipCrossCrateEvent::DialogToSession(DialogToSessionEvent::CallStateChanged {
            session_id,
            new_state,
            reason,
        })
    }

    /// Create a provisional call progress event.
    pub fn call_progress(
        session_id: String,
        status_code: u16,
        reason_phrase: String,
        sdp: Option<String>,
    ) -> Self {
        RvoipCrossCrateEvent::DialogToSession(DialogToSessionEvent::CallProgress {
            session_id,
            status_code,
            reason_phrase,
            sdp,
            raw_response: None,
        })
    }

    /// Create a start media stream event
    pub fn start_media_stream(
        session_id: String,
        local_sdp: Option<String>,
        remote_sdp: Option<String>,
        config: MediaStreamConfig,
    ) -> Self {
        RvoipCrossCrateEvent::SessionToMedia(SessionToMediaEvent::StartMediaStream {
            session_id,
            local_sdp,
            remote_sdp,
            media_config: config,
        })
    }
}

// =============================================================================
// ORCHESTRATION-PLANE EVENTS
// =============================================================================

/// Wire-format orchestration events for cross-crate observability.
///
/// Mirrors `orchestration-core::OrchestrationEvent` with primitive payloads
/// (string IDs, no rich struct payloads) so the wire format does not pull
/// orchestration-core types into infra-common. Each variant maps to a
/// distinct `event_type()` string so `GlobalEventCoordinator` allocates a
/// separate broadcast channel per variant — a slow consumer of one variant
/// does not lag consumers of another.
///
/// In-process subscribers within orchestration-core continue to use the
/// rich, typed `OrchestrationEvent` API; this wire form exists for
/// cross-crate observers (logging sinks, future rvoip-harness, telemetry).
#[derive(Clone, Serialize, Deserialize)]
pub enum OrchestrationCrossCrateEvent {
    InboundCallReceived {
        call_id: String,
        caller_uri: String,
        to: String,
    },
    CallCreated {
        call_id: String,
    },
    CallQueued {
        call_id: String,
        queue_id: String,
    },
    CallDequeued {
        call_id: String,
        queue_id: String,
    },
    QueueOverflowed {
        call_id: String,
        from_queue_id: String,
        target: String,
        reason: String,
    },
    CallStatusChanged {
        call_id: String,
        from: String,
        to: String,
    },
    AgentStateChanged {
        agent_id: String,
        from: String,
        to: String,
    },
    AgentReserved {
        call_id: String,
        agent_id: String,
        offer_id: String,
    },
    AgentOfferAccepted {
        call_id: String,
        agent_id: String,
        offer_id: String,
    },
    AgentOfferRejected {
        call_id: String,
        agent_id: String,
        offer_id: String,
        reason: String,
    },
    AgentOfferTimedOut {
        call_id: String,
        agent_id: String,
        offer_id: String,
    },
    AgentOfferFailed {
        call_id: String,
        agent_id: String,
        offer_id: String,
        reason: String,
    },
    VoiceAiStarted {
        call_id: String,
        agent_id: String,
    },
    VoiceAiTranscript {
        call_id: String,
        agent_id: String,
        text: String,
        is_final: bool,
    },
    VoiceAiBargeIn {
        call_id: String,
        agent_id: String,
    },
    VoiceAiEnded {
        call_id: String,
        agent_id: String,
        reason: String,
    },
    BridgeStarted {
        call_id: String,
        bridge_id: String,
        caller_leg_id: String,
        agent_leg_id: String,
    },
    BridgeEnded {
        call_id: String,
        bridge_id: String,
        reason: String,
    },
    RecordingStarted {
        call_id: String,
        recording_id: String,
    },
    RecordingStopped {
        call_id: String,
        recording_id: String,
    },
    TransferRequested {
        call_id: String,
        from_agent_id: String,
        target: String,
    },
    TransferCompleted {
        call_id: String,
        target: String,
    },
    CallEnded {
        call_id: String,
        reason: String,
    },
    CallFailed {
        call_id: String,
        reason: String,
    },
}

impl fmt::Debug for OrchestrationCrossCrateEvent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OrchestrationCrossCrateEvent")
            .field("event_type", &self.event_type())
            .finish()
    }
}

impl OrchestrationCrossCrateEvent {
    /// Per-variant event type string, used by `GlobalEventCoordinator` to
    /// allocate a separate broadcast channel per variant.
    pub fn event_type(&self) -> EventTypeId {
        match self {
            Self::InboundCallReceived { .. } => "orchestration.inbound_call_received",
            Self::CallCreated { .. } => "orchestration.call_created",
            Self::CallQueued { .. } => "orchestration.call_queued",
            Self::CallDequeued { .. } => "orchestration.call_dequeued",
            Self::QueueOverflowed { .. } => "orchestration.queue_overflowed",
            Self::CallStatusChanged { .. } => "orchestration.call_status_changed",
            Self::AgentStateChanged { .. } => "orchestration.agent_state_changed",
            Self::AgentReserved { .. } => "orchestration.agent_reserved",
            Self::AgentOfferAccepted { .. } => "orchestration.agent_offer_accepted",
            Self::AgentOfferRejected { .. } => "orchestration.agent_offer_rejected",
            Self::AgentOfferTimedOut { .. } => "orchestration.agent_offer_timed_out",
            Self::AgentOfferFailed { .. } => "orchestration.agent_offer_failed",
            Self::VoiceAiStarted { .. } => "orchestration.voice_ai_started",
            Self::VoiceAiTranscript { .. } => "orchestration.voice_ai_transcript",
            Self::VoiceAiBargeIn { .. } => "orchestration.voice_ai_barge_in",
            Self::VoiceAiEnded { .. } => "orchestration.voice_ai_ended",
            Self::BridgeStarted { .. } => "orchestration.bridge_started",
            Self::BridgeEnded { .. } => "orchestration.bridge_ended",
            Self::RecordingStarted { .. } => "orchestration.recording_started",
            Self::RecordingStopped { .. } => "orchestration.recording_stopped",
            Self::TransferRequested { .. } => "orchestration.transfer_requested",
            Self::TransferCompleted { .. } => "orchestration.transfer_completed",
            Self::CallEnded { .. } => "orchestration.call_ended",
            Self::CallFailed { .. } => "orchestration.call_failed",
        }
    }

    /// All orchestration event-type strings, in declaration order. Used by
    /// `EventTypeRegistry::register_builtin_types` to register every variant.
    pub const ALL_EVENT_TYPES: &'static [EventTypeId] = &[
        "orchestration.inbound_call_received",
        "orchestration.call_created",
        "orchestration.call_queued",
        "orchestration.call_dequeued",
        "orchestration.queue_overflowed",
        "orchestration.call_status_changed",
        "orchestration.agent_state_changed",
        "orchestration.agent_reserved",
        "orchestration.agent_offer_accepted",
        "orchestration.agent_offer_rejected",
        "orchestration.agent_offer_timed_out",
        "orchestration.agent_offer_failed",
        "orchestration.voice_ai_started",
        "orchestration.voice_ai_transcript",
        "orchestration.voice_ai_barge_in",
        "orchestration.voice_ai_ended",
        "orchestration.bridge_started",
        "orchestration.bridge_ended",
        "orchestration.recording_started",
        "orchestration.recording_stopped",
        "orchestration.transfer_requested",
        "orchestration.transfer_completed",
        "orchestration.call_ended",
        "orchestration.call_failed",
    ];
}

// =============================================================================
// RVOIP-CORE SPINE EVENTS
// =============================================================================

/// Wire-format rvoip-core spine events for cross-crate observability.
///
/// Mirrors `rvoip_core::events::Event` with primitive payloads (string IDs,
/// no rich struct payloads) so the wire format does not pull rvoip-core types
/// into infra-common. Each variant maps to a distinct `event_type()` string
/// so `GlobalEventCoordinator` allocates a separate broadcast channel per
/// variant (a slow consumer of one variant does not lag others).
///
/// In-process subscribers within rvoip-core continue to use the rich, typed
/// `Event` API; this wire form exists for cross-crate observers (logging
/// sinks, harness, telemetry, the rvoip facade).
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub enum RvoipCoreCrossCrateEvent {
    // --- Conversation lifecycle ---
    ConversationOpened {
        conversation_id: String,
    },
    ConversationClosed {
        conversation_id: String,
    },

    // --- Session lifecycle ---
    SessionStarted {
        session_id: String,
        conversation_id: String,
    },
    SessionEnded {
        session_id: String,
    },
    /// A Session lost its last Connection and waits out its grace window.
    SessionGraceStarted {
        session_id: String,
    },
    /// A Connection rejoined a Session during its grace window.
    SessionGraceRejoined {
        session_id: String,
        connection_id: String,
    },
    /// A Session's grace window expired; `SessionEnded` follows.
    SessionGraceExpired {
        session_id: String,
    },
    SessionFailed {
        session_id: String,
        detail: String,
    },

    // --- Connection lifecycle ---
    ConnectionInbound {
        connection_id: String,
    },
    ConnectionOutbound {
        connection_id: String,
    },
    ConnectionConnected {
        connection_id: String,
    },
    /// Authentication completed. Identity, tenant, scope, and principal
    /// details are deliberately omitted from the process-wide event bus.
    ConnectionAuthenticated {
        connection_id: String,
    },
    /// Principal authentication completed. The principal itself is retained
    /// only on rvoip-core's tenant-authorized in-process event.
    ConnectionPrincipalAuthenticated {
        connection_id: String,
    },
    ConnectionProgress {
        connection_id: String,
        kind: String,
    },
    ConnectionEnded {
        connection_id: String,
        reason: String,
    },
    ConnectionFailed {
        connection_id: String,
        detail: String,
    },

    // --- Bridge lifecycle ---
    ConnectionsBridged {
        bridge_id: String,
        a: String,
        b: String,
    },
    ConnectionsUnbridged {
        bridge_id: String,
    },
    /// A peer handoff was prepared; followed by exactly one
    /// `PeerHandoffCommitted` or `PeerHandoffFailed`.
    PeerHandoffStarted {
        previous_bridge_id: String,
        retained: String,
        source: String,
        target: String,
    },
    /// A prepared peer handoff was rolled back. `reason` is a stable
    /// lowercase name.
    PeerHandoffFailed {
        previous_bridge_id: String,
        target: String,
        reason: String,
    },
    PeerHandoffCommitted {
        previous_bridge_id: String,
        bridge_id: String,
        retained: String,
        source: String,
        target: String,
    },

    // --- Transfer ---
    ConnectionTransferred {
        connection_id: String,
        target: String,
    },
    ConnectionTransferStatus {
        connection_id: String,
        status: String,
    },

    // --- Participant lifecycle ---
    ParticipantJoined {
        session_id: String,
        participant_id: String,
    },
    ParticipantLeft {
        session_id: String,
        participant_id: String,
    },
    ParticipantRoleChanged {
        conversation_id: String,
        session_id: Option<String>,
        participant_id: String,
        from: String,
        to: String,
    },

    // --- AI / listener attach ---
    /// `participant_id` is the Participant the agent joined the Session as,
    /// and `None` when the Connection is not bound to a Session.
    AiAttached {
        connection_id: String,
        attachment_id: String,
        participant_id: Option<String>,
        provider_ref: String,
        agent_version: Option<String>,
    },
    AiDetached {
        attachment_id: String,
    },
    /// How an AI attachment ended, emitted right before its `AiDetached`.
    /// `outcome` is `ended`, `cancelled` (the application detached the agent),
    /// `failed` or `timed_out`; `failure` is set only for `failed`, and is
    /// `provider` or `media`. Later versions may add values, so treat an
    /// unknown one as `failed`.
    AiTerminated {
        attachment_id: String,
        outcome: String,
        failure: Option<String>,
    },
    /// Bounded provider cleanup for an AI attachment did not finish cleanly.
    /// `reason` is `timed_out`, `close_failed` or `task_failed`.
    AiTeardownFailed {
        attachment_id: String,
        reason: String,
    },
    ListenerAttached {
        listener_id: String,
    },
    ListenerDetached {
        listener_id: String,
    },

    // --- Messaging ---
    MessageReceived {
        message_id: String,
        conversation_id: String,
    },
    DataMessageReceived {
        connection_id: String,
        body_size: usize,
        reliability: String,
    },
    MessageSent {
        message_id: String,
        conversation_id: String,
    },
    MessageDelivered {
        message_id: String,
    },
    MessageRead {
        message_id: String,
    },

    // --- DTMF ---
    DtmfReceived {
        connection_id: String,
        digits: String,
    },

    // --- Transcription / recording ---
    TranscriptTurn {
        stream_id: String,
        speaker: Option<String>,
        text: String,
        confidence: f32,
        is_final: bool,
        assigned_provider: Option<String>,
    },
    RecordingStarted {
        recording_id: String,
    },
    RecordingStopped {
        recording_id: String,
    },
    RecordingComplete {
        recording_id: String,
        sink: String,
        /// The uuid of the vCon this recording will belong to; see
        /// `rvoip_core::events::Event::RecordingComplete`. It may never be
        /// stored. `None` without a Session vCon.
        vcon_uuid: Option<String>,
    },
    /// A recording lost audio or could not produce its artifact. `reason` is
    /// a stable lowercase name; no media or sink error text is carried.
    RecordingFailed {
        recording_id: String,
        reason: String,
    },
    /// A transcription lost audio or did not shut down cleanly. `reason` is
    /// a stable lowercase name; no transcript or provider text is carried.
    TranscriptionFailed {
        transcription_id: String,
        reason: String,
    },

    /// A transcription run that emits per-segment results has started. No
    /// transcript text is carried.
    TranscriptionStarted {
        transcription_id: String,
    },
    /// One transcript segment of a run. `seq` orders the whole run; a
    /// segment's `revision` counts its updates, the last one being
    /// `is_final`. `started_at` is RFC 3339, and it is the arrival time
    /// when `start_is_estimated`. `role` is `caller` or `user` when a target
    /// or authorizer supplied it, else absent. `provider` and `model` are
    /// absent for segments not produced by an ASR provider.
    TranscriptSegment {
        transcription_id: String,
        seq: u64,
        segment_id: u64,
        revision: u32,
        is_final: bool,
        participant_id: String,
        role: Option<String>,
        session_id: Option<String>,
        connection_id: String,
        stream_id: String,
        text: String,
        confidence: f32,
        started_at: String,
        start_is_estimated: bool,
        duration_ms: Option<u64>,
        language: Option<String>,
        provider: Option<String>,
        model: Option<String>,
    },
    /// One leg of a run ended; the other legs of the run may continue.
    /// `reason` is a stable lowercase name.
    TranscriptionLegEnded {
        transcription_id: String,
        participant_id: String,
        connection_id: String,
        reason: String,
    },
    /// The run ended; it is the last event of the run. `last_seq` is the
    /// highest `seq` emitted, or 0 when no segment was emitted.
    TranscriptionEnded {
        transcription_id: String,
        reason: String,
        last_seq: u64,
    },

    // --- vCon ---
    VconReady {
        session_id: String,
        handle_url: String,
        content_hash: String,
        vcon_uuid: String,
    },
    /// A recording belongs to a Session's finalized vCon; follows that
    /// Session's `VconReady` with the same `handle_url` and `content_hash`.
    RecordingVconLinked {
        recording_id: String,
        session_id: String,
        connection_ids: Vec<String>,
        handle_url: String,
        content_hash: String,
        vcon_uuid: String,
    },
    /// One participant/Connection stretch of a recording; follows that
    /// recording's `RecordingVconLinked`. Times are RFC 3339.
    RecordingParticipantProvenance {
        recording_id: String,
        session_id: String,
        handle_url: String,
        content_hash: String,
        participant_id: String,
        connection_id: String,
        started_at: String,
        ended_at: Option<String>,
    },
    VconRedacted {
        session_id: String,
        old_url: String,
        new_url: String,
    },
    /// A Session ended without a vCon; no `VconReady` follows. `reason` is
    /// a stable lowercase name.
    VconFailed {
        session_id: String,
        reason: String,
    },

    // --- Identity ---
    IdentityAssuranceChanged {
        connection_id: String,
        identity_id: Option<String>,
    },
    IdentityStepUpRequested {
        connection_id: String,
        required: String,
    },
    /// A step-up response arrived. The credential is never copied onto the
    /// process-wide event bus.
    IdentityStepUpResponseReceived {
        connection_id: String,
        method: String,
    },

    // --- Registration ---
    RegistrationChanged {
        aor: String,
    },
    RegistrationHeartbeat {
        aor: String,
    },

    // --- Observability ---
    CapacityReport {
        tenant_id: Option<String>,
        active_connections: u64,
        active_bridges: u64,
        admission_in_use: u64,
    },
    UsageRecord {
        tenant_id: String,
        kind: String,
        units: u64,
    },
    Anomaly {
        kind: String,
        connection_id: Option<String>,
        detail: String,
    },
    MediaQuality {
        connection_id: String,
        jitter_ms: f32,
        packet_loss_pct: f32,
        mos: Option<f32>,
    },
    BargeInDetected {
        connection_id: String,
        ai_attachment_id: String,
    },
    ActiveSpeakerChanged {
        session_id: String,
        connection_id: String,
        audio_level_dbov: i8,
    },
    /// An AI provider heard `participant_id` start speaking.
    AiSpeechStarted {
        session_id: String,
        participant_id: String,
        connection_id: String,
    },
    /// An AI provider heard `participant_id` stop speaking.
    AiSpeechStopped {
        session_id: String,
        participant_id: String,
        connection_id: String,
    },
    /// An AI provider transcribed `participant_id`. The text is never on
    /// this bus; it is on rvoip-core's in-process event when enabled.
    AiTranscript {
        session_id: String,
        participant_id: String,
        connection_id: String,
        is_final: bool,
    },
    /// An AI agent asked for a tool. Arguments are never on this bus.
    AiToolIntent {
        session_id: String,
        participant_id: String,
        connection_id: String,
        call_id: Option<String>,
        tool_name: Option<String>,
    },
    /// A tool call ended. `outcome` is `completed`, `failed`, `timed_out` or
    /// `cancelled`; `failure` is a fixed category, set only for `failed`.
    /// Later versions may add values. Results are never on this bus.
    AiToolCompleted {
        session_id: String,
        participant_id: String,
        connection_id: String,
        call_id: Option<String>,
        tool_name: Option<String>,
        outcome: String,
        failure: Option<String>,
        duration_ms: u64,
    },
}

impl fmt::Debug for RvoipCoreCrossCrateEvent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RvoipCoreCrossCrateEvent")
            .field("event_type", &self.event_type())
            .finish()
    }
}

impl RvoipCoreCrossCrateEvent {
    /// Per-variant event type string, used by `GlobalEventCoordinator` to
    /// allocate a separate broadcast channel per variant.
    pub fn event_type(&self) -> EventTypeId {
        match self {
            Self::ConversationOpened { .. } => "rvoip_core.conversation_opened",
            Self::ConversationClosed { .. } => "rvoip_core.conversation_closed",
            Self::SessionStarted { .. } => "rvoip_core.session_started",
            Self::SessionEnded { .. } => "rvoip_core.session_ended",
            Self::SessionGraceStarted { .. } => "rvoip_core.session_grace_started",
            Self::SessionGraceRejoined { .. } => "rvoip_core.session_grace_rejoined",
            Self::SessionGraceExpired { .. } => "rvoip_core.session_grace_expired",
            Self::SessionFailed { .. } => "rvoip_core.session_failed",
            Self::ConnectionInbound { .. } => "rvoip_core.connection_inbound",
            Self::ConnectionOutbound { .. } => "rvoip_core.connection_outbound",
            Self::ConnectionConnected { .. } => "rvoip_core.connection_connected",
            Self::ConnectionAuthenticated { .. } => "rvoip_core.connection_authenticated",
            Self::ConnectionPrincipalAuthenticated { .. } => {
                "rvoip_core.connection_principal_authenticated"
            }
            Self::ConnectionProgress { .. } => "rvoip_core.connection_progress",
            Self::ConnectionEnded { .. } => "rvoip_core.connection_ended",
            Self::ConnectionFailed { .. } => "rvoip_core.connection_failed",
            Self::ConnectionsBridged { .. } => "rvoip_core.connections_bridged",
            Self::ConnectionsUnbridged { .. } => "rvoip_core.connections_unbridged",
            Self::PeerHandoffStarted { .. } => "rvoip_core.peer_handoff_started",
            Self::PeerHandoffFailed { .. } => "rvoip_core.peer_handoff_failed",
            Self::PeerHandoffCommitted { .. } => "rvoip_core.peer_handoff_committed",
            Self::ConnectionTransferred { .. } => "rvoip_core.connection_transferred",
            Self::ConnectionTransferStatus { .. } => "rvoip_core.connection_transfer_status",
            Self::ParticipantJoined { .. } => "rvoip_core.participant_joined",
            Self::ParticipantLeft { .. } => "rvoip_core.participant_left",
            Self::ParticipantRoleChanged { .. } => "rvoip_core.participant_role_changed",
            Self::AiAttached { .. } => "rvoip_core.ai_attached",
            Self::AiDetached { .. } => "rvoip_core.ai_detached",
            Self::AiTerminated { .. } => "rvoip_core.ai_terminated",
            Self::AiTeardownFailed { .. } => "rvoip_core.ai_teardown_failed",
            Self::ListenerAttached { .. } => "rvoip_core.listener_attached",
            Self::ListenerDetached { .. } => "rvoip_core.listener_detached",
            Self::MessageReceived { .. } => "rvoip_core.message_received",
            Self::DataMessageReceived { .. } => "rvoip_core.data_message_received",
            Self::MessageSent { .. } => "rvoip_core.message_sent",
            Self::MessageDelivered { .. } => "rvoip_core.message_delivered",
            Self::MessageRead { .. } => "rvoip_core.message_read",
            Self::DtmfReceived { .. } => "rvoip_core.dtmf_received",
            Self::TranscriptTurn { .. } => "rvoip_core.transcript_turn",
            Self::RecordingStarted { .. } => "rvoip_core.recording_started",
            Self::RecordingStopped { .. } => "rvoip_core.recording_stopped",
            Self::RecordingComplete { .. } => "rvoip_core.recording_complete",
            Self::RecordingFailed { .. } => "rvoip_core.recording_failed",
            Self::TranscriptionFailed { .. } => "rvoip_core.transcription_failed",
            Self::TranscriptionStarted { .. } => "rvoip_core.transcription_started",
            Self::TranscriptSegment { .. } => "rvoip_core.transcript_segment",
            Self::TranscriptionLegEnded { .. } => "rvoip_core.transcription_leg_ended",
            Self::TranscriptionEnded { .. } => "rvoip_core.transcription_ended",
            Self::VconReady { .. } => "rvoip_core.vcon_ready",
            Self::RecordingVconLinked { .. } => "rvoip_core.recording_vcon_linked",
            Self::RecordingParticipantProvenance { .. } => {
                "rvoip_core.recording_participant_provenance"
            }
            Self::VconRedacted { .. } => "rvoip_core.vcon_redacted",
            Self::VconFailed { .. } => "rvoip_core.vcon_failed",
            Self::IdentityAssuranceChanged { .. } => "rvoip_core.identity_assurance_changed",
            Self::IdentityStepUpRequested { .. } => "rvoip_core.identity_step_up_requested",
            Self::IdentityStepUpResponseReceived { .. } => {
                "rvoip_core.identity_step_up_response_received"
            }
            Self::RegistrationChanged { .. } => "rvoip_core.registration_changed",
            Self::RegistrationHeartbeat { .. } => "rvoip_core.registration_heartbeat",
            Self::CapacityReport { .. } => "rvoip_core.capacity_report",
            Self::UsageRecord { .. } => "rvoip_core.usage_record",
            Self::Anomaly { .. } => "rvoip_core.anomaly",
            Self::MediaQuality { .. } => "rvoip_core.media_quality",
            Self::BargeInDetected { .. } => "rvoip_core.barge_in_detected",
            Self::ActiveSpeakerChanged { .. } => "rvoip_core.active_speaker_changed",
            Self::AiSpeechStarted { .. } => "rvoip_core.ai_speech_started",
            Self::AiSpeechStopped { .. } => "rvoip_core.ai_speech_stopped",
            Self::AiTranscript { .. } => "rvoip_core.ai_transcript",
            Self::AiToolIntent { .. } => "rvoip_core.ai_tool_intent",
            Self::AiToolCompleted { .. } => "rvoip_core.ai_tool_completed",
        }
    }

    /// All rvoip-core event-type strings, in declaration order. Used by
    /// `EventTypeRegistry::register_builtin_types` to register every variant.
    pub const ALL_EVENT_TYPES: &'static [EventTypeId] = &[
        "rvoip_core.conversation_opened",
        "rvoip_core.conversation_closed",
        "rvoip_core.session_started",
        "rvoip_core.session_ended",
        "rvoip_core.session_grace_started",
        "rvoip_core.session_grace_rejoined",
        "rvoip_core.session_grace_expired",
        "rvoip_core.session_failed",
        "rvoip_core.connection_inbound",
        "rvoip_core.connection_outbound",
        "rvoip_core.connection_connected",
        "rvoip_core.connection_authenticated",
        "rvoip_core.connection_principal_authenticated",
        "rvoip_core.connection_progress",
        "rvoip_core.connection_ended",
        "rvoip_core.connection_failed",
        "rvoip_core.connections_bridged",
        "rvoip_core.connections_unbridged",
        "rvoip_core.peer_handoff_started",
        "rvoip_core.peer_handoff_failed",
        "rvoip_core.peer_handoff_committed",
        "rvoip_core.connection_transferred",
        "rvoip_core.connection_transfer_status",
        "rvoip_core.participant_joined",
        "rvoip_core.participant_left",
        "rvoip_core.participant_role_changed",
        "rvoip_core.ai_attached",
        "rvoip_core.ai_detached",
        "rvoip_core.ai_terminated",
        "rvoip_core.ai_teardown_failed",
        "rvoip_core.listener_attached",
        "rvoip_core.listener_detached",
        "rvoip_core.message_received",
        "rvoip_core.data_message_received",
        "rvoip_core.message_sent",
        "rvoip_core.message_delivered",
        "rvoip_core.message_read",
        "rvoip_core.dtmf_received",
        "rvoip_core.transcript_turn",
        "rvoip_core.recording_started",
        "rvoip_core.recording_stopped",
        "rvoip_core.recording_complete",
        "rvoip_core.recording_failed",
        "rvoip_core.transcription_failed",
        "rvoip_core.transcription_started",
        "rvoip_core.transcript_segment",
        "rvoip_core.transcription_leg_ended",
        "rvoip_core.transcription_ended",
        "rvoip_core.vcon_ready",
        "rvoip_core.recording_vcon_linked",
        "rvoip_core.recording_participant_provenance",
        "rvoip_core.vcon_redacted",
        "rvoip_core.vcon_failed",
        "rvoip_core.identity_assurance_changed",
        "rvoip_core.identity_step_up_requested",
        "rvoip_core.identity_step_up_response_received",
        "rvoip_core.registration_changed",
        "rvoip_core.registration_heartbeat",
        "rvoip_core.capacity_report",
        "rvoip_core.usage_record",
        "rvoip_core.anomaly",
        "rvoip_core.media_quality",
        "rvoip_core.barge_in_detected",
        "rvoip_core.active_speaker_changed",
        "rvoip_core.ai_speech_started",
        "rvoip_core.ai_speech_stopped",
        "rvoip_core.ai_transcript",
        "rvoip_core.ai_tool_intent",
        "rvoip_core.ai_tool_completed",
    ];
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_event_type_identification() {
        let event = RvoipCrossCrateEvent::initiate_call(
            "test_session".to_string(),
            "alice@example.com".to_string(),
            "bob@example.com".to_string(),
            None,
        );

        assert_eq!(CrossCrateEvent::event_type(&event), "session_to_dialog");
        assert_eq!(event.source_plane(), PlaneType::Signaling);
        assert_eq!(event.target_plane(), PlaneType::Signaling);
        assert_eq!(event.priority(), EventPriority::High);
    }

    #[test]
    fn test_event_serialization() {
        let event = RvoipCrossCrateEvent::call_state_changed(
            "test_session".to_string(),
            CallState::Active,
            None,
        );

        // Test that events can be serialized and deserialized
        let serialized = serde_json::to_string(&event).unwrap();
        let deserialized: RvoipCrossCrateEvent = serde_json::from_str(&serialized).unwrap();

        assert_eq!(
            CrossCrateEvent::event_type(&deserialized),
            CrossCrateEvent::event_type(&event)
        );
    }

    #[test]
    fn core_projection_variants_round_trip_with_distinct_registered_types() {
        let events = [
            RvoipCoreCrossCrateEvent::ConnectionAuthenticated {
                connection_id: "conn-auth".into(),
            },
            RvoipCoreCrossCrateEvent::ConnectionPrincipalAuthenticated {
                connection_id: "conn-principal".into(),
            },
            RvoipCoreCrossCrateEvent::ConnectionTransferStatus {
                connection_id: "conn-transfer".into(),
                status: "Accepted".into(),
            },
            RvoipCoreCrossCrateEvent::IdentityStepUpRequested {
                connection_id: "conn-request".into(),
                required: "UserAuthorized".into(),
            },
            RvoipCoreCrossCrateEvent::IdentityStepUpResponseReceived {
                connection_id: "conn-response".into(),
                method: "bearer".into(),
            },
            RvoipCoreCrossCrateEvent::AiAttached {
                connection_id: "conn-attach".into(),
                attachment_id: "ai-1".into(),
                participant_id: Some("part-1".into()),
                provider_ref: "agent".into(),
                agent_version: Some("2026-12".into()),
            },
            RvoipCoreCrossCrateEvent::AiTerminated {
                attachment_id: "ai-1".into(),
                outcome: "failed".into(),
                failure: Some("provider".into()),
            },
            RvoipCoreCrossCrateEvent::BargeInDetected {
                connection_id: "conn-barge".into(),
                ai_attachment_id: "ai-1".into(),
            },
            RvoipCoreCrossCrateEvent::ActiveSpeakerChanged {
                session_id: "session-1".into(),
                connection_id: "conn-speaker".into(),
                audio_level_dbov: -24,
            },
            RvoipCoreCrossCrateEvent::AiSpeechStarted {
                session_id: "session-1".into(),
                participant_id: "part-1".into(),
                connection_id: "conn-ai".into(),
            },
            RvoipCoreCrossCrateEvent::AiSpeechStopped {
                session_id: "session-1".into(),
                participant_id: "part-1".into(),
                connection_id: "conn-ai".into(),
            },
            RvoipCoreCrossCrateEvent::AiTranscript {
                session_id: "session-1".into(),
                participant_id: "part-1".into(),
                connection_id: "conn-ai".into(),
                is_final: true,
            },
            RvoipCoreCrossCrateEvent::AiToolIntent {
                session_id: "session-1".into(),
                participant_id: "part-1".into(),
                connection_id: "conn-ai".into(),
                call_id: Some("call-1".into()),
                tool_name: Some("lookup_order".into()),
            },
            RvoipCoreCrossCrateEvent::AiToolCompleted {
                session_id: "session-1".into(),
                participant_id: "part-1".into(),
                connection_id: "conn-ai".into(),
                call_id: Some("call-1".into()),
                tool_name: None,
                outcome: "failed".into(),
                failure: Some("tool".into()),
                duration_ms: 12,
            },
            RvoipCoreCrossCrateEvent::RecordingFailed {
                recording_id: "rec-1".into(),
                reason: "sink_write_failed".into(),
            },
            RvoipCoreCrossCrateEvent::TranscriptionFailed {
                transcription_id: "trn-1".into(),
                reason: "push_failed".into(),
            },
            RvoipCoreCrossCrateEvent::VconFailed {
                session_id: "session-1".into(),
                reason: "store_failed".into(),
            },
            RvoipCoreCrossCrateEvent::PeerHandoffCommitted {
                previous_bridge_id: "bridge-0".into(),
                bridge_id: "bridge-1".into(),
                retained: "conn-r".into(),
                source: "conn-s".into(),
                target: "conn-t".into(),
            },
            RvoipCoreCrossCrateEvent::PeerHandoffStarted {
                previous_bridge_id: "bridge-0".into(),
                retained: "conn-r".into(),
                source: "conn-s".into(),
                target: "conn-t".into(),
            },
            RvoipCoreCrossCrateEvent::PeerHandoffFailed {
                previous_bridge_id: "bridge-0".into(),
                target: "conn-t".into(),
                reason: "timed_out".into(),
            },
            RvoipCoreCrossCrateEvent::AiTeardownFailed {
                attachment_id: "ai-1".into(),
                reason: "timed_out".into(),
            },
            RvoipCoreCrossCrateEvent::RecordingVconLinked {
                recording_id: "rec-1".into(),
                session_id: "session-1".into(),
                connection_ids: vec!["conn-1".into()],
                handle_url: "memory:vcon/1".into(),
                content_hash: "hash".into(),
                vcon_uuid: "vcon-1".into(),
            },
            RvoipCoreCrossCrateEvent::RecordingParticipantProvenance {
                recording_id: "rec-1".into(),
                session_id: "session-1".into(),
                handle_url: "memory:vcon/1".into(),
                content_hash: "hash".into(),
                participant_id: "part-1".into(),
                connection_id: "conn-1".into(),
                started_at: "2026-12-12T00:00:00+00:00".into(),
                ended_at: None,
            },
            RvoipCoreCrossCrateEvent::ParticipantRoleChanged {
                conversation_id: "conv-1".into(),
                session_id: Some("session-1".into()),
                participant_id: "part-1".into(),
                from: "Agent".into(),
                to: "Observer".into(),
            },
            RvoipCoreCrossCrateEvent::SessionGraceStarted {
                session_id: "session-grace".into(),
            },
            RvoipCoreCrossCrateEvent::SessionGraceRejoined {
                session_id: "session-grace".into(),
                connection_id: "conn-rejoin".into(),
            },
            RvoipCoreCrossCrateEvent::SessionGraceExpired {
                session_id: "session-grace".into(),
            },
        ];

        for inner in events {
            let expected_type = inner.event_type();
            assert!(RvoipCoreCrossCrateEvent::ALL_EVENT_TYPES.contains(&expected_type));
            let encoded = serde_json::to_string(&RvoipCrossCrateEvent::Core(inner))
                .expect("serialize core projection");
            let decoded: RvoipCrossCrateEvent =
                serde_json::from_str(&encoded).expect("deserialize core projection");
            assert_eq!(CrossCrateEvent::event_type(&decoded), expected_type);
        }

        let unique: std::collections::HashSet<_> = RvoipCoreCrossCrateEvent::ALL_EVENT_TYPES
            .iter()
            .copied()
            .collect();
        assert_eq!(
            unique.len(),
            RvoipCoreCrossCrateEvent::ALL_EVENT_TYPES.len()
        );
    }

    #[test]
    fn unknown_future_core_variant_fails_closed_instead_of_being_retyped() {
        let encoded = r#"{"Core":{"FutureSecurityDecision":{"allowed":true}}}"#;
        let error = serde_json::from_str::<RvoipCrossCrateEvent>(encoded)
            .expect_err("an unknown semantic event must not fall back to a known variant");
        assert!(error.to_string().contains("unknown variant"));
    }

    #[test]
    fn auth_required_debug_is_metadata_only_while_wire_payload_is_unchanged() {
        const CHALLENGE_SECRET: &str = "debug-challenge-secret-canary";
        const REALM_SECRET: &str = "debug-realm-secret-canary";
        const METHOD_SECRET: &str = "X-DEBUG-METHOD-SECRET-CANARY";
        const TRANSACTION_SECRET: &str = "z9hG4bK-debug-transaction-secret-canary";
        const URI_SECRET: &str = "sip:debug-uri-secret-canary@example.invalid";
        let challenge = format!("Digest realm=\"{REALM_SECRET}\", nonce=\"{CHALLENGE_SECRET}\"");
        let event = DialogToSessionEvent::AuthRequired {
            session_id: "session-1".to_string(),
            transaction_id: TRANSACTION_SECRET.to_string(),
            request_uri: URI_SECRET.to_string(),
            status_code: 401,
            challenge: challenge.clone(),
            realm: Some(REALM_SECRET.to_string()),
            method: METHOD_SECRET.to_string(),
            outbound_transport: None,
        };

        for rendered in [
            format!("{event:?}"),
            format!("{:?}", RvoipCrossCrateEvent::DialogToSession(event.clone())),
        ] {
            assert!(rendered.contains("AuthRequired"));
            assert!(rendered.contains(&format!("challenge_bytes: {}", challenge.len())));
            assert!(rendered.contains(&format!("realm_bytes: {}", REALM_SECRET.len())));
            assert!(rendered.contains("method: \"extension\""));
            for secret in [
                CHALLENGE_SECRET,
                REALM_SECRET,
                METHOD_SECRET,
                TRANSACTION_SECRET,
                URI_SECRET,
            ] {
                assert!(
                    !rendered.contains(secret),
                    "debug leaked {secret}: {rendered}"
                );
            }
        }

        let wire = serde_json::to_string(&event).expect("serialize AuthRequired");
        assert!(wire.contains(CHALLENGE_SECRET));
        assert!(wire.contains(REALM_SECRET));
        assert!(wire.contains(METHOD_SECRET));
        assert!(wire.contains(TRANSACTION_SECRET));
        assert!(wire.contains(URI_SECRET));
    }

    #[test]
    fn outbound_request_completed_debug_redacts_transaction_identity() {
        const TRANSACTION_SECRET: &str = "z9hG4bK-terminal-secret-canary";
        const METHOD_SECRET: &str = "X-TERMINAL-METHOD-SECRET-CANARY";
        let event = DialogToSessionEvent::OutboundRequestCompleted {
            session_id: "session-1".to_string(),
            transaction_id: TRANSACTION_SECRET.to_string(),
            method: METHOD_SECRET.to_string(),
            outcome: OutboundRequestOutcome::FinalResponse { status_code: 486 },
            response_sdp: None,
        };

        let rendered = format!("{event:?}");
        assert!(rendered.contains("OutboundRequestCompleted"));
        assert!(rendered.contains("FinalResponse"));
        assert!(!rendered.contains(TRANSACTION_SECRET));
        assert!(!rendered.contains(METHOD_SECRET));
    }

    #[test]
    fn cross_crate_debug_redacts_typed_session_to_dialog_payloads() {
        let mapping =
            RvoipCrossCrateEvent::SessionToDialog(SessionToDialogEvent::StoreDialogMapping {
                session_id: "legacy-session".to_string(),
                dialog_id: "legacy-dialog".to_string(),
            });
        let mapping_debug = format!("{mapping:?}");
        assert_eq!(
            mapping_debug,
            "SessionToDialog(StoreDialogMapping { session_bytes: 14, dialog_bytes: 13 })"
        );
        assert!(!mapping_debug.contains("legacy-session"));
        assert!(!mapping_debug.contains("legacy-dialog"));

        let refer = RvoipCrossCrateEvent::SessionToDialog(SessionToDialogEvent::ReferResponse {
            transaction_id: "legacy-transaction".to_string(),
            accept: true,
            status_code: 202,
            reason: "Accepted".to_string(),
        });
        let refer_debug = format!("{refer:?}");
        assert_eq!(
            refer_debug,
            "SessionToDialog(ReferResponse { transaction_bytes: 18, accept: true, status_code: 202, reason_bytes: 8 })"
        );
        assert!(!refer_debug.contains("legacy-transaction"));
        assert!(!refer_debug.contains("Accepted"));
    }

    #[test]
    fn signaling_cross_crate_debug_is_metadata_only_while_serde_is_unchanged() {
        const SECRET: &str = "cross-crate-signaling-secret-canary";
        const SECRET_BYTES: &[u8] = b"cross-crate-signaling-secret-canary";

        let inner_session = SessionToDialogEvent::InitiateCall {
            session_id: SECRET.into(),
            from: SECRET.into(),
            to: SECRET.into(),
            sdp_offer: Some(SECRET.into()),
            headers: HashMap::from([("Authorization".into(), SECRET.into())]),
        };
        let direct_session = format!("{inner_session:?}");
        let session = RvoipCrossCrateEvent::SessionToDialog(inner_session);

        let inner_dialog = DialogToSessionEvent::IncomingCall {
            session_id: SECRET.into(),
            call_id: SECRET.into(),
            from: SECRET.into(),
            to: SECRET.into(),
            sdp_offer: Some(SECRET.into()),
            headers: HashMap::from([("Authorization".into(), SECRET.into())]),
            transaction_id: SECRET.into(),
            source_addr: SECRET.into(),
            raw_request: Some(Bytes::from_static(SECRET_BYTES)),
            transport: None,
            identity_verification: None,
        };
        let direct_dialog = format!("{inner_dialog:?}");
        let dialog = RvoipCrossCrateEvent::DialogToSession(inner_dialog);

        let inner_media = SessionToMediaEvent::UpdateMediaStream {
            session_id: SECRET.into(),
            local_sdp: Some(SECRET.into()),
            remote_sdp: Some(SECRET.into()),
        };
        let direct_media = format!("{inner_media:?}");
        let media = RvoipCrossCrateEvent::SessionToMedia(inner_media);

        let inner_outbound = DialogToTransportEvent::SendSipMessage {
            destination: SECRET.into(),
            method: SECRET.into(),
            headers: HashMap::from([("Authorization".into(), SECRET.into())]),
            body: Some(SECRET.into()),
            transaction_id: Some(SECRET.into()),
        };
        let direct_outbound = format!("{inner_outbound:?}");
        let outbound = RvoipCrossCrateEvent::DialogToTransport(inner_outbound);

        let inner_inbound = TransportToDialogEvent::SipResponseReceived {
            transaction_id: SECRET.into(),
            status_code: 401,
            reason_phrase: SECRET.into(),
            headers: HashMap::from([("WWW-Authenticate".into(), SECRET.into())]),
            body: Some(SECRET.into()),
        };
        let direct_inbound = format!("{inner_inbound:?}");
        let inbound = RvoipCrossCrateEvent::TransportToDialog(inner_inbound);

        let inner_trace = SipTraceEvent {
            owner_id: SECRET.into(),
            direction: SipTraceDirection::Inbound,
            transport: SECRET.into(),
            local_addr: SECRET.into(),
            remote_addr: SECRET.into(),
            timestamp_unix_millis: 1,
            start_line: SECRET.into(),
            sip_call_id: Some(SECRET.into()),
            session_id: Some(SECRET.into()),
            raw_message: SECRET.into(),
            original_len: SECRET.len(),
            truncated: false,
            redacted: false,
        };
        let direct_trace = format!("{inner_trace:?}");
        let trace = RvoipCrossCrateEvent::TransportToSession(inner_trace);

        for rendered in [
            direct_session,
            direct_dialog,
            direct_media,
            direct_outbound,
            direct_inbound,
            direct_trace,
            format!("{session:?}"),
            format!("{dialog:?}"),
            format!("{media:?}"),
            format!("{outbound:?}"),
            format!("{inbound:?}"),
            format!("{trace:?}"),
        ] {
            assert!(
                !rendered.contains(SECRET),
                "debug leaked secret: {rendered}"
            );
        }

        for event in [session, dialog, media, outbound, inbound, trace] {
            let wire = serde_json::to_string(&event).expect("serialize cross-crate event");
            assert!(wire.contains(SECRET));
        }
    }

    #[test]
    fn media_and_orchestration_debug_is_metadata_only() {
        const SECRET: &str = "cross-crate-media-secret-canary";

        let events = [
            RvoipCrossCrateEvent::MediaToSession(MediaToSessionEvent::MediaError {
                session_id: SECRET.to_string(),
                error: SECRET.to_string(),
                error_code: Some(7),
            }),
            RvoipCrossCrateEvent::MediaToRtp(MediaToRtpEvent::SendRtpPacket {
                session_id: SECRET.to_string(),
                payload: SECRET.as_bytes().to_vec(),
                timestamp: 8,
                sequence_number: 9,
            }),
            RvoipCrossCrateEvent::RtpToMedia(RtpToMediaEvent::RtpError {
                session_id: SECRET.to_string(),
                error: SECRET.to_string(),
            }),
            RvoipCrossCrateEvent::Orchestration(OrchestrationCrossCrateEvent::VoiceAiTranscript {
                call_id: SECRET.to_string(),
                agent_id: SECRET.to_string(),
                text: SECRET.to_string(),
                is_final: true,
            }),
            RvoipCrossCrateEvent::Core(RvoipCoreCrossCrateEvent::TranscriptTurn {
                stream_id: SECRET.to_string(),
                speaker: Some(SECRET.to_string()),
                text: SECRET.to_string(),
                confidence: 0.5,
                is_final: true,
                assigned_provider: Some(SECRET.to_string()),
            }),
        ];

        for event in events {
            let rendered = format!("{event:?}");
            assert!(!rendered.contains(SECRET), "event debug leaked: {rendered}");
        }
        for rendered in [
            format!("{:?}", TerminationReason::Error(SECRET.to_string())),
            format!("{:?}", RegistrationStatus::Failed(SECRET.to_string())),
        ] {
            assert!(
                !rendered.contains(SECRET),
                "support debug leaked: {rendered}"
            );
        }
    }

    #[test]
    fn cross_crate_event_source_keeps_sensitive_containers_on_manual_debug() {
        let source = include_str!("cross_crate.rs");
        for declaration in [
            "pub struct SipTraceEvent",
            "pub enum SessionToDialogEvent",
            "pub enum DialogToSessionEvent",
            "pub enum SessionToMediaEvent",
            "pub enum DialogToTransportEvent",
            "pub enum TransportToDialogEvent",
            "pub enum MediaToSessionEvent",
            "pub enum MediaToRtpEvent",
            "pub enum RtpToMediaEvent",
            "pub enum OrchestrationCrossCrateEvent",
            "pub enum RvoipCoreCrossCrateEvent",
        ] {
            let declaration_offset = source
                .find(declaration)
                .unwrap_or_else(|| panic!("missing declaration {declaration}"));
            let prefix = &source[..declaration_offset];
            let derive_offset = prefix
                .rfind("#[derive(")
                .unwrap_or_else(|| panic!("missing derive for {declaration}"));
            let derive = &prefix[derive_offset..];
            assert!(
                !derive.contains("Debug"),
                "{declaration} regained derived Debug"
            );
        }
    }

    #[test]
    fn sip_trace_redacts_authorization_headers() {
        let raw = concat!(
            "INVITE sip:bob@example.com SIP/2.0\r\n",
            "Via: SIP/2.0/UDP 127.0.0.1:5060\r\n",
            "Authorization: Digest username=\"alice\", response=\"secret\"\r\n",
            "Proxy-Authorization: Digest username=\"alice\", response=\"proxy-secret\"\r\n",
            "Call-ID: call-1\r\n",
            "\r\n",
            "body"
        );

        let redacted = redact_sip_message(raw);

        assert!(redacted.contains("Authorization: <redacted>"));
        assert!(redacted.contains("Proxy-Authorization: <redacted>"));
        assert!(redacted.contains("Via: <redacted>"));
        assert!(redacted.contains(SIP_TRACE_REDACTED_BODY));
        assert!(redacted.contains(&format!("INVITE {SIP_TRACE_REDACTED_REQUEST_URI} SIP/2.0")));
        assert!(!redacted.contains("sip:bob@example.com"));
        assert!(!redacted.contains("\nbody"));
        assert!(!redacted.contains("secret"));
        assert!(!redacted.contains("proxy-secret"));
    }

    #[test]
    fn sip_trace_redacts_identity_token_and_sdp_secrets() {
        let raw = concat!(
            "INVITE sip:bob@example.com SIP/2.0\r\n",
            "Identity: eyJhbGciOiJFUzI1NiJ9.payload.signature;info=<https://cert.example>\r\n",
            "P-Asserted-Identity: <sip:+15551234567@example.com>\r\n",
            "X-Customer-Token: tenant-token-123\r\n",
            "Cookie: sid=super-secret-cookie\r\n",
            "Content-Type: application/sdp\r\n",
            "Content-Length: 160\r\n",
            "\r\n",
            "v=0\r\n",
            "a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:keying-material\r\n",
            "a=ice-pwd:ice-password-secret\r\n",
            "a=rtpmap:0 PCMU/8000\r\n",
        );

        let redacted = redact_sip_message(raw);

        assert!(redacted.contains("Identity: <redacted>"));
        assert!(redacted.contains("P-Asserted-Identity: <redacted>"));
        assert!(redacted.contains("X-Customer-Token: <redacted>"));
        assert!(redacted.contains("Cookie: <redacted>"));
        assert!(redacted.ends_with(SIP_TRACE_REDACTED_BODY));
        assert!(!redacted.contains("a=crypto"));
        assert!(!redacted.contains("a=ice-pwd"));
        assert!(!redacted.contains("a=rtpmap"));
        assert!(!redacted.contains("tenant-token-123"));
        assert!(!redacted.contains("super-secret-cookie"));
        assert!(!redacted.contains("keying-material"));
        assert!(!redacted.contains("ice-password-secret"));
    }

    #[test]
    fn sip_trace_format_respects_no_redact_and_no_body() {
        let raw = concat!(
            "REGISTER sip:example.com SIP/2.0\r\n",
            "Authorization: Digest response=\"secret\"\r\n",
            "\r\n",
            "private body"
        );
        let config = SipTraceConfig {
            enabled: true,
            capacity: 4,
            redact_sensitive_headers: false,
            include_body: false,
        };

        let (message, truncated) = format_sip_trace_message(raw, &config);

        assert!(!truncated);
        assert!(message.contains("Authorization: Digest response=\"secret\""));
        assert!(!message.contains("private body"));
    }

    #[test]
    fn safe_trace_format_redacts_target_folds_application_headers_and_body() {
        let raw = concat!(
            "MESSAGE sip:uri-user:uri-password@example.test;uri-param=param-secret?X-Token=query-secret SIP/2.0\r\n",
            "Authorization: Digest first-auth-secret\r\n",
            "\tsecond-auth-secret\r\n",
            "X-Bridgefu-Context: application-secret\r\n",
            " application-fold-secret\r\n",
            "Call-ID: operational-call-id\r\n",
            "Supported: timer,\r\n",
            "\tpath\r\n",
            "Content-Type: application/json\r\n",
            "\r\n",
            "{\"token\":\"body-secret\"}",
        );

        let (message, truncated) = format_sip_trace_message(raw, &SipTraceConfig::enabled());

        assert!(!truncated);
        assert!(message.starts_with(&format!(
            "MESSAGE {SIP_TRACE_REDACTED_REQUEST_URI} SIP/2.0\n"
        )));
        assert!(message.contains("Authorization: <redacted>\n\t<redacted>"));
        assert!(message.contains("X-Bridgefu-Context: <redacted>\n <redacted>"));
        assert!(message.contains("Call-ID: operational-call-id"));
        assert!(message.contains("Supported: timer,\n\tpath"));
        assert!(message.ends_with(SIP_TRACE_REDACTED_BODY));
        for secret in [
            "uri-user",
            "uri-password",
            "param-secret",
            "query-secret",
            "first-auth-secret",
            "second-auth-secret",
            "application-secret",
            "application-fold-secret",
            "body-secret",
        ] {
            assert!(!message.contains(secret), "trace secret leaked: {secret}");
        }
        assert_eq!(
            redact_sip_trace_start_line("SIP/2.0 486 Busy Here"),
            format!("SIP/2.0 486 {SIP_TRACE_REDACTED_RESPONSE_REASON}")
        );
        assert_eq!(
            redact_sip_trace_start_line("malformed secret start line"),
            "<redacted start line>"
        );
        assert_eq!(
            redact_sip_trace_start_line("SIP/2.0 200 OK\r\nAuthorization: injected-secret"),
            "<redacted start line>"
        );
        let bare_cr = redact_sip_message(
            "SIP/2.0 200 OK\rAuthorization: bare-cr-secret\r\rprivate-body-secret",
        );
        assert!(!bare_cr.contains("bare-cr-secret"));
        assert!(!bare_cr.contains("private-body-secret"));
    }

    #[test]
    fn safe_trace_redacts_response_reasons_and_rejects_malformed_start_lines() {
        let safe_response =
            redact_sip_trace_start_line("SIP/2.0 503 upstream-account-secret must not be logged");
        assert_eq!(
            safe_response,
            format!("SIP/2.0 503 {SIP_TRACE_REDACTED_RESPONSE_REASON}")
        );
        assert!(!safe_response.contains("upstream-account-secret"));

        let extension = redact_sip_trace_start_line(
            "ACCOUNT_TOKEN_SECRET sip:user:password@example.test SIP/2.0",
        );
        assert_eq!(
            extension,
            format!("extension {SIP_TRACE_REDACTED_REQUEST_URI} SIP/2.0")
        );
        assert!(!extension.contains("ACCOUNT_TOKEN_SECRET"));

        for malformed in [
            "SIP/2.0",
            "SIP/2.0 503",
            "SIP/2.0 not-a-status response-secret",
            "SIP/2.0 99 response-secret",
            "SIP/2.0 700 response-secret",
            "INVITE  sip:bob@example.test SIP/2.0",
            "INVITE sip:bob@example.test SIP/3.0",
            "INVITE sip:bob@example.test SIP/2.0 extra-secret",
        ] {
            assert_eq!(
                redact_sip_trace_start_line(malformed),
                "<redacted start line>",
                "malformed line escaped safe rendering: {malformed}"
            );
        }

        let raw = concat!(
            "SIP/2.0 486 private-response-reason\r\n",
            "Call-ID: response-call\r\n",
            "\r\n",
        );
        let (rendered, truncated) = format_sip_trace_message(raw, &SipTraceConfig::enabled());
        assert!(!truncated);
        assert!(rendered.starts_with(&format!(
            "SIP/2.0 486 {SIP_TRACE_REDACTED_RESPONSE_REASON}\n"
        )));
        assert!(!rendered.contains("private-response-reason"));
    }

    #[test]
    fn safe_static_trace_redacts_orphan_fold_before_any_header() {
        let raw = concat!(
            "SIP/2.0 503 private-response-reason\r\n",
            "\torphan-fold-secret\r\n",
            "Call-ID: response-call\r\n",
            "\r\n",
        );

        let (rendered, truncated) = format_sip_trace_message(raw, &SipTraceConfig::enabled());

        assert!(!truncated);
        assert!(rendered.contains("\n\t<redacted>\nCall-ID: response-call\n"));
        assert!(!rendered.contains("private-response-reason"));
        assert!(!rendered.contains("orphan-fold-secret"));
    }

    #[test]
    fn verbatim_trace_requires_explicit_development_override() {
        let raw = concat!(
            "MESSAGE sip:visible-user@example.test;token=visible-param SIP/2.0\r\n",
            "X-Context: visible-header\r\n",
            "Content-Type: text/plain\r\n",
            "\r\n",
            "visible-body",
        );
        let config = SipTraceConfig::enabled().verbatim_for_development();

        let (message, truncated) = format_sip_trace_message(raw, &config);

        assert!(!truncated);
        assert!(message.contains("sip:visible-user@example.test;token=visible-param"));
        assert!(message.contains("X-Context: visible-header"));
        assert!(message.contains("visible-body"));
        assert_eq!(
            format_sip_trace_start_line("MESSAGE sip:visible-user@example.test SIP/2.0", &config,),
            "MESSAGE sip:visible-user@example.test SIP/2.0"
        );
    }
}
