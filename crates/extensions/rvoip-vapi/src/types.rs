//! Public call configuration and control-message types.

use std::fmt;

use rvoip_core::{CapabilityDescriptor, CodecInfo};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::error::{Result, VapiError};

/// A provider call already created and verified by the host's durable startup
/// coordinator. This is a transport handoff, not permission to create a call.
/// Never construct it from public request/model arguments. The host must match
/// the call, organization, assistant and transport to its protected receipt.
#[derive(Clone)]
pub struct VapiExistingCall {
    pub(crate) options: VapiCallOptions,
    pub(crate) call_id: String,
    pub(crate) websocket_url: url::Url,
    pub(crate) api_key: Option<crate::VapiApiKey>,
}

impl VapiExistingCall {
    pub fn new(options: VapiCallOptions, call_id: String, websocket_url: url::Url) -> Result<Self> {
        options.validate()?;
        if call_id.trim().is_empty()
            || call_id.len() > 512
            || call_id.chars().any(char::is_control)
            || !websocket_url.username().is_empty()
            || websocket_url.password().is_some()
            || websocket_url.fragment().is_some()
            || !matches!(websocket_url.scheme(), "wss" | "ws")
        {
            return Err(VapiError::InvalidConfiguration(
                "invalid existing-call transport",
            ));
        }
        Ok(Self {
            options,
            call_id,
            websocket_url,
            api_key: None,
        })
    }

    /// Bind this handoff to its tenant's WebSocket credential. It never becomes
    /// the adapter's default key and is redacted and zeroized with the route.
    pub fn with_api_key(mut self, key: crate::VapiApiKey) -> Self {
        self.api_key = Some(key);
        self
    }
}

impl fmt::Debug for VapiExistingCall {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("VapiExistingCall([redacted])")
    }
}

/// Raw audio format on the Vapi WebSocket.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum VapiAudioFormat {
    #[default]
    MuLaw8Khz,
    PcmS16Le16Khz,
}

impl VapiAudioFormat {
    pub const fn frame_bytes(self) -> usize {
        match self {
            Self::MuLaw8Khz => 160,
            Self::PcmS16Le16Khz => 640,
        }
    }

    /// Duration of one frame in milliseconds. Both formats are 20 ms; this
    /// exists so health figures can be expressed as delay rather than counts.
    pub const fn frame_ms(self) -> u32 {
        20
    }

    pub const fn timestamp_increment(self) -> u32 {
        match self {
            Self::MuLaw8Khz => 160,
            Self::PcmS16Le16Khz => 320,
        }
    }

    pub(crate) const fn payload_type(self) -> u8 {
        match self {
            Self::MuLaw8Khz => 0,
            Self::PcmS16Le16Khz => 120,
        }
    }

    pub fn codec(self) -> CodecInfo {
        match self {
            // Both advertise what this transport can carry rather than
            // reporting a negotiation, so neither names a payload type.
            // Both are static names that `codec_to_pt` already resolves.
            Self::MuLaw8Khz => CodecInfo {
                name: "PCMU".into(),
                clock_rate_hz: 8_000,
                channels: 1,
                fmtp: None,
                payload_type: None,
            },
            Self::PcmS16Le16Khz => CodecInfo {
                name: "pcm_s16le".into(),
                clock_rate_hz: 16_000,
                channels: 1,
                fmtp: None,
                payload_type: None,
            },
        }
    }

    pub fn capabilities(self) -> CapabilityDescriptor {
        CapabilityDescriptor {
            audio_codecs: vec![self.codec()],
            max_streams_per_connection: 1,
            ..CapabilityDescriptor::default()
        }
    }

    pub(crate) const fn wire_format(self) -> &'static str {
        match self {
            Self::MuLaw8Khz => "mulaw",
            Self::PcmS16Le16Khz => "pcm_s16le",
        }
    }

    pub(crate) const fn sample_rate(self) -> u32 {
        match self {
            Self::MuLaw8Khz => 8_000,
            Self::PcmS16Le16Khz => 16_000,
        }
    }
}

