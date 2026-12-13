//! High-level caller-to-Vapi attachment and paired lifecycle supervision.

use std::fmt;
use std::sync::{Arc, Mutex as StdMutex, Weak};

use rvoip_core::adapter::{
    ConnectionAdapter, EndReason, ExternalConnectionReference, OriginateRequest,
};
use rvoip_core::connection::{Direction, Transport};
use rvoip_core::error::{Result as RvoipResult, RvoipError};
use rvoip_core::events::Event;
use rvoip_core::ids::{BridgeId, ConnectionId, ParticipantId};
use rvoip_core::participant::{ParticipantKind, ParticipantRole};
use rvoip_core::{AiActivityReport, Orchestrator};
use tokio::sync::{broadcast, watch};

use crate::adapter::VapiAdapter;
use crate::error::Result;
use crate::events::VapiEvent;
use crate::types::{VapiCallInfo, VapiCallOptions, VapiExistingCall, VapiPeerFailurePolicy};

/// How a supervised caller/Vapi pair ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum VapiAgentOutcome {
    /// The caller leg ended first; the Vapi leg was torn down after it.
    CallerEnded,
    /// A committed peer handoff moved the caller to another peer.
    HandedOff,
    /// The Vapi leg ended normally (the assistant or the application ended
    /// the call, or the provider closed the call cleanly).
    AgentEnded,
    /// The core event stream closed before either leg ended.
    EventStreamClosed,
    /// The Vapi leg failed: the provider connection broke, the leg was ended
    /// with a failure or timeout, or Vapi reported a failure or timeout as
    /// the call's `endedReason`. Use this to fall back to another
    /// provider or a human. The reason is a fixed category and never carries
    /// provider text, URLs or credentials.
    AgentFailed(VapiAgentFailure),
}

/// Why a Vapi leg failed. A fixed, redacted category.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum VapiAgentFailure {
    /// The provider connection failed: a WebSocket read, write or heartbeat
    /// failure, an abnormal close, or a media limit that ended the session.
    ConnectionFailed,
    /// The leg was ended with [`EndReason::Failed`].
    Failed,
    /// The leg was ended with [`EndReason::Timeout`], or Vapi ended the call
    /// on a silence timeout (`silence-timed-out`) or its maximum duration
    /// (`exceeded-max-duration`).
    Timeout,
    /// Vapi ended the call and reported a provider-side failure as its
    /// `endedReason`: a pipeline error (model, voice or transcriber), a Vapi
    /// or upstream provider fault, a call start error, or an assistant that
    /// could not be resolved. The provider's reason text is not kept.
    ProviderError,
}

impl VapiAgentFailure {
    /// A stable, redacted label for logs and metrics.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ConnectionFailed => "connection_failed",
            Self::Failed => "failed",
            Self::Timeout => "timeout",
            Self::ProviderError => "provider_error",
        }
    }
}

impl fmt::Display for VapiAgentFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl VapiAgentOutcome {
    /// The failure category when the Vapi leg failed, otherwise `None`.
    pub fn failure(self) -> Option<VapiAgentFailure> {
        match self {
            Self::AgentFailed(failure) => Some(failure),
            _ => None,
        }
    }
}

/// A bridged caller/Vapi pair.
///
/// The supervisor remains alive independently of this handle so dropping the
/// handle cannot silently disable symmetric teardown.
pub struct VapiAgentCall {
    orchestrator: Weak<Orchestrator>,
    adapter: Arc<VapiAdapter>,
    caller_connection_id: ConnectionId,
    vapi_connection_id: ConnectionId,
    ai_participant_id: ParticipantId,
    bridge_id: BridgeId,
    external_reference: Option<ExternalConnectionReference>,
    api_key: Option<crate::VapiApiKey>,
    events: broadcast::Sender<VapiEvent>,
    initial_events: StdMutex<Option<broadcast::Receiver<VapiEvent>>>,
    completion: watch::Receiver<Option<VapiAgentOutcome>>,
}

impl VapiAgentCall {
    pub fn caller_connection_id(&self) -> &ConnectionId {
        &self.caller_connection_id
    }

