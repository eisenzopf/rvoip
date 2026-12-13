//! Typed, forward-compatible Vapi event surface.

use std::fmt;

use rvoip_core::ConnectionId;
use serde_json::Value;

use crate::agent::VapiAgentFailure;

#[derive(Clone)]
#[non_exhaustive]
pub enum VapiEvent {
    StatusUpdate {
        status: String,
        ended_reason: Option<String>,
    },
    SpeechUpdate {
        status: String,
        role: Option<String>,
        turn: Option<u64>,
    },
    Transcript {
        role: Option<String>,
        transcript_type: Option<String>,
        transcript: Option<String>,
    },
    ModelOutput {
        output: Option<String>,
    },
    ConversationUpdate {
        conversation: Value,
    },
    ToolCall {
        event_type: String,
        payload: Value,
    },
    EndOfCallReport {
        report: Value,
    },
    Unknown(Value),
    Malformed {
        byte_len: usize,
    },
}

impl VapiEvent {
    pub(crate) fn parse(text: &str) -> Self {
        let Ok(value) = serde_json::from_str::<Value>(text) else {
            return Self::Malformed {
                byte_len: text.len(),
            };
        };
        let Some(event_type) = value.get("type").and_then(Value::as_str) else {
            return Self::Unknown(value);
        };
        match event_type {
            "status-update" => Self::StatusUpdate {
                status: string_field(&value, "status").unwrap_or_default(),
                ended_reason: string_field(&value, "endedReason"),
            },
            "speech-update" => Self::SpeechUpdate {
                status: string_field(&value, "status").unwrap_or_default(),
                role: string_field(&value, "role"),
                turn: value.get("turn").and_then(Value::as_u64),
            },
            "transcript" => Self::Transcript {
                role: string_field(&value, "role"),
                transcript_type: string_field(&value, "transcriptType"),
                transcript: string_field(&value, "transcript"),
            },
            "model-output" => Self::ModelOutput {
                output: string_field(&value, "output")
                    .or_else(|| string_field(&value, "modelOutput")),
            },
            "conversation-update" => Self::ConversationUpdate {
                conversation: value.get("conversation").cloned().unwrap_or(Value::Null),
            },
            "function-call"
            | "function-call-result"
            | "tool-call"
            | "tool-calls"
            | "tool-calls-result" => Self::ToolCall {
                event_type: event_type.to_owned(),
                payload: value,
            },
            "end-of-call-report" => Self::EndOfCallReport { report: value },
            _ => Self::Unknown(value),
        }
    }

    /// Whether this event means the caller has started speaking over the
    /// agent, i.e. a barge-in. Queued agent audio is stale from this instant.
    pub(crate) fn is_user_speech_start(&self) -> bool {
        matches!(
            self,
            Self::SpeechUpdate { status, role, .. }
                if status.eq_ignore_ascii_case("started")
                    && role.as_deref().is_some_and(|role| role.eq_ignore_ascii_case("user"))
        )
    }

    /// The fixed failure category for the provider's `endedReason`, when this
    /// event carries one Vapi documents as a failure or a timeout.
    ///
    /// Only a [`VapiEvent::StatusUpdate`] whose status is `ended`, or a
    /// [`VapiEvent::EndOfCallReport`], can carry it. Normal ends (the customer or assistant hung up, a
    /// forward, voicemail) and values this crate does not recognise return
    /// `None`. The provider string itself is never kept.
    pub(crate) fn ended_reason_failure(&self) -> Option<VapiAgentFailure> {
        let reason = match self {
            // Only the terminal status update reports why the call ended.
            Self::StatusUpdate {
                status,
                ended_reason,
            } if status.eq_ignore_ascii_case("ended") => ended_reason.as_deref(),
            Self::EndOfCallReport { report } => report
                .get("endedReason")
                .or_else(|| report.get("call").and_then(|call| call.get("endedReason")))
                .and_then(Value::as_str),
            _ => None,
        }?;
        classify_ended_reason(reason)
    }

    pub(crate) fn is_terminal_status(&self) -> bool {
        matches!(
            self,
            Self::StatusUpdate { status, .. } if status.eq_ignore_ascii_case("ended")
        ) || matches!(self, Self::EndOfCallReport { .. })
    }
}

/// Vapi `endedReason` values that end a call on a provider-side failure.
/// Families are matched by prefix; see Vapi's "Call ended reasons" guide.
const PROVIDER_ERROR_PREFIXES: &[&str] = &[
    // Legacy pipeline failures: `pipeline-error-<provider>-...`.
    "pipeline-error-",
    "pipeline-no-available-llm-model",
    // `call.in-progress.error-{vapifault,providerfault,configfault,...}-*`,
    // including transport, SIP, transfer and guardrail errors.
    "call.in-progress.error-",
    "call.start.error-",
    "call-start-error-",
    "call.ringing.error-",
    // The assistant could not be resolved from the server URL.
    "assistant-request-",
];

