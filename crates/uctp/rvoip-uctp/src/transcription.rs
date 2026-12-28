//! UCTP binding for dual-leg live transcription.
//!
//! The transport/profile layer is deliberately thin: it parses
//! `media.transcription.start|status|stop`, checks the calling principal with a
//! [`TranscriptionAuthorizer`], forwards to a [`TranscriptionBackend`], and
//! routes the event stream back to **the peer that started it**. Nothing is
//! broadcast and nothing is persisted for replay.
//!
//! `TranscriptionBackend` is a seam. The production implementation wraps
//! [`rvoip_core::transcription::DualTranscriptionService`]
//! ([`CoreTranscriptionBackend`]); tests can supply a deterministic fake to
//! exercise the real UCTP boundary without a media plane.
//!
//! # Profile and coordinator limits
//!
//! `media-transcription/1` is a dedicated application profile, like
//! `rvoip.push/1`. A UCTP coordinator has one application handler, and it
//! advertises only that handler's profile, so a connection that uses this
//! profile cannot also use another profile on the same coordinator. There is no
//! multiplexing handler.
//!
//! # Lifecycle
//!
//! - **Peer close.** The handler passes `ApplicationContext::closed` to the
//!   backend as [`StartRequest::peer_closed`]. An accepted transcription ends
//!   with reason `peer_closed` when that peer disconnects, unless it ended
//!   first. A retry that joins an existing transcription does not take it over.
//! - **Replay.** The default `ApplicationHandler::replay` answers `409
//!   duplicate-request`. A start retry is safe through `idempotency_key`: the
//!   same key with the same parameters returns the same `transcription_id`, and
//!   different parameters are a `409 idempotency_conflict`.
//! - **Shutdown.** `Orchestrator::drain_transcriptions` ends dual-leg runs with
//!   reason `shutdown` and refuses new starts, which return `503 draining`.
//!
//! # Event payloads and secrets
//!
//! Failure events carry a stable reason code only. Provider error text is
//! never sent on this wire. It is available only to the in-process
//! `TranscriptionEventSink`, bounded and stripped of control characters, and it
//! is not scrubbed for secrets.

use async_trait::async_trait;
use rvoip_core::transcription::{
    DualTranscriptionService, StartError, StartOutcome, StartRequest, StopError, StopOutcome,
    TranscriptionEvent, TranscriptionEventSink, TranscriptionStatus,
};
use rvoip_core::AuthenticatedPrincipal;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;

use crate::application::{ApplicationContext, ApplicationError, ApplicationHandler};
use crate::envelope::UctpEnvelope;
use crate::types::MessageType;

/// Explicit application profile advertised in `auth.challenge`.
pub const TRANSCRIPTION_PROFILE: &str = "media-transcription/1";

/// Transport-agnostic backend seam.
///
/// `start` must honour [`StartRequest::peer_closed`]: when the token is
/// cancelled before the transcription ends, end it with reason `peer_closed`,
/// and attach the token only to a transcription this call creates.
#[async_trait]
pub trait TranscriptionBackend: Send + Sync {
    async fn start(
        &self,
        request: StartRequest,
        sink: Arc<dyn TranscriptionEventSink>,
    ) -> Result<StartOutcome, StartError>;
    fn status(&self, call_uuid: &str) -> TranscriptionStatus;
    async fn stop(&self, call_uuid: &str, transcription_id: &str)
        -> Result<StopOutcome, StopError>;
}

/// Consumer-owned authorization seam for a call.
///
/// A deployment supplies the decision, for example from its consent or policy
/// rules. rvoip enforces it and keeps the event stream scoped to the authorized
/// peer.
pub trait TranscriptionAuthorizer: Send + Sync {
    fn authorize(&self, principal: &AuthenticatedPrincipal, call_uuid: &str) -> bool;
}

/// Deny-all default; a deployment must supply a real authorizer.
pub struct DenyAllAuthorizer;

impl TranscriptionAuthorizer for DenyAllAuthorizer {
    fn authorize(&self, _principal: &AuthenticatedPrincipal, _call_uuid: &str) -> bool {
        false
    }
}

/// Backend adapter over the rvoip-core media-plane service.
pub struct CoreTranscriptionBackend {
    service: Arc<DualTranscriptionService>,
}

impl CoreTranscriptionBackend {
    pub fn new(service: Arc<DualTranscriptionService>) -> Arc<Self> {
        Arc::new(Self { service })
    }
}

#[async_trait]
impl TranscriptionBackend for CoreTranscriptionBackend {
    async fn start(
        &self,
        request: StartRequest,
        sink: Arc<dyn TranscriptionEventSink>,
    ) -> Result<StartOutcome, StartError> {
        self.service.start(request, sink).await
    }

    fn status(&self, call_uuid: &str) -> TranscriptionStatus {
        self.service.status(call_uuid)
    }

    async fn stop(
        &self,
        call_uuid: &str,
        transcription_id: &str,
    ) -> Result<StopOutcome, StopError> {
        self.service.stop(call_uuid, transcription_id).await
    }
}