    pub fn vapi_connection_id(&self) -> &ConnectionId {
        &self.vapi_connection_id
    }

    pub fn ai_participant_id(&self) -> &ParticipantId {
        &self.ai_participant_id
    }

    pub fn bridge_id(&self) -> &BridgeId {
        &self.bridge_id
    }

    /// The Vapi call reference (kind [`crate::VAPI_CALL_REFERENCE_KIND`])
    /// learned when the call was activated.
    ///
    /// It is redacted in `Debug`; reveal it only to its durable owner with
    /// [`ExternalConnectionReference::expose_secret`]. Persist it to recover
    /// the call after a restart with [`VapiAdapter::get_call`],
    /// [`VapiAdapter::attach_existing_agent`] or
    /// [`VapiAdapter::terminate_call`].
    pub fn external_reference(&self) -> Option<&ExternalConnectionReference> {
        self.external_reference.as_ref()
    }

    /// Look this call up at Vapi (`GET /call/{id}`), with the call's own
    /// credential when it was given one.
    pub async fn provider_call(&self) -> Result<VapiCallInfo> {
        let reference = self
            .external_reference
            .as_ref()
            .ok_or(crate::VapiError::NotActive)?;
        match &self.api_key {
            Some(key) => self.adapter.get_call_with_api_key(reference, key).await,
            None => self.adapter.get_call(reference).await,
        }
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<VapiEvent> {
        self.initial_events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
            .unwrap_or_else(|| self.events.subscribe())
    }

    /// Take this call's exclusive ordered event stream. Only calls created
    /// with [`crate::VapiMediaDelivery::Ordered`] have one; see
    /// [`VapiAdapter::take_ordered_events`].
    pub fn take_ordered_events(
        &self,
    ) -> Result<tokio::sync::mpsc::Receiver<crate::events::VapiOrderedEvent>> {
        self.adapter.take_ordered_events(&self.vapi_connection_id)
    }

    pub async fn say(
        &self,
        content: impl Into<String>,
        end_call_after_spoken: bool,
        interrupt_assistant: bool,
    ) -> Result<()> {
        self.adapter
            .say(
                &self.vapi_connection_id,
                content,
                end_call_after_spoken,
                interrupt_assistant,
            )
            .await
    }

    pub async fn add_message(
        &self,
        role: impl Into<String>,
        content: impl Into<String>,
        trigger_response: bool,
    ) -> Result<()> {
        self.adapter
            .add_message(&self.vapi_connection_id, role, content, trigger_response)
            .await
    }

    pub async fn mute_assistant(&self) -> Result<()> {
        self.adapter.mute_assistant(&self.vapi_connection_id).await
    }

    pub async fn unmute_assistant(&self) -> Result<()> {
        self.adapter
            .unmute_assistant(&self.vapi_connection_id)
            .await
    }

    /// End the Vapi leg. Under the default peer policy the supervisor then
    /// ends the paired caller leg as well.
    pub async fn end(&self) -> RvoipResult<()> {
        if let Some(orchestrator) = self.orchestrator.upgrade() {
            orchestrator
                .end_connection(self.vapi_connection_id.clone(), EndReason::Normal)
                .await
        } else {
            self.adapter
                .end(self.vapi_connection_id.clone(), EndReason::Normal)
                .await
        }
    }

    pub async fn wait(&mut self) -> VapiAgentOutcome {
        self.wait_shared().await
    }

    /// Observe paired teardown while other owners retain call-control handles.
    pub async fn wait_shared(&self) -> VapiAgentOutcome {
        let mut completion = self.completion.clone();
        loop {
            if let Some(outcome) = *completion.borrow() {
                return outcome;
            }
            if completion.changed().await.is_err() {
                return VapiAgentOutcome::EventStreamClosed;
            }
        }
    }
}

impl fmt::Debug for VapiAgentCall {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VapiAgentCall")
            .field("caller_connection_id", &self.caller_connection_id)
            .field("vapi_connection_id", &self.vapi_connection_id)
            .field("ai_participant_id", &self.ai_participant_id)
            .field("bridge_id", &self.bridge_id)
            .field("external_reference", &self.external_reference)
            .finish()
    }
}

