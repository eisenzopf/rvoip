//! UCTP boundary tests for `media.transcription.*`.
//!
//! Two real `UctpCoordinator` instances (one per authenticated peer) share one
//! [`TranscriptionProfileHandler`]. The backend is a deterministic fake so the
//! test focuses on the real boundary: auth -> principal -> authorization ->
//! per-peer outbound routing. Media-plane wiring is covered by
//! `rvoip-core/tests/bridge_pump.rs` against a real `Orchestrator`.

use async_trait::async_trait;
use rvoip_auth_core::{AuthenticatedPrincipal, BearerAuthError, BearerValidator};
use rvoip_core::identity::IdentityAssurance;
use rvoip_core::transcription::{
    StartError, StartOutcome, StartRequest, StopError, StopOutcome, TranscriptionEvent,
    TranscriptionEventSink, TranscriptionStatus,
};
use rvoip_uctp::transcription::{
    TranscriptionAuthorizer, TranscriptionBackend, TranscriptionProfileHandler,
    TRANSCRIPTION_PROFILE,
};
use rvoip_uctp::{
    application::ApplicationHandler,
    envelope::UctpEnvelope,
    payloads::auth,
    state::{UctpCoordinator, UctpCoordinatorCaps, ENVELOPE_CHANNEL_CAP},
    types::MessageType,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

// ---------------------------------------------------------------------------
// Auth: two distinct principals on the same server
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct TokenValidator {
    subjects: HashMap<String, String>,
}

impl TokenValidator {
    fn new() -> Arc<Self> {
        let mut subjects = HashMap::new();
        subjects.insert("token-alpha".to_string(), "alpha".to_string());
        subjects.insert("token-beta".to_string(), "beta".to_string());
        Arc::new(Self { subjects })
    }
}

#[async_trait]
impl BearerValidator for TokenValidator {
    async fn validate(&self, token: &str) -> Result<IdentityAssurance, BearerAuthError> {
        if self.subjects.contains_key(token) {
            Ok(IdentityAssurance::Anonymous)
        } else {
            Err(BearerAuthError::Invalid("unknown token".into()))
        }
    }

    async fn validate_principal(
        &self,
        token: &str,
    ) -> Result<AuthenticatedPrincipal, BearerAuthError> {
        let subject = self
            .subjects
            .get(token)
            .ok_or_else(|| BearerAuthError::Invalid("unknown token".into()))?;
        let mut principal = AuthenticatedPrincipal::anonymous();
        principal.subject = subject.clone();
        principal.tenant = Some("test".into());
        principal.scopes = vec!["uctp:transcription".into()];
        Ok(principal)
    }
}

// ---------------------------------------------------------------------------
// Authorization seam: each call is open to one subject
// ---------------------------------------------------------------------------

struct CallAuthorizer {
    call_subject: HashMap<String, String>,
}

impl CallAuthorizer {
    fn new() -> Arc<Self> {
        let mut call_subject = HashMap::new();
        call_subject.insert("call-alpha".to_string(), "alpha".to_string());
        call_subject.insert("call-beta".to_string(), "beta".to_string());
        Arc::new(Self { call_subject })
    }
}

impl TranscriptionAuthorizer for CallAuthorizer {
    fn authorize(&self, principal: &AuthenticatedPrincipal, call_uuid: &str) -> bool {
        self.call_subject.get(call_uuid) == Some(&principal.subject)
    }
}

// ---------------------------------------------------------------------------
// Deterministic backend
// ---------------------------------------------------------------------------

#[derive(Default)]
struct BackendInner {
    by_call: HashMap<String, FakeSession>,
    by_idem: HashMap<String, rvoip_core::ids::TranscriptionId>,
}

struct FakeSession {
    transcription_id: rvoip_core::ids::TranscriptionId,
    sink: Arc<dyn TranscriptionEventSink>,
    state: String,
    last_seq: u64,
}

#[derive(Default)]
struct FakeBackend {
    inner: Arc<Mutex<BackendInner>>,
    /// When set, `start` does not return after it creates its run. This models
    /// the handler future being dropped by `application_handler_timeout`.
    pend_after_start: AtomicBool,
}

impl FakeBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn hold_handler_after_start(&self) {
        self.pend_after_start.store(true, Ordering::SeqCst);
    }

    fn emit(&self, call_uuid: &str, event: TranscriptionEvent) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(session) = inner.by_call.get_mut(call_uuid) {
            session.last_seq = event.seq();
            session.sink.emit(event);
        }
    }
}