/// Exact Vapi `endedReason` values that end a call on a provider-side failure.
const PROVIDER_ERROR_REASONS: &[&str] = &[
    "assistant-not-found",
    "assistant-not-valid",
    "assistant-error",
    "assistant-join-timed-out",
    "db-error",
    "license-check-failed",
    "no-server-available",
    "unknown-error",
    "worker-shutdown",
    "phone-call-provider-closed-websocket",
    "phone-call-provider-bypass-enabled-but-no-call-received",
];

/// Exact Vapi `endedReason` values for a provider-enforced call timeout.
const TIMEOUT_REASONS: &[&str] = &["silence-timed-out", "exceeded-max-duration"];

fn classify_ended_reason(reason: &str) -> Option<VapiAgentFailure> {
    let reason = reason.trim();
    if TIMEOUT_REASONS.contains(&reason) {
        return Some(VapiAgentFailure::Timeout);
    }
    if PROVIDER_ERROR_REASONS.contains(&reason)
        || PROVIDER_ERROR_PREFIXES
            .iter()
            .any(|prefix| reason.starts_with(prefix))
    {
        return Some(VapiAgentFailure::ProviderError);
    }
    None
}

fn string_field(value: &Value, name: &str) -> Option<String> {
    value.get(name).and_then(Value::as_str).map(str::to_owned)
}

impl fmt::Debug for VapiEvent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StatusUpdate {
                status,
                ended_reason,
            } => formatter
                .debug_struct("StatusUpdate")
                .field("status_present", &!status.is_empty())
                .field("ended_reason_present", &ended_reason.is_some())
                .finish(),
            Self::SpeechUpdate { status, role, .. } => formatter
                .debug_struct("SpeechUpdate")
                .field("status_present", &!status.is_empty())
                .field("role_present", &role.is_some())
                .finish(),
            Self::Transcript {
                role,
                transcript_type,
                transcript,
            } => formatter
                .debug_struct("Transcript")
                .field("role_present", &role.is_some())
                .field("transcript_type_present", &transcript_type.is_some())
                .field("transcript_present", &transcript.is_some())
                .field(
                    "transcript_bytes",
                    &transcript.as_ref().map_or(0, String::len),
                )
                .finish(),
            Self::ModelOutput { output } => formatter
                .debug_struct("ModelOutput")
                .field("output_present", &output.is_some())
                .field("output_bytes", &output.as_ref().map_or(0, String::len))
                .finish(),
            Self::ConversationUpdate { conversation } => formatter
                .debug_struct("ConversationUpdate")
                .field("entry_count", &conversation.as_array().map_or(0, Vec::len))
                .finish(),
            Self::ToolCall { event_type, .. } => formatter
                .debug_struct("ToolCall")
                .field("event_type_present", &!event_type.is_empty())
                .finish(),
            Self::EndOfCallReport { .. } => formatter.write_str("EndOfCallReport([redacted])"),
            Self::Unknown(_) => formatter.write_str("Unknown([redacted])"),
            Self::Malformed { byte_len } => formatter
                .debug_struct("Malformed")
                .field("byte_len", byte_len)
                .finish(),
        }
    }
}

#[derive(Clone)]
pub struct VapiEventEnvelope {
    pub connection_id: ConnectionId,
    pub event: VapiEvent,
}

impl fmt::Debug for VapiEventEnvelope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VapiEventEnvelope")
            .field("connection_id", &self.connection_id)
            .field("event", &self.event)
            .finish()
    }
}

/// One Vapi event placed exactly in the call's audio stream
/// ([`crate::VapiMediaDelivery::Ordered`] only).
///
/// `audio_offset` is the number of Vapi audio bytes the adapter had forwarded
/// into the call's media stream before this event arrived on the socket. A
/// consumer that has received `audio_offset` bytes has seen every byte that
/// preceded the event and none that followed it.
#[derive(Clone)]
pub struct VapiOrderedEvent {
    pub audio_offset: u64,
    pub event: VapiEvent,
}