impl VapiAdapter {
    /// Originate a Vapi WebSocket call and bridge it to an existing caller.
    ///
    /// Creates a distinct AI Participant (`kind=Ai`, `role=Agent`) rather than
    /// attributing the Vapi Connection to the caller. The adapter registers
    /// itself when no Vapi adapter is registered. A different pre-existing
    /// Vapi adapter is rejected to keep route ownership exact.
    pub async fn attach_agent(
        self: &Arc<Self>,
        orchestrator: &Arc<Orchestrator>,
        caller_connection_id: ConnectionId,
        options: VapiCallOptions,
    ) -> RvoipResult<VapiAgentCall> {
        self.attach_agent_for_participant(
            orchestrator,
            caller_connection_id,
            ParticipantId::new(),
            options,
        )
        .await
    }

    /// Bridge an exactly verified existing provider call without creating one.
    /// Uses the same canonical connections, bridge and paired termination as
    /// `attach_agent`. The caller owns durable admission and receipt validation.
    pub async fn attach_existing_agent(
        self: &Arc<Self>,
        orchestrator: &Arc<Orchestrator>,
        caller_connection_id: ConnectionId,
        existing: VapiExistingCall,
    ) -> RvoipResult<VapiAgentCall> {
        self.attach_agent_transport(
            orchestrator,
            caller_connection_id,
            ParticipantId::new(),
            existing.options.clone(),
            Some(existing),
        )
        .await
    }

    /// Attach Vapi as `ai_participant_id` in the caller's Session.
    ///
    /// Rejects if that Participant already exists as `Human`. Joins the
    /// Session as `Ai`/`Agent` when the Participant is not already present.
    pub async fn attach_agent_for_participant(
        self: &Arc<Self>,
        orchestrator: &Arc<Orchestrator>,
        caller_connection_id: ConnectionId,
        ai_participant_id: ParticipantId,
        options: VapiCallOptions,
    ) -> RvoipResult<VapiAgentCall> {
        self.attach_agent_transport(
            orchestrator,
            caller_connection_id,
            ai_participant_id,
            options,
            None,
        )
        .await
    }