/// Select a saved Vapi assistant or supply a transient assistant definition.
#[derive(Clone)]
pub enum VapiAssistant {
    Saved {
        id: String,
        overrides: Option<Value>,
    },
    Transient {
        definition: Value,
    },
}

impl VapiAssistant {
    pub fn saved(id: impl Into<String>) -> Self {
        Self::Saved {
            id: id.into(),
            overrides: None,
        }
    }

    pub fn saved_with_overrides(id: impl Into<String>, overrides: Value) -> Self {
        Self::Saved {
            id: id.into(),
            overrides: Some(overrides),
        }
    }

    pub fn transient(definition: Value) -> Self {
        Self::Transient { definition }
    }

    fn validate(&self) -> Result<()> {
        match self {
            Self::Saved { id, overrides } => {
                if id.trim().is_empty() || id.chars().any(char::is_control) {
                    return Err(VapiError::InvalidCallOptions("the assistant ID is invalid"));
                }
                if overrides.as_ref().is_some_and(|value| !value.is_object()) {
                    return Err(VapiError::InvalidCallOptions(
                        "assistant overrides must be a JSON object",
                    ));
                }
            }
            Self::Transient { definition } if !definition.is_object() => {
                return Err(VapiError::InvalidCallOptions(
                    "the transient assistant must be a JSON object",
                ));
            }
            Self::Transient { .. } => {}
        }
        Ok(())
    }

    pub(crate) fn add_to_payload(&self, payload: &mut Map<String, Value>) {
        match self {
            Self::Saved { id, overrides } => {
                payload.insert("assistantId".into(), Value::String(id.clone()));
                if let Some(overrides) = overrides {
                    payload.insert("assistantOverrides".into(), overrides.clone());
                }
            }
            Self::Transient { definition } => {
                payload.insert("assistant".into(), definition.clone());
            }
        }
    }
}

impl fmt::Debug for VapiAssistant {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Saved { overrides, .. } if overrides.is_some() => {
                "Saved { id: [redacted], overrides: present }"
            }
            Self::Saved { .. } => "Saved { id: [redacted], overrides: absent }",
            Self::Transient { .. } => "Transient { definition: [redacted] }",
        })
    }
}

/// What the high-level attachment supervisor does when Vapi terminates first.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum VapiPeerFailurePolicy {
    #[default]
    EndCaller,
    LeaveCallerConnected,
}

/// How the adapter moves audio between the Vapi socket and rvoip media.
///
/// [`Self::Paced`] is the default and is unchanged: the adapter reframes Vapi
/// audio into 20 ms frames, releases it on a real-time clock through a bounded
/// drop-oldest jitter buffer, and flushes queued audio on caller barge-in. It
/// suits paced RTP legs (SIP, WebRTC).
///
/// [`Self::Ordered`] is for application-protocol gateways that frame replies
/// themselves and need every byte in wire order (Webex BYOVA, for example):
///
/// - each Vapi binary message is forwarded unchanged and immediately, with no
///   20 ms clock, no reframing and no drop-oldest queue; a consumer that does
///   not keep up applies backpressure up to
///   [`VapiConfig::ordered_inbound_buffer_bytes`] and fails the call after
///   [`VapiConfig::ordered_media_stall_timeout`], never discarding audio;
/// - the media stream asks bridges for lossless delivery
///   (`MediaStream::lossless_delivery_stall_timeout`), so the core media graph
///   applies backpressure instead of dropping;
/// - every Vapi event is also published on an exclusive ordered channel
///   ([`crate::VapiAdapter::take_ordered_events`]) stamped with the number of
///   audio bytes forwarded before it, so a consumer can place the event
///   exactly in the audio stream;
/// - caller barge-in does not flush queued audio: the consumer fences stale
///   audio by position instead, which keeps positions exact;
/// - caller audio toward Vapi is written as it arrives, unpaced, and a stalled
///   Vapi socket fails the call rather than dropping caller speech.
///
/// Positions count bytes in the call's [`VapiAudioFormat`]. They line up with
/// what a consumer receives only when the bridge does not transcode, so pair
/// ordered mode with a consumer that uses the same codec (PCMU/8 kHz for
/// Webex).
///
/// [`VapiConfig::ordered_inbound_buffer_bytes`]: crate::VapiConfig::ordered_inbound_buffer_bytes
/// [`VapiConfig::ordered_media_stall_timeout`]: crate::VapiConfig::ordered_media_stall_timeout
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum VapiMediaDelivery {
    #[default]
    Paced,
    Ordered,
}

