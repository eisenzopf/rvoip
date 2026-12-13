//! Opt-in mapping of Vapi speech, transcript and tool-call messages to core
//! AI activity events.
//!
//! The mapping runs inline in the call's reader, on the event it already
//! parsed, and only for a call that asked for it with
//! [`crate::VapiCallOptions::with_ai_activity_events`]. A call that did not
//! pays one unset-slot check per provider message: no receiver, task or copy.

use std::sync::Weak;

use rvoip_core::ids::ConnectionId;
use rvoip_core::{AiActivityReport, Orchestrator};

use crate::events::VapiEvent;

/// Where one call's AI activity is reported: the Orchestrator and the
/// caller's Connection, which Vapi calls the `user`.
pub(crate) struct AiActivityForward {
    orchestrator: Weak<Orchestrator>,
    caller: ConnectionId,
}

impl AiActivityForward {
    pub(crate) fn new(orchestrator: Weak<Orchestrator>, caller: ConnectionId) -> Self {
        Self {
            orchestrator,
            caller,
        }
    }

    /// Report what `event` says about the call, if anything. A leg that
    /// already left its Session has nothing to attribute, so report errors
    /// are ignored.
    pub(crate) fn forward(&self, vapi: &ConnectionId, event: &VapiEvent) {
        if !matches!(
            event,
            VapiEvent::SpeechUpdate { .. }
                | VapiEvent::Transcript {
                    transcript: Some(_),
                    ..
                }
                | VapiEvent::ToolCall { .. }
        ) {
            return;
        }
        let Some(orchestrator) = self.orchestrator.upgrade() else {
            return;
        };
        let content = orchestrator.ai_activity_content();
        for report in ai_activity_reports(event, &self.caller, vapi, content) {
            let _ = orchestrator.report_ai_activity(report);
        }
    }
}

/// The Connection whose Participant a Vapi `role` names: the assistant is
/// the Vapi leg, the user is the caller.
fn speaker_for<'a>(
    role: Option<&str>,
    caller: &'a ConnectionId,
    vapi: &'a ConnectionId,
) -> Option<&'a ConnectionId> {
    let role = role?;
    if role.eq_ignore_ascii_case("assistant") || role.eq_ignore_ascii_case("bot") {
        Some(vapi)
    } else if role.eq_ignore_ascii_case("user") || role.eq_ignore_ascii_case("customer") {
        Some(caller)
    } else {
        None
    }
}

/// Map one Vapi event to core AI activity reports. Unknown roles, statuses
/// and event types map to nothing. Transcript text and tool arguments are
/// copied only when `content` is on; the Orchestrator would drop them
/// otherwise.
fn ai_activity_reports(
    event: &VapiEvent,
    caller: &ConnectionId,
    vapi: &ConnectionId,
    content: bool,
) -> Vec<AiActivityReport> {
    match event {
        VapiEvent::SpeechUpdate { status, role, .. } => {
            let Some(speaker) = speaker_for(role.as_deref(), caller, vapi) else {
                return Vec::new();
            };
            if status.eq_ignore_ascii_case("started") {
                vec![AiActivityReport::speech_started(
                    vapi.clone(),
                    speaker.clone(),
                )]
            } else if status.eq_ignore_ascii_case("stopped") {
                vec![AiActivityReport::speech_stopped(
                    vapi.clone(),
                    speaker.clone(),
                )]
            } else {
                Vec::new()
            }
        }
        VapiEvent::Transcript {
            role,
            transcript_type,
            transcript: Some(text),
        } => {
            let Some(speaker) = speaker_for(role.as_deref(), caller, vapi) else {
                return Vec::new();
            };
            let is_final = transcript_type
                .as_deref()
                .is_some_and(|kind| kind.eq_ignore_ascii_case("final"));
            let text = if content { text.clone() } else { String::new() };
            vec![AiActivityReport::transcript(
                vapi.clone(),
                speaker.clone(),
                is_final,
                text,
            )]
        }
        VapiEvent::ToolCall {
            event_type,
            payload,
        } => tool_intents(event_type, payload, content)
            .into_iter()
            .map(|(name, arguments)| AiActivityReport::tool_intent(vapi.clone(), name, arguments))
            .collect(),
        _ => Vec::new(),
    }
}

/// The tool requests in a Vapi tool-call message, as (name, arguments).
/// Results (`*-result`) are not requests and map to nothing. Arguments are
/// serialized only when `content` is on.
fn tool_intents(
    event_type: &str,
    payload: &serde_json::Value,
    content: bool,
) -> Vec<(Option<String>, Option<String>)> {
    let arguments = |value: Option<&serde_json::Value>| -> Option<String> {
        if !content {
            return None;
        }
        match value? {
            serde_json::Value::Null => None,
            serde_json::Value::String(text) => Some(text.clone()),
            other => Some(other.to_string()),
        }
    };
    fn name(value: Option<&serde_json::Value>) -> Option<String> {
        value.and_then(serde_json::Value::as_str).map(str::to_owned)
    }
    match event_type {
        "tool-calls" => payload
            .get("toolCallList")
            .and_then(serde_json::Value::as_array)
            .map(|calls| {
                calls
                    .iter()
                    .map(|call| {
                        let function = call.get("function");
                        (
                            name(function.and_then(|f| f.get("name"))),
                            arguments(function.and_then(|f| f.get("arguments"))),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default(),
        "function-call" => payload
            .get("functionCall")
            .map(|call| vec![(name(call.get("name")), arguments(call.get("parameters")))])
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn content_is_not_copied_unless_enabled() {
        let payload = json!({"toolCallList": [
            {"function": {"name": "lookup", "arguments": {"order": 1}}}
        ]});
        assert_eq!(
            tool_intents("tool-calls", &payload, false),
            vec![(Some("lookup".to_owned()), None)]
        );
        assert_eq!(
            tool_intents("tool-calls", &payload, true),
            vec![(Some("lookup".to_owned()), Some(r#"{"order":1}"#.to_owned()))]
        );
    }
}