    async fn attach_agent_transport(
        self: &Arc<Self>,
        orchestrator: &Arc<Orchestrator>,
        caller_connection_id: ConnectionId,
        ai_participant_id: ParticipantId,
        options: VapiCallOptions,
        existing: Option<VapiExistingCall>,
    ) -> RvoipResult<VapiAgentCall> {
        options.validate().map_err(RvoipError::from)?;
        if existing.is_none() {
            // Refuse an unsupported creation guarantee before joining the
            // Session or reaching Vapi.
            options
                .ensure_create_supported()
                .map_err(RvoipError::from)?;
        }
        let api_key = existing
            .as_ref()
            .and_then(|call| call.api_key.clone())
            .or_else(|| options.api_key.clone());
        self.ensure_registered(orchestrator)?;

        let session_id = orchestrator
            .session_of(&caller_connection_id)
            .ok_or_else(|| RvoipError::ConnectionNotFound(caller_connection_id.clone()))?;
        let (conversation_id, already_in_session) = {
            let session = orchestrator
                .session(&session_id)
                .ok_or_else(|| RvoipError::SessionNotFound(session_id.clone()))?;
            let session = session
                .read()
                .map_err(|_| RvoipError::InvalidState("session lock is poisoned"))?;
            if !session.connections.contains_key(&caller_connection_id) {
                return Err(RvoipError::ConnectionNotFound(caller_connection_id.clone()));
            }
            (
                session.conversation_id.clone(),
                session.participants.contains(&ai_participant_id),
            )
        };

        if let Some(conversation) = orchestrator.conversation(&conversation_id) {
            let conversation = conversation
                .read()
                .map_err(|_| RvoipError::InvalidState("conversation lock is poisoned"))?;
            if conversation.participants.iter().any(|participant| {
                participant.id == ai_participant_id && participant.kind == ParticipantKind::Human
            }) {
                return Err(RvoipError::InvalidState(
                    "attach_agent: participant is already Human",
                ));
            }
        }

        if !already_in_session {
            orchestrator
                .join_session(
                    session_id.clone(),
                    ai_participant_id.clone(),
                    ParticipantKind::Ai,
                    ParticipantRole::Agent,
                )
                .await?;
        }

        let mut core_events = orchestrator.subscribe_events();
        let request = OriginateRequest::new(
            session_id,
            ai_participant_id.clone(),
            "vapi.websocket",
            Direction::Outbound,
            options.audio_format.capabilities(),
        )
        .with_transport(Transport::Vapi);
        let request = match existing {
            Some(existing) => request.with_context(existing),
            None => request.with_context(options.clone()),
        };
        let handle = orchestrator.originate_connection(request).await?;
        let vapi_connection_id = handle.connection.id.clone();
        let external_reference = handle
            .outbound_activation()
            .external_references()
            .iter()
            .find(|reference| reference.kind() == crate::VAPI_CALL_REFERENCE_KIND)
            .cloned();
        let initial_events = self.subscribe_call_events(&vapi_connection_id)?;
        let call_events = self.call_event_sender(&vapi_connection_id)?;
        // The supervisor's own receiver, so the provider's `endedReason` is
        // seen regardless of whether the application reads events.
        let supervisor_provider_events = call_events.subscribe();
        // Subscribed before the bridge, like `initial_events`, so the first
        // message's activity (often the greeting's speech start) is kept.
        let activity_events = call_events.subscribe();

        let bridge_id = match orchestrator
            .bridge_connections(caller_connection_id.clone(), vapi_connection_id.clone())
            .await
        {
            Ok(bridge_id) => bridge_id,
            Err(error) => {
                let _ = orchestrator
                    .end_connection(
                        vapi_connection_id,
                        EndReason::Failed {
                            detail: "Vapi attachment bridge failed".into(),
                        },
                    )
                    .await;
                return Err(error);
            }
        };

        let (completion_tx, completion) = watch::channel(None);
        // Publish what Vapi reports (speech, transcripts, tool intents) as
        // core AI activity events until the pair ends.
        tokio::spawn(forward_ai_activity(
            Arc::downgrade(orchestrator),
            activity_events,
            completion.clone(),
            caller_connection_id.clone(),
            vapi_connection_id.clone(),
        ));
        let supervisor_orchestrator = Arc::clone(orchestrator);
        let supervisor_adapter = Arc::clone(self);
        let supervisor_caller = caller_connection_id.clone();
        let supervisor_vapi = vapi_connection_id.clone();
        let supervisor_bridge = bridge_id.clone();
        tokio::spawn(async move {
            let outcome = supervise_pair(
                &supervisor_orchestrator,
                &supervisor_adapter,
                &mut core_events,
                Some(supervisor_provider_events),
                &supervisor_caller,
                &supervisor_vapi,
                &supervisor_bridge,
                options.peer_failure_policy,
            )
            .await;
            let _ = completion_tx.send(Some(outcome));
        });

        Ok(VapiAgentCall {
            orchestrator: Arc::downgrade(orchestrator),
            adapter: Arc::clone(self),
            caller_connection_id,
            vapi_connection_id,
            ai_participant_id,
            bridge_id,
            external_reference,
            api_key,
            events: call_events,
            initial_events: StdMutex::new(Some(initial_events)),
            completion,
        })
    }

    fn ensure_registered(self: &Arc<Self>, orchestrator: &Arc<Orchestrator>) -> RvoipResult<()> {
        let registration = match orchestrator.adapter(Transport::Vapi) {
            Ok(registered) => {
                let this: Arc<dyn ConnectionAdapter> =
                    Arc::clone(self) as Arc<dyn ConnectionAdapter>;
                if Arc::ptr_eq(&registered, &this) {
                    Ok(())
                } else {
                    Err(RvoipError::AdapterAlreadyRegistered(Transport::Vapi))
                }
            }
            Err(RvoipError::NoAdapterForTransport(Transport::Vapi)) => {
                orchestrator.register(Arc::clone(self) as Arc<dyn ConnectionAdapter>)
            }
            Err(error) => Err(error),
        };
        registration?;
        self.bind_orchestrator(orchestrator)
    }
}