/// Per-call options carried opaquely through `OriginateRequest`.
#[derive(Clone)]
pub struct VapiCallOptions {
    pub(crate) api_key: Option<crate::VapiApiKey>,
    pub assistant: VapiAssistant,
    pub audio_format: VapiAudioFormat,
    pub name: Option<String>,
    pub metadata: Option<Value>,
    pub peer_failure_policy: VapiPeerFailurePolicy,
    /// Paced RTP-style delivery (the default) or ordered, unpaced delivery.
    pub media_delivery: VapiMediaDelivery,
    pub(crate) operation_key: Option<VapiOperationKey>,
    pub(crate) ai_activity_events: bool,
}

impl VapiCallOptions {
    pub fn new(assistant: VapiAssistant) -> Self {
        Self {
            assistant,
            api_key: None,
            audio_format: VapiAudioFormat::default(),
            name: None,
            metadata: None,
            peer_failure_policy: VapiPeerFailurePolicy::default(),
            media_delivery: VapiMediaDelivery::default(),
            operation_key: None,
            ai_activity_events: false,
        }
    }

    /// Publish this call's speech, transcript and tool-call messages as core
    /// AI activity events (`Event::AiSpeechStarted`, `AiSpeechStopped`,
    /// `AiTranscript`, `AiToolIntent`) when it is attached as an agent with
    /// [`crate::VapiAdapter::attach_agent`] or its variants. Off by default: a call that does
    /// not ask costs nothing extra. Transcript text and tool arguments are
    /// carried only when [`rvoip_core::Orchestrator::set_ai_activity_content`]
    /// is also on.
    pub fn with_ai_activity_events(mut self, enabled: bool) -> Self {
        self.ai_activity_events = enabled;
        self
    }

    /// Whether this call publishes AI activity events; see
    /// [`Self::with_ai_activity_events`].
    pub fn ai_activity_events(&self) -> bool {
        self.ai_activity_events
    }

    /// Ask for idempotent call creation under a caller-chosen operation key.
    ///
    /// Vapi's `POST /call` has no idempotency mechanism, so creating a call
    /// with a key set fails with [`VapiError::IdempotencyUnsupported`]
    /// before any request is sent. Nothing is created or billed, and the
    /// caller learns up front that a retry after a lost response could
    /// create a second call. Recover such calls by their provider reference
    /// instead: [`crate::VapiAgentCall::external_reference`],
    /// [`crate::VapiAdapter::get_call`] and
    /// [`crate::VapiAdapter::attach_existing_agent`].
    ///
    /// The key is ignored by `attach_existing_agent`, which never creates a
    /// call.
    pub fn with_operation_key(mut self, key: VapiOperationKey) -> Self {
        self.operation_key = Some(key);
        self
    }

    /// The operation key, if one was set.
    pub fn operation_key(&self) -> Option<&VapiOperationKey> {
        self.operation_key.as_ref()
    }

    /// Fail before any spend when these options ask for a creation
    /// guarantee Vapi cannot give.
    pub(crate) fn ensure_create_supported(&self) -> Result<()> {
        if self.operation_key.is_some() {
            return Err(VapiError::IdempotencyUnsupported);
        }
        Ok(())
    }