/// Per-start sink: sends live events to the starting peer and stops sending as
/// soon as it observes the single terminal event.
struct UctpEventSink {
    tx: mpsc::Sender<UctpEnvelope>,
    active: AtomicBool,
}

impl UctpEventSink {
    fn new(tx: mpsc::Sender<UctpEnvelope>) -> Arc<Self> {
        Arc::new(Self {
            tx,
            active: AtomicBool::new(true),
        })
    }
}

impl TranscriptionEventSink for UctpEventSink {
    fn emit(&self, event: TranscriptionEvent) {
        if !self.active.load(Ordering::Acquire) {
            return;
        }
        let terminal = matches!(
            event,
            TranscriptionEvent::Ended { .. } | TranscriptionEvent::Failed { .. }
        );
        let payload = event.wire_payload();
        let envelope = UctpEnvelope::new(MessageType::Unknown(event.kind().to_string()), payload);
        // Bounded peer channel: never block the media/tap path on a slow peer.
        let _ = self.tx.try_send(envelope);
        if terminal {
            self.active.store(false, Ordering::Release);
        }
    }
}

/// UCTP `ApplicationHandler` for `media.transcription.*`.
pub struct TranscriptionProfileHandler {
    backend: Arc<dyn TranscriptionBackend>,
    authorizer: Arc<dyn TranscriptionAuthorizer>,
}

impl TranscriptionProfileHandler {
    pub fn new(
        backend: Arc<dyn TranscriptionBackend>,
        authorizer: Arc<dyn TranscriptionAuthorizer>,
    ) -> Arc<Self> {
        Arc::new(Self {
            backend,
            authorizer,
        })
    }
}

fn field<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

fn ack(payload: Value) -> UctpEnvelope {
    UctpEnvelope::new(MessageType::Ack, payload)
}

fn error(code: u16, reason: &str, current_transcription_id: Option<String>) -> UctpEnvelope {
    UctpEnvelope::new(
        MessageType::Error,
        json!({
            "code": code,
            "reason": reason,
            "current_transcription_id": current_transcription_id,
        }),
    )
}

#[async_trait]
impl ApplicationHandler for TranscriptionProfileHandler {
    fn profile(&self) -> &'static str {
        TRANSCRIPTION_PROFILE
    }

    fn required_scope(&self) -> &'static str {
        "uctp:transcription"
    }

    async fn handle(
        &self,
        context: ApplicationContext,
        request: UctpEnvelope,
    ) -> Result<UctpEnvelope, ApplicationError> {
        let op = field(&request.payload, "op").unwrap_or_default();
        let call_uuid = field(&request.payload, "call_uuid").unwrap_or_default();
        if call_uuid.is_empty() {
            return Ok(error(400, "invalid_request", None));
        }
        if !self.authorizer.authorize(&context.principal, call_uuid) {
            return Ok(error(403, "forbidden", None));
        }

        match op {
            "media.transcription.start" => {
                let Some(assignment_id) = field(&request.payload, "assignment_id") else {
                    return Ok(error(400, "invalid_request", None));
                };
                let Some(idempotency_key) = field(&request.payload, "idempotency_key") else {
                    return Ok(error(400, "invalid_request", None));
                };
                if assignment_id.is_empty() || idempotency_key.is_empty() {
                    return Ok(error(400, "invalid_request", None));
                }
                let profile_id = field(&request.payload, "profile_id").unwrap_or_default();
                let sink = UctpEventSink::new(context.outbound.clone());
                let request = StartRequest {
                    call_uuid: call_uuid.to_string(),
                    assignment_id: assignment_id.to_string(),
                    profile_id: profile_id.to_string(),
                    idempotency_key: idempotency_key.to_string(),
                    peer_closed: Some(context.closed.clone()),
                };
                match self.backend.start(request, sink).await {
                    Ok(outcome) => {
                        let transcription_id = match outcome {
                            StartOutcome::Accepted { transcription_id }
                            | StartOutcome::Existing { transcription_id } => transcription_id,
                        };
                        Ok(ack(json!({
                            "op": op,
                            "call_uuid": call_uuid,
                            "transcription_id": transcription_id.as_str(),
                            "state": "starting",
                        })))
                    }
                    Err(err) => Ok(error(
                        err.code_u16(),
                        err.reason(),
                        err.current.map(|id| id.to_string()),
                    )),
                }
            }
            "media.transcription.status" => {
                let status = self.backend.status(call_uuid);
                Ok(ack(serde_json::to_value(status).expect("status serializes")))
            }
            "media.transcription.stop" => {
                let Some(transcription_id) = field(&request.payload, "transcription_id") else {
                    return Ok(error(400, "invalid_request", None));
                };
                match self.backend.stop(call_uuid, transcription_id).await {
                    Ok(outcome) => Ok(ack(json!({
                        "op": op,
                        "call_uuid": call_uuid,
                        "transcription_id": transcription_id,
                        "stopped": outcome.stopped,
                    }))),
                    Err(StopError::NotFound) => Ok(error(404, "transcription_not_found", None)),
                    Err(StopError::NotCurrent) => Ok(error(409, "not_current", None)),
                }
            }
            _ => Ok(error(400, "unknown_op", None)),
        }
    }
}