/// Forward Vapi's speech, transcript and tool-call events to
/// [`Orchestrator::report_ai_activity`], in the order Vapi sent them, until
/// the pair ends. Events lost to a lagging receiver are skipped.
async fn forward_ai_activity(
    orchestrator: Weak<Orchestrator>,
    mut events: broadcast::Receiver<VapiEvent>,
    mut completion: watch::Receiver<Option<VapiAgentOutcome>>,
    caller: ConnectionId,
    vapi: ConnectionId,
) {
    loop {
        let event = tokio::select! {
            biased;
            event = events.recv() => match event {
                Ok(event) => event,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return,
            },
            _ = completion.wait_for(Option::is_some) => return,
        };
        let reports = ai_activity_reports(&event, &caller, &vapi);
        if reports.is_empty() {
            continue;
        }
        let Some(orchestrator) = orchestrator.upgrade() else {
            return;
        };
        for report in reports {
            // A leg that already left its Session has nothing to attribute.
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
/// and event types map to nothing.
fn ai_activity_reports(
    event: &VapiEvent,
    caller: &ConnectionId,
    vapi: &ConnectionId,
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
            vec![AiActivityReport::transcript(
                vapi.clone(),
                speaker.clone(),
                is_final,
                text.clone(),
            )]
        }
        VapiEvent::ToolCall {
            event_type,
            payload,
        } => tool_intents(event_type, payload)
            .into_iter()
            .map(|(name, arguments)| AiActivityReport::tool_intent(vapi.clone(), name, arguments))
            .collect(),
        _ => Vec::new(),
    }
}

/// The tool requests in a Vapi tool-call message, as (name, arguments).
/// Results (`*-result`) are not requests and map to nothing.
fn tool_intents(
    event_type: &str,
    payload: &serde_json::Value,
) -> Vec<(Option<String>, Option<String>)> {
    fn arguments(value: Option<&serde_json::Value>) -> Option<String> {
        match value? {
            serde_json::Value::Null => None,
            serde_json::Value::String(text) => Some(text.clone()),
            other => Some(other.to_string()),
        }
    }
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

/// Record the failure category of any `endedReason` already queued on the
/// call's event stream. Only the fixed category is kept.
fn drain_provider_events(
    provider_events: &mut Option<broadcast::Receiver<VapiEvent>>,
    provider_failure: &mut Option<VapiAgentFailure>,
) {
    let Some(receiver) = provider_events.as_mut() else {
        return;
    };
    loop {
        match receiver.try_recv() {
            Ok(event) => {
                if let Some(failure) = event.ended_reason_failure() {
                    *provider_failure = Some(failure);
                }
            }
            Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
            Err(broadcast::error::TryRecvError::Empty) => return,
            Err(broadcast::error::TryRecvError::Closed) => {
                *provider_events = None;
                return;
            }
        }
    }
}

/// The outcome for a Vapi leg that ended without a failure of its own: a
/// provider-reported failure when Vapi gave one, otherwise a normal end.
fn provider_end_outcome(provider_failure: Option<VapiAgentFailure>) -> VapiAgentOutcome {
    match provider_failure {
        Some(failure) => VapiAgentOutcome::AgentFailed(failure),
        None => VapiAgentOutcome::AgentEnded,
    }
}

#[allow(clippy::too_many_arguments)]
async fn supervise_pair(
    orchestrator: &Arc<Orchestrator>,
    adapter: &Arc<VapiAdapter>,
    events: &mut broadcast::Receiver<Event>,
    mut provider_events: Option<broadcast::Receiver<VapiEvent>>,
    caller: &ConnectionId,
    vapi: &ConnectionId,
    bridge: &BridgeId,
    peer_policy: VapiPeerFailurePolicy,
) -> VapiAgentOutcome {
    // The adapter publishes a provider event before the terminal connection
    // event it causes, so by the time the Vapi leg's end is seen here its
    // `endedReason` is already queued on `provider_events`.
    let mut provider_failure = None;
    loop {
        let received = tokio::select! {
            received = events.recv() => received,
            provider = async {
                match provider_events.as_mut() {
                    Some(receiver) => receiver.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                match provider {
                    Ok(event) => {
                        if let Some(failure) = event.ended_reason_failure() {
                            provider_failure = Some(failure);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => provider_events = None,
                }
                continue;
            }
        };
        let event = match received {
            Ok(event) => event,
            Err(broadcast::error::RecvError::Lagged(_)) => {
                if orchestrator
                    .bridge_peer_of(caller)
                    .is_some_and(|peer| peer != *vapi)
                {
                    let _ = orchestrator
                        .end_connection(vapi.clone(), EndReason::Normal)
                        .await;
                    return VapiAgentOutcome::HandedOff;
                }
                if orchestrator.session_of(caller).is_none() {
                    let _ = orchestrator.unbridge_connections(bridge.clone()).await;
                    let _ = adapter.end(vapi.clone(), EndReason::BridgeTorn).await;
                    return VapiAgentOutcome::CallerEnded;
                }
                // After a lag the terminal event is lost, so a connection
                // failure cannot be told from a normal end; report the leg as
                // ended unless Vapi reported a failure as its `endedReason`.
                if !adapter.is_connection_live(vapi) {
                    drain_provider_events(&mut provider_events, &mut provider_failure);
                    let _ = orchestrator.unbridge_connections(bridge.clone()).await;
                    if peer_policy == VapiPeerFailurePolicy::EndCaller {
                        let _ = orchestrator
                            .end_connection(caller.clone(), EndReason::BridgeTorn)
                            .await;
                    }
                    return provider_end_outcome(provider_failure);
                }
                continue;
            }
            Err(broadcast::error::RecvError::Closed) => {
                let _ = orchestrator.unbridge_connections(bridge.clone()).await;
                let _ = adapter.end(vapi.clone(), EndReason::BridgeTorn).await;
                if peer_policy == VapiPeerFailurePolicy::EndCaller {
                    let _ = orchestrator
                        .end_connection(caller.clone(), EndReason::BridgeTorn)
                        .await;
                }
                return VapiAgentOutcome::EventStreamClosed;
            }
        };
        if let Event::PeerHandoffCommitted {
            previous_bridge_id,
            retained,
            source,
            ..
        } = &event
        {
            if previous_bridge_id == bridge && retained == caller && source == vapi {
                // Ownership has already moved to the new peer. Retire only the
                // detached AI leg; its old supervisor must not end the caller.
                let _ = orchestrator
                    .end_connection(vapi.clone(), EndReason::Normal)
                    .await;
                return VapiAgentOutcome::HandedOff;
            }
        }
        // The failure category is derived from the event's kind and end
        // reason, and for a normal end from the fixed category of Vapi's
        // `endedReason`; provider text is never carried into the outcome.
        let (terminal_connection, failure, normal_end) = match event {
            Event::ConnectionEnded {
                connection_id,
                reason,
                ..
            } => {
                let failure = match reason {
                    EndReason::Failed { .. } => Some(VapiAgentFailure::Failed),
                    EndReason::Timeout => Some(VapiAgentFailure::Timeout),
                    _ => None,
                };
                let normal_end = matches!(reason, EndReason::Normal);
                (connection_id, failure, normal_end)
            }
            Event::ConnectionFailed { connection_id, .. } => (
                connection_id,
                Some(VapiAgentFailure::ConnectionFailed),
                false,
            ),
            _ => continue,
        };
        if terminal_connection == *caller {
            let _ = orchestrator.unbridge_connections(bridge.clone()).await;
            let _ = orchestrator
                .end_connection(vapi.clone(), EndReason::BridgeTorn)
                .await;
            return VapiAgentOutcome::CallerEnded;
        }
        if terminal_connection == *vapi {
            let _ = orchestrator.unbridge_connections(bridge.clone()).await;
            if peer_policy == VapiPeerFailurePolicy::EndCaller {
                let _ = orchestrator
                    .end_connection(caller.clone(), EndReason::BridgeTorn)
                    .await;
            }
            if let Some(failure) = failure {
                return VapiAgentOutcome::AgentFailed(failure);
            }
            if normal_end {
                drain_provider_events(&mut provider_events, &mut provider_failure);
                return provider_end_outcome(provider_failure);
            }
            return VapiAgentOutcome::AgentEnded;
        }
    }
}