    /// Select [`VapiMediaDelivery::Ordered`] for an application-protocol
    /// gateway. The default stays [`VapiMediaDelivery::Paced`].
    pub fn with_media_delivery(mut self, media_delivery: VapiMediaDelivery) -> Self {
        self.media_delivery = media_delivery;
        self
    }

    /// Supply a credential for this call only; never changes the shared adapter.
    pub fn with_api_key(mut self, key: crate::VapiApiKey) -> Self {
        self.api_key = Some(key);
        self
    }

    pub fn with_audio_format(mut self, audio_format: VapiAudioFormat) -> Self {
        self.audio_format = audio_format;
        self
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    pub fn with_metadata(mut self, metadata: Value) -> Self {
        self.metadata = Some(metadata);
        self
    }

    pub fn with_peer_failure_policy(mut self, policy: VapiPeerFailurePolicy) -> Self {
        self.peer_failure_policy = policy;
        self
    }

    pub fn validate(&self) -> Result<()> {
        self.assistant.validate()?;
        if self.name.as_ref().is_some_and(|name| {
            name.trim().is_empty() || name.len() > 40 || name.chars().any(char::is_control)
        }) {
            return Err(VapiError::InvalidCallOptions("the call name is invalid"));
        }
        if self
            .metadata
            .as_ref()
            .is_some_and(|metadata| !metadata.is_object())
        {
            return Err(VapiError::InvalidCallOptions(
                "call metadata must be a JSON object",
            ));
        }
        Ok(())
    }

    pub(crate) fn create_call_payload(&self) -> Value {
        let mut payload = Map::new();
        self.assistant.add_to_payload(&mut payload);
        payload.insert(
            "transport".into(),
            serde_json::json!({
                "provider": "vapi.websocket",
                "audioFormat": {
                    "format": self.audio_format.wire_format(),
                    "container": "raw",
                    "sampleRate": self.audio_format.sample_rate(),
                }
            }),
        );
        if let Some(name) = &self.name {
            payload.insert("name".into(), Value::String(name.clone()));
        }
        if let Some(metadata) = &self.metadata {
            payload.insert("metadata".into(), metadata.clone());
        }
        Value::Object(payload)
    }
}

impl fmt::Debug for VapiCallOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VapiCallOptions")
            .field("assistant", &self.assistant)
            .field("audio_format", &self.audio_format)
            .field("name_present", &self.name.is_some())
            .field("metadata_present", &self.metadata.is_some())
            .field("peer_failure_policy", &self.peer_failure_policy)
            .field("media_delivery", &self.media_delivery)
            .field("operation_key_present", &self.operation_key.is_some())
            .field("ai_activity_events", &self.ai_activity_events)
            .finish()
    }
}

/// Longest accepted [`VapiOperationKey`], in bytes.
pub const MAX_VAPI_OPERATION_KEY_BYTES: usize = 255;

/// A caller-chosen stable key for one logical call-creation operation.
///
/// Printable ASCII, 1 to [`MAX_VAPI_OPERATION_KEY_BYTES`] bytes. `Debug`
/// never shows the value. See [`VapiCallOptions::with_operation_key`] for
/// how Vapi creation treats it.
#[derive(Clone, Eq, PartialEq, Hash)]
pub struct VapiOperationKey(String);

impl VapiOperationKey {
    pub fn new(key: impl Into<String>) -> Result<Self> {
        let key = key.into();
        if key.is_empty()
            || key.len() > MAX_VAPI_OPERATION_KEY_BYTES
            || !key.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err(VapiError::InvalidCallOptions(
                "the operation key is invalid",
            ));
        }
        Ok(Self(key))
    }

    /// Explicitly reveal the key to its durable owner. Do not log it.
    pub fn expose_value(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for VapiOperationKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("VapiOperationKey([redacted])")
    }
}

/// Provider-side state of a Vapi call, from `GET /call/{id}`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum VapiCallStatus {
    Scheduled,
    Queued,
    Ringing,
    InProgress,
    Forwarding,
    Ended,
    NotFound,
    DeletionFailed,
    /// A status this version does not know.
    Unknown,
}