impl fmt::Debug for VapiOrderedEvent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VapiOrderedEvent")
            .field("audio_offset", &self.audio_offset)
            .field("event", &self.event)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_known_unknown_and_malformed_events() {
        let transcript = VapiEvent::parse(
            r#"{"type":"transcript","role":"user","transcriptType":"partial","transcript":"hi"}"#,
        );
        assert!(matches!(
            transcript,
            VapiEvent::Transcript {
                transcript: Some(ref text),
                ..
            } if text == "hi"
        ));
        assert!(matches!(
            VapiEvent::parse(r#"{"type":"future-event","secret":"value"}"#),
            VapiEvent::Unknown(_)
        ));
        assert!(matches!(
            VapiEvent::parse("{bad"),
            VapiEvent::Malformed { byte_len: 4 }
        ));
    }

    #[test]
    fn user_speech_start_is_recognised_as_barge_in() {
        let user = VapiEvent::parse(r#"{"type":"speech-update","status":"started","role":"user"}"#);
        assert!(user.is_user_speech_start());
        // The assistant starting to speak is not a barge-in, and neither is
        // the user stopping.
        assert!(!VapiEvent::parse(
            r#"{"type":"speech-update","status":"started","role":"assistant"}"#
        )
        .is_user_speech_start());
        assert!(
            !VapiEvent::parse(r#"{"type":"speech-update","status":"stopped","role":"user"}"#)
                .is_user_speech_start()
        );
        assert!(!VapiEvent::parse(r#"{"type":"transcript","role":"user"}"#).is_user_speech_start());
    }

    #[test]
    fn ended_reason_maps_to_fixed_failure_categories() {
        for (reason, expected) in [
            ("silence-timed-out", Some(VapiAgentFailure::Timeout)),
            ("exceeded-max-duration", Some(VapiAgentFailure::Timeout)),
            (
                "pipeline-error-openai-llm-failed",
                Some(VapiAgentFailure::ProviderError),
            ),
            (
                "pipeline-no-available-llm-model",
                Some(VapiAgentFailure::ProviderError),
            ),
            (
                "call.in-progress.error-vapifault-worker-died",
                Some(VapiAgentFailure::ProviderError),
            ),
            (
                "call.in-progress.error-providerfault-openai-llm-failed",
                Some(VapiAgentFailure::ProviderError),
            ),
            (
                "call.start.error-subscription-concurrency-limit-reached",
                Some(VapiAgentFailure::ProviderError),
            ),
            (
                "call-start-error-neither-assistant-nor-server-set",
                Some(VapiAgentFailure::ProviderError),
            ),
            (
                "assistant-request-returned-error",
                Some(VapiAgentFailure::ProviderError),
            ),
            ("assistant-not-found", Some(VapiAgentFailure::ProviderError)),
            (
                "assistant-join-timed-out",
                Some(VapiAgentFailure::ProviderError),
            ),
            (
                "phone-call-provider-closed-websocket",
                Some(VapiAgentFailure::ProviderError),
            ),
            ("customer-ended-call", None),
            ("assistant-ended-call", None),
            ("assistant-said-end-call-phrase", None),
            ("assistant-forwarded-call", None),
            ("voicemail", None),
            ("manually-canceled", None),
            ("future-reason-not-yet-documented", None),
            ("", None),
        ] {
            let status = VapiEvent::parse(
                &serde_json::json!({
                    "type":"status-update", "status":"ended", "endedReason":reason
                })
                .to_string(),
            );
            assert_eq!(status.ended_reason_failure(), expected, "{reason}");
            let report = VapiEvent::parse(
                &serde_json::json!({"type":"end-of-call-report", "endedReason":reason}).to_string(),
            );
            assert_eq!(report.ended_reason_failure(), expected, "{reason}");
            let nested = VapiEvent::parse(
                &serde_json::json!({
                    "type":"end-of-call-report", "call":{"endedReason":reason}
                })
                .to_string(),
            );
            assert_eq!(nested.ended_reason_failure(), expected, "{reason}");
        }
        assert_eq!(
            VapiEvent::parse(r#"{"type":"status-update","status":"ended"}"#).ended_reason_failure(),
            None
        );
        assert_eq!(
            VapiEvent::parse(
                r#"{"type":"status-update","status":"in-progress","endedReason":"silence-timed-out"}"#
            )
            .ended_reason_failure(),
            None
        );
        assert_eq!(
            VapiEvent::parse(r#"{"type":"transcript","endedReason":"silence-timed-out"}"#)
                .ended_reason_failure(),
            None
        );
    }

    #[test]
    fn diagnostics_do_not_render_event_content() {
        let event = VapiEvent::parse(
            r#"{"type":"transcript","role":"role-canary","transcript":"content-canary"}"#,
        );
        let debug = format!("{event:?}");
        assert!(!debug.contains("role-canary"));
        assert!(!debug.contains("content-canary"));
    }
    #[test]
    fn speech_events_preserve_provider_turn_including_zero() {
        for turn in [0, 1, 42, u64::MAX] {
            let event = VapiEvent::parse(
                &serde_json::json!({
                    "type":"speech-update", "status":"started", "role":"user", "turn":turn
                })
                .to_string(),
            );
            assert!(
                matches!(event, VapiEvent::SpeechUpdate { turn: Some(value), .. } if value == turn)
            );
            assert!(event.is_user_speech_start());
        }
        for turn in [Value::Null, serde_json::json!(-1), serde_json::json!("0")] {
            let event = VapiEvent::parse(
                &serde_json::json!({
                    "type":"speech-update", "status":"started", "role":"user", "turn":turn
                })
                .to_string(),
            );
            assert!(matches!(event, VapiEvent::SpeechUpdate { turn: None, .. }));
        }
    }
}