/// End a run once with `reason`, as the contract for `peer_closed` requires.
fn end_run(inner: &Mutex<BackendInner>, call_uuid: &str, reason: &str) {
    let mut inner = inner.lock().unwrap();
    let Some(session) = inner.by_call.get_mut(call_uuid) else {
        return;
    };
    if session.state == "ended" {
        return;
    }
    session.state = "ended".into();
    let seq = session.last_seq + 1;
    session.last_seq = seq;
    session.sink.emit(TranscriptionEvent::Ended {
        call_uuid: call_uuid.to_string(),
        transcription_id: session.transcription_id.clone(),
        seq,
        reason: reason.into(),
    });
}

#[async_trait]
impl TranscriptionBackend for FakeBackend {
    async fn start(
        &self,
        request: StartRequest,
        sink: Arc<dyn TranscriptionEventSink>,
    ) -> Result<StartOutcome, StartError> {
        // The lock is scoped to this block so no guard is held across the await.
        let accepted = {
            let mut inner = self.inner.lock().unwrap();
            if let Some(tid) = inner.by_idem.get(&request.idempotency_key) {
                return Ok(StartOutcome::Existing {
                    transcription_id: tid.clone(),
                });
            }
            let tid = rvoip_core::ids::TranscriptionId::new();
            inner
                .by_idem
                .insert(request.idempotency_key.clone(), tid.clone());
            inner.by_call.insert(
                request.call_uuid.clone(),
                FakeSession {
                    transcription_id: tid.clone(),
                    sink: Arc::clone(&sink),
                    state: "running".into(),
                    last_seq: 1,
                },
            );
            // Attach the peer-close watcher in the same step that creates the run,
            // as the backend contract requires.
            if let Some(closed) = request.peer_closed.clone() {
                let shared = Arc::clone(&self.inner);
                let call_uuid = request.call_uuid.clone();
                tokio::spawn(async move {
                    closed.cancelled().await;
                    end_run(&shared, &call_uuid, "peer_closed");
                });
            }
            sink.emit(TranscriptionEvent::Started {
                call_uuid: request.call_uuid.clone(),
                transcription_id: tid.clone(),
                seq: 1,
            });
            Ok(StartOutcome::Accepted {
                transcription_id: tid,
            })
        }?;
        if self.pend_after_start.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        Ok(accepted)
    }

    fn status(&self, call_uuid: &str) -> TranscriptionStatus {
        let inner = self.inner.lock().unwrap();
        match inner.by_call.get(call_uuid) {
            Some(session) => TranscriptionStatus {
                call_uuid: call_uuid.to_string(),
                state: session.state.clone(),
                transcription_id: Some(session.transcription_id.to_string()),
                last_seq: session.last_seq,
                reason: None,
            },
            None => TranscriptionStatus {
                call_uuid: call_uuid.to_string(),
                state: "idle".into(),
                transcription_id: None,
                last_seq: 0,
                reason: None,
            },
        }
    }

    async fn stop(
        &self,
        call_uuid: &str,
        transcription_id: &str,
    ) -> Result<StopOutcome, StopError> {
        let mut inner = self.inner.lock().unwrap();
        let Some(session) = inner.by_call.get_mut(call_uuid) else {
            return Err(StopError::NotFound);
        };
        if session.transcription_id.as_str() != transcription_id {
            return Err(StopError::NotCurrent);
        }
        if session.state == "ended" {
            return Ok(StopOutcome { stopped: false });
        }
        session.state = "ended".into();
        let seq = session.last_seq + 1;
        session.last_seq = seq;
        session.sink.emit(TranscriptionEvent::Ended {
            call_uuid: call_uuid.to_string(),
            transcription_id: session.transcription_id.clone(),
            seq,
            reason: "stopped".into(),
        });
        Ok(StopOutcome { stopped: true })
    }
}

// ---------------------------------------------------------------------------
// Coordinator harness
// ---------------------------------------------------------------------------