impl VapiCallStatus {
    pub(crate) fn from_wire(value: &str) -> Self {
        match value {
            "scheduled" => Self::Scheduled,
            "queued" => Self::Queued,
            "ringing" => Self::Ringing,
            "in-progress" => Self::InProgress,
            "forwarding" => Self::Forwarding,
            "ended" => Self::Ended,
            "not-found" => Self::NotFound,
            "deletion-failed" => Self::DeletionFailed,
            _ => Self::Unknown,
        }
    }

    /// Whether the call can no longer carry media or be controlled.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Ended | Self::NotFound | Self::DeletionFailed)
    }
}

/// The most calls [`VapiCallQuery::with_limit`] accepts.
pub const MAX_VAPI_CALL_QUERY_LIMIT: u32 = 1000;

/// Filters for [`crate::VapiAdapter::list_calls`] (`GET /call`).
///
/// A plain query: it lists calls and reports what Vapi says about them. It
/// cannot prove that a listed call is the one a crashed process created, so
/// any reconciliation built on it can only call a match probable.
///
/// The assistant, creation window and limit are sent to Vapi. Vapi's list
/// API has no metadata filter, so [`Self::with_metadata_marker`] is applied
/// here to the page Vapi returns: combine it with a creation window or limit
/// that keeps that page small.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct VapiCallQuery {
    pub(crate) assistant_id: Option<String>,
    pub(crate) created_at_or_after: Option<chrono::DateTime<chrono::Utc>>,
    pub(crate) created_before: Option<chrono::DateTime<chrono::Utc>>,
    pub(crate) limit: Option<u32>,
    pub(crate) metadata_marker: Option<(String, Value)>,
}

impl VapiCallQuery {
    /// A query with no filters: Vapi's default page of recent calls.
    pub fn new() -> Self {
        Self::default()
    }

    /// Only calls of this saved assistant (`assistantId`).
    pub fn with_assistant_id(mut self, assistant_id: impl Into<String>) -> Self {
        self.assistant_id = Some(assistant_id.into());
        self
    }

    /// Only calls created at or after this instant (`createdAtGe`).
    pub fn with_created_at_or_after(mut self, at: chrono::DateTime<chrono::Utc>) -> Self {
        self.created_at_or_after = Some(at);
        self
    }

    /// Only calls created before this instant (`createdAtLt`).
    pub fn with_created_before(mut self, at: chrono::DateTime<chrono::Utc>) -> Self {
        self.created_before = Some(at);
        self
    }

    /// At most this many calls (`limit`), from 1 to
    /// [`MAX_VAPI_CALL_QUERY_LIMIT`]. Vapi's default is 100.
    pub fn with_limit(mut self, limit: u32) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Keep only calls whose top-level `metadata[key]` equals `value`, such
    /// as a marker set with [`VapiCallOptions::with_metadata`]. Applied to the
    /// page Vapi returns, not sent to Vapi.
    pub fn with_metadata_marker(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.metadata_marker = Some((key.into(), value.into()));
        self
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if self
            .assistant_id
            .as_deref()
            .is_some_and(|id| id.trim().is_empty() || id.chars().any(char::is_control))
        {
            return Err(VapiError::InvalidCallOptions(
                "the assistant ID filter is empty or has control characters",
            ));
        }
        if self
            .limit
            .is_some_and(|limit| limit == 0 || limit > MAX_VAPI_CALL_QUERY_LIMIT)
        {
            return Err(VapiError::InvalidCallOptions(
                "the call query limit is out of range",
            ));
        }
        if let (Some(start), Some(end)) = (self.created_at_or_after, self.created_before) {
            if start >= end {
                return Err(VapiError::InvalidCallOptions(
                    "the creation window is empty",
                ));
            }
        }
        if self
            .metadata_marker
            .as_ref()
            .is_some_and(|(key, _)| key.is_empty())
        {
            return Err(VapiError::InvalidCallOptions(
                "the metadata marker key is empty",
            ));
        }
        Ok(())
    }

    pub(crate) fn matches_metadata(&self, metadata: Option<&Value>) -> bool {
        match &self.metadata_marker {
            None => true,
            Some((key, value)) => metadata.and_then(|m| m.get(key)) == Some(value),
        }
    }
}

impl fmt::Debug for VapiCallQuery {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VapiCallQuery")
            .field("assistant_id_present", &self.assistant_id.is_some())
            .field("created_at_or_after", &self.created_at_or_after)
            .field("created_before", &self.created_before)
            .field("limit", &self.limit)
            .field("metadata_marker_present", &self.metadata_marker.is_some())
            .finish()
    }
}

/// A Vapi call looked up by its provider reference.
///
/// `Debug` shows only the status and which endpoints are present; the call
/// ID, WebSocket URL and control URL are never formatted.
#[derive(Clone)]
pub struct VapiCallInfo {
    pub(crate) reference: rvoip_core::adapter::ExternalConnectionReference,
    pub(crate) status: VapiCallStatus,
    pub(crate) ended_reason: Option<String>,
    pub(crate) websocket_url: Option<url::Url>,
    pub(crate) control_url: Option<url::Url>,
    pub(crate) created_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl VapiCallInfo {
    /// When Vapi created the call (`createdAt`), when it reported one.
    pub fn created_at(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        self.created_at
    }

    /// The redacted provider reference of this call.
    pub fn reference(&self) -> &rvoip_core::adapter::ExternalConnectionReference {
        &self.reference
    }

    pub fn status(&self) -> VapiCallStatus {
        self.status
    }

    /// Vapi's `endedReason`, when the call has ended. It is a provider
    /// enumeration value such as `customer-ended-call`.
    pub fn ended_reason(&self) -> Option<&str> {
        self.ended_reason.as_deref()
    }

    /// Whether Vapi reported a WebSocket transport URL for this call.
    pub fn has_websocket_transport(&self) -> bool {
        self.websocket_url.is_some()
    }

    /// Whether Vapi issued a live control URL for this call.
    pub fn has_control(&self) -> bool {
        self.control_url.is_some()
    }

    /// Build a [`VapiExistingCall`] from this lookup so a recovered call can
    /// be re-attached with [`crate::VapiAdapter::attach_existing_agent`]
    /// without another create request.
    ///
    /// Fails when the call has ended or has no WebSocket transport.
    pub fn existing_call(&self, options: VapiCallOptions) -> Result<VapiExistingCall> {
        if self.status.is_terminal() {
            return Err(VapiError::NotActive);
        }
        let websocket_url = self
            .websocket_url
            .clone()
            .ok_or(VapiError::InvalidResponse(
                "the call has no WebSocket transport",
            ))?;
        VapiExistingCall::new(
            options,
            self.reference.expose_secret().to_owned(),
            websocket_url,
        )
    }
}

impl fmt::Debug for VapiCallInfo {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VapiCallInfo")
            .field("reference", &self.reference)
            .field("status", &self.status)
            .field("ended_reason_present", &self.ended_reason.is_some())
            .field("websocket_transport", &self.websocket_url.is_some())
            .field("control", &self.control_url.is_some())
            .field("created_at", &self.created_at)
            .finish()
    }
}

/// Result of asking Vapi to end an existing call.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum VapiTerminateOutcome {
    /// Vapi accepted the `end-call` control command. Ending is asynchronous;
    /// confirm with [`crate::VapiAdapter::get_call`] if needed.
    EndRequested,
    /// The call had already ended; nothing was sent.
    AlreadyEnded,
}