fn coordinator(
    handler: Arc<dyn ApplicationHandler>,
    validator: Arc<dyn BearerValidator>,
) -> (
    Arc<UctpCoordinator>,
    mpsc::Sender<UctpEnvelope>,
    mpsc::Receiver<UctpEnvelope>,
) {
    coordinator_with_caps(handler, validator, UctpCoordinatorCaps::default())
}

fn coordinator_with_caps(
    handler: Arc<dyn ApplicationHandler>,
    validator: Arc<dyn BearerValidator>,
    caps: UctpCoordinatorCaps,
) -> (
    Arc<UctpCoordinator>,
    mpsc::Sender<UctpEnvelope>,
    mpsc::Receiver<UctpEnvelope>,
) {
    let (input, in_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let (output, out_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let (events, _events_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let coordinator = UctpCoordinator::start_full_with_caps(
        "websocket",
        in_rx,
        output,
        events,
        validator,
        Arc::new(rvoip_uctp::state::default_v0_descriptor()),
        rvoip_uctp::state::rejecting_handler(),
        caps,
    );
    coordinator.set_application_handler(handler);
    (coordinator, input, out_rx)
}

async fn receive(output: &mut mpsc::Receiver<UctpEnvelope>) -> UctpEnvelope {
    tokio::time::timeout(Duration::from_secs(3), output.recv())
        .await
        .expect("reply within 3 s")
        .expect("output open")
}

async fn authenticate(
    input: &mpsc::Sender<UctpEnvelope>,
    output: &mut mpsc::Receiver<UctpEnvelope>,
    token: &str,
) {
    input
        .send(UctpEnvelope::new(
            MessageType::AuthHello,
            serde_json::to_value(auth::AuthHello {
                device: auth::Device {
                    id: format!("dev_{token}"),
                    kind: "desktop".into(),
                    platform: "test".into(),
                    sdk_version: "test/1".into(),
                },
                auth_methods: vec!["bearer".into()],
                capabilities: json!({}),
            })
            .unwrap(),
        ))
        .await
        .unwrap();
    let challenge = receive(output).await;
    assert_eq!(challenge.msg_type, MessageType::AuthChallenge);
    let mut response = UctpEnvelope::new(
        MessageType::AuthResponse,
        serde_json::to_value(auth::AuthResponse {
            method: "bearer".into(),
            credential: token.into(),
            actor_token: None,
        })
        .unwrap(),
    );
    response.in_reply_to = Some(challenge.id);
    input.send(response).await.unwrap();
    assert_eq!(receive(output).await.msg_type, MessageType::AuthSession);
}

fn command(payload: Value) -> UctpEnvelope {
    let mut payload = payload;
    payload["profile"] = Value::String(TRANSCRIPTION_PROFILE.to_string());
    UctpEnvelope::new(MessageType::MessageSend, payload)
}

fn start_command(call: &str, assignment: &str, key: &str) -> UctpEnvelope {
    command(json!({
        "op": "media.transcription.start",
        "call_uuid": call,
        "assignment_id": assignment,
        "profile_id": "p1",
        "idempotency_key": key,
    }))
}

fn status_command(call: &str) -> UctpEnvelope {
    command(json!({ "op": "media.transcription.status", "call_uuid": call }))
}

fn stop_command(call: &str, tid: &str) -> UctpEnvelope {
    command(json!({
        "op": "media.transcription.stop",
        "call_uuid": call,
        "transcription_id": tid,
    }))
}

/// Read until an envelope with the given predicate arrives (draining any
/// interleaved events), bounded by a timeout.
async fn receive_until(
    output: &mut mpsc::Receiver<UctpEnvelope>,
    predicate: impl Fn(&UctpEnvelope) -> bool,
) -> UctpEnvelope {
    for _ in 0..16 {
        let envelope = receive(output).await;
        if predicate(&envelope) {
            return envelope;
        }
    }
    panic!("expected envelope not seen");
}

/// Reply and `started` event are independent; either may arrive first.
async fn collect_start(output: &mut mpsc::Receiver<UctpEnvelope>) -> (UctpEnvelope, UctpEnvelope) {
    let mut ack = None;
    let mut started = None;
    for _ in 0..16 {
        let envelope = receive(output).await;
        if envelope.msg_type == MessageType::Ack && ack.is_none() {
            ack = Some(envelope);
        } else if event_name(&envelope) == Some("media.transcription.started") && started.is_none()
        {
            started = Some(envelope);
        }
        if ack.is_some() && started.is_some() {
            break;
        }
    }
    (ack.expect("start ack"), started.expect("started event"))
}

/// `ended` event and stop ack are independent; either may arrive first.
async fn collect_stop(output: &mut mpsc::Receiver<UctpEnvelope>) -> (UctpEnvelope, UctpEnvelope) {
    let mut ended = None;
    let mut ack = None;
    for _ in 0..16 {
        let envelope = receive(output).await;
        if event_name(&envelope) == Some("media.transcription.ended") && ended.is_none() {
            ended = Some(envelope);
        } else if envelope.msg_type == MessageType::Ack && ack.is_none() {
            ack = Some(envelope);
        }
        if ended.is_some() && ack.is_some() {
            break;
        }
    }
    (ended.expect("ended event"), ack.expect("stop ack"))
}

fn event_name(envelope: &UctpEnvelope) -> Option<&str> {
    match &envelope.msg_type {
        MessageType::Unknown(name) => Some(name.as_str()),
        _ => None,
    }
}

fn reply_tid(envelope: &UctpEnvelope) -> String {
    envelope
        .payload
        .get("transcription_id")
        .and_then(Value::as_str)
        .expect("transcription_id in reply")
        .to_string()
}

#[tokio::test]
async fn isolation_authorization_retry_status_stop_and_late_output() {
    let backend = FakeBackend::new();
    let handler = TranscriptionProfileHandler::new(
        backend.clone() as Arc<dyn TranscriptionBackend>,
        CallAuthorizer::new() as Arc<dyn TranscriptionAuthorizer>,
    );
    let validator = TokenValidator::new();
    let (_coord_a, input_a, mut out_a) = coordinator(
        handler.clone() as Arc<dyn ApplicationHandler>,
        validator.clone(),
    );
    let (_coord_b, input_b, mut out_b) = coordinator(
        handler as Arc<dyn ApplicationHandler>,
        validator as Arc<dyn BearerValidator>,
    );
    authenticate(&input_a, &mut out_a, "token-alpha").await;
    authenticate(&input_b, &mut out_b, "token-beta").await;

    // A (subject alpha) starts a transcription; the reply is ack + starting.
    input_a
        .send(start_command("call-alpha", "as-1", "key-1"))
        .await
        .unwrap();
    let (reply, started) = collect_start(&mut out_a).await;
    let tid = reply_tid(&reply);
    assert_eq!(reply.payload["state"], "starting");
    // The started event is delivered to the starter, not broadcast.
    assert_eq!(started.payload["call_uuid"], "call-alpha");

    // The other authenticated peer (subject beta) receives nothing for this
    // call, and its own start for alpha is refused by the call authorizer.
    assert!(
        tokio::time::timeout(Duration::from_millis(200), out_b.recv())
            .await
            .is_err(),
        "events must not be broadcast to another authenticated client"
    );
    input_b
        .send(start_command("call-alpha", "as-1", "key-b"))
        .await
        .unwrap();
    let forbidden = receive_until(&mut out_b, |envelope| {
        envelope.msg_type == MessageType::Error
    })
    .await;
    assert_eq!(forbidden.payload["code"], 403);
    assert_eq!(forbidden.payload["reason"], "forbidden");

    // Retry with the same key returns the same id.
    input_a
        .send(start_command("call-alpha", "as-1", "key-1"))
        .await
        .unwrap();
    let retry = receive_until(&mut out_a, |envelope| envelope.msg_type == MessageType::Ack).await;
    assert_eq!(reply_tid(&retry), tid);

    // Status reflects the running session.
    input_a.send(status_command("call-alpha")).await.unwrap();
    let status = receive_until(&mut out_a, |envelope| envelope.msg_type == MessageType::Ack).await;
    assert_eq!(status.payload["state"], "running");
    assert_eq!(status.payload["transcription_id"], tid);

    // A live partial reaches only the starter.
    backend.emit(
        "call-alpha",
        TranscriptionEvent::Partial(rvoip_core::transcription::TranscriptSegment {
            call_uuid: "call-alpha".into(),
            transcription_id: rvoip_core::ids::TranscriptionId::from_string(tid.clone()),
            seq: 2,
            speaker: rvoip_core::transcription::Speaker::Customer,
            segment_id: 1,
            revision: 0,
            text: "hello".into(),
            timing: None,
        }),
    );
    let partial = receive_until(&mut out_a, |envelope| {
        event_name(envelope) == Some("media.transcription.partial")
    })
    .await;
    assert_eq!(partial.payload["speaker"], "customer");
    assert!(
        tokio::time::timeout(Duration::from_millis(200), out_b.recv())
            .await
            .is_err(),
        "partial text must not leak to the other client"
    );

    // Stop is idempotent and emits exactly one terminal; late output is dropped.
    input_a
        .send(stop_command("call-alpha", &tid))
        .await
        .unwrap();
    let (ended, stopped) = collect_stop(&mut out_a).await;
    assert_eq!(ended.payload["transcription_id"], tid);
    assert_eq!(stopped.payload["stopped"], true);

    backend.emit(
        "call-alpha",
        TranscriptionEvent::Final(rvoip_core::transcription::TranscriptSegment {
            call_uuid: "call-alpha".into(),
            transcription_id: rvoip_core::ids::TranscriptionId::from_string(tid.clone()),
            seq: 4,
            speaker: rvoip_core::transcription::Speaker::Customer,
            segment_id: 1,
            revision: 1,
            text: "late".into(),
            timing: None,
        }),
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(200), out_a.recv())
            .await
            .is_err(),
        "no output after the single terminal"
    );

    input_a
        .send(stop_command("call-alpha", &tid))
        .await
        .unwrap();
    let repeat = receive_until(&mut out_a, |envelope| envelope.msg_type == MessageType::Ack).await;
    assert_eq!(repeat.payload["stopped"], false);
}

#[tokio::test]
async fn peer_disconnect_stops_the_transcription_it_started() {
    let backend = FakeBackend::new();
    let handler = TranscriptionProfileHandler::new(
        backend.clone() as Arc<dyn TranscriptionBackend>,
        CallAuthorizer::new() as Arc<dyn TranscriptionAuthorizer>,
    );
    let (coord, input, mut output) = coordinator(
        handler as Arc<dyn ApplicationHandler>,
        TokenValidator::new() as Arc<dyn BearerValidator>,
    );
    authenticate(&input, &mut output, "token-alpha").await;

    input
        .send(start_command("call-alpha", "as-drop", "key-drop"))
        .await
        .unwrap();
    let (reply, started) = collect_start(&mut output).await;
    assert_eq!(reply.payload["state"], "starting");
    assert_eq!(started.payload["call_uuid"], "call-alpha");
    assert_eq!(backend.status("call-alpha").state, "running");

    // The starting peer disconnects: closing its input ends the connection.
    drop(input);
    drop(output);
    tokio::time::timeout(Duration::from_secs(3), async {
        while backend.status("call-alpha").state != "ended" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the transcription the peer started stops when the peer disconnects");
    drop(coord);
}

#[tokio::test]
async fn handler_dropped_after_start_still_ends_the_run_on_peer_close() {
    let backend = FakeBackend::new();
    backend.hold_handler_after_start();
    let handler = TranscriptionProfileHandler::new(
        backend.clone() as Arc<dyn TranscriptionBackend>,
        CallAuthorizer::new() as Arc<dyn TranscriptionAuthorizer>,
    );
    let mut caps = UctpCoordinatorCaps::default();
    caps.application_handler_timeout = Duration::from_millis(200);
    let (coord, input, mut output) = coordinator_with_caps(
        handler as Arc<dyn ApplicationHandler>,
        TokenValidator::new() as Arc<dyn BearerValidator>,
        caps,
    );
    authenticate(&input, &mut output, "token-alpha").await;

    input
        .send(start_command("call-alpha", "as-hold", "key-hold"))
        .await
        .unwrap();
    // The coordinator drops the handler future on timeout and answers 504.
    let timeout = receive_until(&mut output, |envelope| {
        envelope.payload.get("code") == Some(&json!(504))
    })
    .await;
    assert_eq!(timeout.msg_type, MessageType::Error);
    // The run was created before the handler stopped, so it is running.
    assert_eq!(backend.status("call-alpha").state, "running");

    // Its peer closes after the handler was dropped: the run still ends.
    drop(input);
    drop(output);
    tokio::time::timeout(Duration::from_secs(3), async {
        while backend.status("call-alpha").state != "ended" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a run created before its handler was dropped still ends on peer close");
    drop(coord);
}