#[derive(Clone, Serialize)]
#[serde(tag = "type")]
pub(crate) enum VapiCommand {
    #[serde(rename = "say")]
    Say {
        content: String,
        #[serde(rename = "endCallAfterSpoken")]
        end_call_after_spoken: bool,
        #[serde(rename = "interruptAssistantEnabled")]
        interrupt_assistant_enabled: bool,
    },
    #[serde(rename = "add-message")]
    AddMessage {
        message: AddedMessage,
        #[serde(rename = "triggerResponseEnabled")]
        trigger_response_enabled: bool,
    },
    #[serde(rename = "control")]
    Control { control: &'static str },
}

#[derive(Clone, Serialize)]
pub(crate) struct AddedMessage {
    pub role: String,
    pub content: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operation_key_is_bounded_and_redacted() {
        let key = VapiOperationKey::new("op-key-canary").unwrap();
        assert!(!format!("{key:?}").contains("canary"));
        assert_eq!(key.expose_value(), "op-key-canary");
        for bad in ["", "has space", "tab\t", "\u{e9}"] {
            assert!(VapiOperationKey::new(bad).is_err());
        }
        assert!(VapiOperationKey::new("k".repeat(MAX_VAPI_OPERATION_KEY_BYTES)).is_ok());
        assert!(VapiOperationKey::new("k".repeat(MAX_VAPI_OPERATION_KEY_BYTES + 1)).is_err());

        let options =
            VapiCallOptions::new(VapiAssistant::saved("assistant")).with_operation_key(key.clone());
        assert!(!format!("{options:?}").contains("canary"));
        assert_eq!(options.operation_key(), Some(&key));
        assert_eq!(
            options.ensure_create_supported(),
            Err(VapiError::IdempotencyUnsupported)
        );
        assert!(VapiCallOptions::new(VapiAssistant::saved("assistant"))
            .ensure_create_supported()
            .is_ok());
    }

    #[test]
    fn existing_call_rejects_unsafe_transport_metadata() {
        for raw in [
            "https://example.test/socket",
            "wss://user:password@example.test/socket",
            "wss://example.test/socket#fragment",
        ] {
            assert!(VapiExistingCall::new(
                VapiCallOptions::new(VapiAssistant::saved("assistant")),
                "call".into(),
                url::Url::parse(raw).unwrap()
            )
            .is_err());
        }
        for id in ["", "  ", "call\nsecret"] {
            assert!(VapiExistingCall::new(
                VapiCallOptions::new(VapiAssistant::saved("assistant")),
                id.into(),
                url::Url::parse("wss://example.test/socket").unwrap()
            )
            .is_err());
        }
    }

    #[test]
    fn saved_and_transient_payloads_match_vapi_shape() {
        let saved = VapiCallOptions::new(VapiAssistant::saved_with_overrides(
            "assistant-id",
            serde_json::json!({"firstMessage":"hello"}),
        ))
        .create_call_payload();
        assert_eq!(saved["assistantId"], "assistant-id");
        assert_eq!(saved["transport"]["provider"], "vapi.websocket");
        assert_eq!(saved["transport"]["audioFormat"]["format"], "mulaw");
        assert_eq!(saved["transport"]["audioFormat"]["sampleRate"], 8_000);

        let transient = VapiCallOptions::new(VapiAssistant::transient(
            serde_json::json!({"model":{"provider":"openai"}}),
        ))
        .with_audio_format(VapiAudioFormat::PcmS16Le16Khz)
        .create_call_payload();
        assert!(transient.get("assistantId").is_none());
        assert!(transient["assistant"].is_object());
        assert_eq!(transient["transport"]["audioFormat"]["format"], "pcm_s16le");
        assert_eq!(transient["transport"]["audioFormat"]["sampleRate"], 16_000);
    }

    #[test]
    fn option_diagnostics_redact_content() {
        let options = VapiCallOptions::new(VapiAssistant::saved_with_overrides(
            "assistant-canary",
            serde_json::json!({"secret":"override-canary"}),
        ))
        .with_name("name-canary")
        .with_metadata(serde_json::json!({"customer":"metadata-canary"}));
        let debug = format!("{options:?}");
        for canary in [
            "assistant-canary",
            "override-canary",
            "name-canary",
            "metadata-canary",
        ] {
            assert!(!debug.contains(canary));
        }
    }
}
