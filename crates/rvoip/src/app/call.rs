//! One inbound call: its identity, registry entry, admission and cleanup.
//!
//! Every admitted caller gets its own Conversation, Session, participants and
//! task. The task admits the caller, waits for the call to end and then
//! releases everything the call held in core.

use std::fmt;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use chrono::Utc;
use dashmap::DashMap;
use rvoip_core::adapter::{EndReason, InboundConnectionContext, RejectReason};
use rvoip_core::commands::InboundAction;
use rvoip_core::connection::{Direction, Transport as CoreTransport};
use rvoip_core::conversation::ConversationPolicy;
use rvoip_core::ids::{ConnectionId, ConversationId, MessageId, ParticipantId, SessionId};
use rvoip_core::message::{ContentType, Message, MessageOrigin, MessageRecipients};
use rvoip_core::session::SessionMedium;
use rvoip_core::store::{MessageFilter, PageCursor};
use rvoip_core_traits::identity::AuthenticatedPrincipal;
use tokio::sync::{watch, Mutex, OwnedSemaphorePermit};
use uuid::Uuid;

use super::{AppError, AppEvent, AppMessage, AppResult, AppState, BridgeEvidence, Transport};

/// How long one leg may take to confirm its end before cleanup moves on.
const LEG_END_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a call keeps its slot while core lets go of its last connection.
const RELEASE_WITH_SLOT: Duration = Duration::from_secs(5);
/// How long cleanup keeps trying after that. A peer that never answers a SIP
/// BYE holds its connection for the 32 second transaction timeout.
const RELEASE_LIMIT: Duration = Duration::from_secs(300);
const RELEASE_RETRY_MIN: Duration = Duration::from_millis(5);
const RELEASE_RETRY_MAX: Duration = Duration::from_secs(2);

/// Identifies one call handled by the app.
///
/// A Conversation can outlive a call and a connection can be replaced, so a
/// call has an identity of its own.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub struct CallId(Uuid);

impl CallId {
    fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl fmt::Display for CallId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "call_{}", self.0.simple())
    }
}

impl fmt::Debug for CallId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Same policy as the core ids: correlate with `Display` on purpose,
        // never through an accidental structured dump.
        formatter.write_str("CallId([redacted])")
    }
}

/// Where a call is in its life.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CallState {
    /// The caller is being accepted.
    Accepting,
    /// The caller is connected to the app.
    Active,
    /// The call is over and its resources are being released.
    Ending,
    /// The call is over and no longer counts against the call limit.
    Ended,
}

/// Why a call ended.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum CallEndReason {
    /// The caller's connection ended or failed.
    CallerLeft(EndReason),
    /// The application ended the call with [`Call::end`].
    EndedByApp(EndReason),
    /// The call's core Session was ended directly, for example by a drain.
    SessionEnded,
    /// The caller could not be accepted.
    NotAccepted,
}

impl CallEndReason {
    /// Why the call's remaining legs are told it ended.
    fn leg_reason(&self) -> EndReason {
        match self {
            Self::EndedByApp(reason) => reason.clone(),
            // How the caller failed is not news for the other legs.
            Self::CallerLeft(_) | Self::SessionEnded => EndReason::Normal,
            Self::NotAccepted => EndReason::Cancelled,
        }
    }
}

/// What the app knows about a caller.
///
/// `Debug` shows only which parts are present.
#[derive(Clone)]
pub struct CallerInfo {
    transport: Transport,
    principal: Option<AuthenticatedPrincipal>,
    context: Option<Arc<InboundConnectionContext>>,
}

impl CallerInfo {
    /// Transport the caller arrived on.
    pub fn transport(&self) -> Transport {
        self.transport
    }

    /// The caller's authenticated identity, when the listener produced one.
    pub fn principal(&self) -> Option<&AuthenticatedPrincipal> {
        self.principal.as_ref()
    }

    /// The number or name the caller dialed: the user part of the Request-URI
    /// for SIP, the routing hint for other transports.
    ///
    /// Only an authenticated caller has one. For a carrier trunk that means
    /// configuring [`SipConfig::trusted_trunk`](super::SipConfig::trusted_trunk).
    pub fn dialed_number(&self) -> Option<&str> {
        self.context
            .as_ref()?
            .routing_hint()
            .map(|hint| hint.expose_secret())
    }

    /// Everything the transport captured with the inbound call, such as the
    /// headers from [`SipConfig::capture_headers`](super::SipConfig::capture_headers).
    ///
    /// The app takes this from the orchestrator when it admits the call, so
    /// `Orchestrator::take_inbound_context` no longer returns it.
    pub fn inbound_context(&self) -> Option<&InboundConnectionContext> {
        self.context.as_deref()
    }
}

impl fmt::Debug for CallerInfo {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CallerInfo")
            .field("transport", &self.transport)
            .field("principal_present", &self.principal.is_some())
            .field("dialed_number_present", &self.dialed_number().is_some())
            .finish()
    }
}

/// How far the app has read a call's message history. The position is a page
/// and a count within it, because cursors are opaque and the last page has no
/// successor to keep.
#[derive(Clone, Default)]
struct ReadPosition {
    page: Option<PageCursor>,
    handled: usize,
}

/// One caller and everything the app holds for them.
///
/// Cloning a `Call` gives another handle to the same call. A handle stays
/// valid after the call ends; commands then return [`AppError::CallEnded`].
#[derive(Clone)]
pub struct Call {
    inner: Arc<CallInner>,
}

struct CallInner {
    id: CallId,
    conversation_id: ConversationId,
    session_id: SessionId,
    connection_id: ConnectionId,
    caller: CallerInfo,
    customer_participant: ParticipantId,
    employee_participant: ParticipantId,
    app: Arc<AppState>,
    state: watch::Sender<CallState>,
    /// Set once. The signal and the final reason are one value, so neither
    /// can be lost or seen without the other.
    end: watch::Sender<Option<CallEndReason>>,
    read_position: StdMutex<ReadPosition>,
    bridge: Mutex<Option<BridgeEvidence>>,
}

impl fmt::Debug for Call {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Call")
            .field("state", &self.state())
            .field("caller", &self.inner.caller)
            .finish()
    }
}

impl Call {
    /// This call's identity.
    pub fn id(&self) -> &CallId {
        &self.inner.id
    }

    /// The Conversation opened for this call.
    pub fn conversation_id(&self) -> &ConversationId {
        &self.inner.conversation_id
    }

    /// The Session opened for this call.
    pub fn session_id(&self) -> &SessionId {
        &self.inner.session_id
    }

    /// The caller's connection, for use with
    /// [`RvoipApp::orchestrator`](super::RvoipApp::orchestrator).
    pub fn connection_id(&self) -> &ConnectionId {
        &self.inner.connection_id
    }

    /// Who is calling.
    pub fn caller(&self) -> &CallerInfo {
        &self.inner.caller
    }

    /// Where the call is in its life.
    pub fn state(&self) -> CallState {
        *self.inner.state.borrow()
    }

    /// The employee this call is assigned to.
    pub fn assigned_employee(&self) -> &str {
        &self.inner.app.assigned_employee
    }

    /// Send a text message to the caller.
    pub async fn send_text(&self, text: impl Into<String>) -> AppResult<()> {
        self.ensure_live()?;
        let message = Message {
            id: MessageId::new(),
            conversation_id: self.inner.conversation_id.clone(),
            origin: MessageOrigin::Ai(self.inner.employee_participant.clone()),
            from_participant: self.inner.employee_participant.clone(),
            to: MessageRecipients::Participants(vec![self.inner.customer_participant.clone()]),
            direction: Direction::Outbound,
            content_type: ContentType::Text,
            body: Bytes::from(text.into()),
            attachments: vec![],
            in_reply_to: None,
            timestamp: Utc::now(),
        };
        self.inner
            .app
            .orchestrator
            .send_message_to_connection(self.inner.connection_id.clone(), message)
            .await?;
        Ok(())
    }

    /// Connect the caller to the assigned employee by voice.
    ///
    /// A call has at most one such bridge: while it exists, asking again
    /// returns the same evidence.
    pub async fn escalate_to_voice(&self) -> AppResult<BridgeEvidence> {
        self.ensure_live()?;
        let mut bridge = self.inner.bridge.lock().await;
        if let Some(existing) = bridge.as_ref() {
            return Ok(existing.clone());
        }
        let evidence = self.inner.app.escalate(self).await?;
        *bridge = Some(evidence.clone());
        Ok(evidence)
    }

    /// Wait until the call is over.
    ///
    /// This resolves as soon as the end is known. Releasing the call's
    /// resources may still be in progress; see [`Self::state`].
    ///
    /// Do not await this from an `on_message` callback. Callbacks run on the
    /// task that learns about hangups, so it would never resolve.
    pub async fn ended(&self) -> CallEndReason {
        let mut end = self.inner.end.subscribe();
        loop {
            if let Some(reason) = end.borrow_and_update().clone() {
                return reason;
            }
            // `self` owns the sender, so this cannot fail. Never spin if it
            // somehow does.
            if end.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    /// End the call: hang up on the caller, and on an employee the app rang
    /// for this call, and release everything it holds. Returns once the call
    /// has left the app and its slot is free again.
    ///
    /// Ending a call that is already over succeeds. The first reason wins.
    pub async fn end(&self, reason: EndReason) -> AppResult<()> {
        self.signal_end(CallEndReason::EndedByApp(reason));
        let mut state = self.inner.state.subscribe();
        while *state.borrow_and_update() != CallState::Ended {
            if state.changed().await.is_err() {
                break;
            }
        }
        Ok(())
    }

    pub(super) fn employee_participant(&self) -> &ParticipantId {
        &self.inner.employee_participant
    }

    pub(super) fn signal_end(&self, reason: CallEndReason) {
        self.inner.end.send_if_modified(|current| {
            if current.is_some() {
                return false;
            }
            *current = Some(reason);
            true
        });
    }

    fn is_over(&self) -> bool {
        self.inner.end.borrow().is_some()
    }

    fn ensure_live(&self) -> AppResult<()> {
        if self.is_over() {
            return Err(AppError::CallEnded);
        }
        Ok(())
    }

    /// Whether core still tracks the caller's connection.
    pub(super) fn caller_is_connected(&self) -> bool {
        self.inner
            .app
            .orchestrator
            .connection_transport(&self.inner.connection_id)
            .is_ok()
    }

    fn read_position(&self) -> MutexGuard<'_, ReadPosition> {
        self.inner
            .read_position
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Hand every message the app has not seen yet to the application, oldest
    /// first. Only the event loop calls this, so a call's messages are
    /// handled one at a time and in order.
    pub(super) async fn deliver_new_messages(&self) {
        loop {
            let position = self.read_position().clone();
            let page = match self
                .inner
                .app
                .orchestrator
                .list_messages(
                    self.inner.conversation_id.clone(),
                    MessageFilter::default(),
                    position.page,
                )
                .await
            {
                Ok(page) => page,
                Err(error) => {
                    tracing::warn!(call_id = %self.inner.id, %error, "failed to read call messages");
                    return;
                }
            };
            for message in page.messages.into_iter().skip(position.handled) {
                // Counted first: a message whose handler fails is not retried.
                self.read_position().handled += 1;
                if self.is_over() {
                    return;
                }
                if message.direction != Direction::Inbound {
                    continue;
                }
                let message_id = message.id.clone();
                if let Err(error) = self.handle_message(message).await {
                    tracing::warn!(
                        call_id = %self.inner.id,
                        %message_id,
                        %error,
                        "failed to handle inbound app message"
                    );
                }
            }
            let Some(next) = page.next else { return };
            *self.read_position() = ReadPosition {
                page: Some(next),
                handled: 0,
            };
        }
    }

    async fn handle_message(&self, message: Message) -> AppResult<()> {
        let app = &self.inner.app;
        let text = String::from_utf8_lossy(&message.body).into_owned();
        app.emit(AppEvent::MessageReceived {
            conversation_id: self.inner.conversation_id.clone(),
            message_id: message.id.clone(),
            text: text.clone(),
        });
        if text.trim().eq_ignore_ascii_case(&app.escalation_command) {
            if let Err(error) = self.escalate_to_voice().await {
                let _ = self
                    .send_text(format!(
                        "Voice escalation failed for {}: {error}",
                        app.assigned_employee
                    ))
                    .await;
            }
            return Ok(());
        }
        (app.message_handler)(
            self.clone(),
            AppMessage {
                message_id: message.id,
                conversation_id: self.inner.conversation_id.clone(),
                text,
            },
        )
        .await
    }

    /// End every leg and close the call's Session and Conversation.
    async fn close(&self) {
        self.inner.state.send_replace(CallState::Ending);
        let orchestrator = &self.inner.app.orchestrator;
        let reason = self
            .inner
            .end
            .borrow()
            .as_ref()
            .map_or(EndReason::Normal, CallEndReason::leg_reason);
        let ended_legs = match orchestrator
            .end_session_bounded(
                self.inner.session_id.clone(),
                reason.clone(),
                LEG_END_TIMEOUT,
            )
            .await
        {
            Ok(report) => !report.connections.is_empty(),
            Err(error) => {
                tracing::warn!(call_id = %self.inner.id, %error, "failed to end call session");
                false
            }
        };
        if !ended_legs {
            // The Session was already over. Ending a Session directly leaves
            // its connections up, so hang up on whoever is still there.
            self.end_remaining_legs(reason).await;
        }
        if let Err(error) = orchestrator
            .close_conversation(self.inner.conversation_id.clone(), true)
            .await
        {
            tracing::warn!(call_id = %self.inner.id, %error, "failed to close call conversation");
        }
    }

    async fn end_remaining_legs(&self, reason: EndReason) {
        let orchestrator = &self.inner.app.orchestrator;
        let legs: Vec<ConnectionId> = orchestrator
            .session(&self.inner.session_id)
            .map(|session| {
                let session = session.read().unwrap_or_else(PoisonError::into_inner);
                session.connections.keys().cloned().collect()
            })
            .unwrap_or_default();
        for leg in legs {
            if orchestrator.connection_transport(&leg).is_err() {
                continue;
            }
            let ended = tokio::time::timeout(
                LEG_END_TIMEOUT,
                orchestrator.end_connection(leg.clone(), reason.clone()),
            )
            .await;
            if !matches!(ended, Ok(Ok(()))) && orchestrator.connection_transport(&leg).is_ok() {
                tracing::warn!(
                    call_id = %self.inner.id,
                    connection_id = %leg,
                    "call leg did not end cleanly"
                );
            }
        }
    }
}

/// Finds live calls. Each lookup touches one shard of one map, and no lock is
/// held across an `await`.
#[derive(Default)]
pub(super) struct CallRegistry {
    by_id: DashMap<CallId, Call>,
    by_connection: DashMap<ConnectionId, Call>,
    by_conversation: DashMap<ConversationId, Call>,
    by_session: DashMap<SessionId, Call>,
}

impl CallRegistry {
    fn insert(&self, call: &Call) {
        let inner = &call.inner;
        self.by_connection
            .insert(inner.connection_id.clone(), call.clone());
        self.by_conversation
            .insert(inner.conversation_id.clone(), call.clone());
        self.by_session
            .insert(inner.session_id.clone(), call.clone());
        self.by_id.insert(inner.id, call.clone());
    }

    fn remove(&self, call: &Call) {
        let inner = &call.inner;
        self.by_id.remove(&inner.id);
        self.by_session.remove(&inner.session_id);
        self.by_conversation.remove(&inner.conversation_id);
        self.by_connection.remove(&inner.connection_id);
    }

    pub(super) fn get(&self, id: &CallId) -> Option<Call> {
        self.by_id.get(id).map(|entry| entry.value().clone())
    }

    pub(super) fn all(&self) -> Vec<Call> {
        self.by_id
            .iter()
            .map(|entry| entry.value().clone())
            .collect()
    }

    pub(super) fn len(&self) -> usize {
        self.by_id.len()
    }

    pub(super) fn by_connection(&self, id: &ConnectionId) -> Option<Call> {
        self.by_connection
            .get(id)
            .map(|entry| entry.value().clone())
    }

    pub(super) fn by_conversation(&self, id: &ConversationId) -> Option<Call> {
        self.by_conversation
            .get(id)
            .map(|entry| entry.value().clone())
    }

    pub(super) fn by_session(&self, id: &SessionId) -> Option<Call> {
        self.by_session.get(id).map(|entry| entry.value().clone())
    }
}

/// Owns a call's slot and registry entry, so both are returned even if the
/// call's task is cancelled or panics. If that happens before cleanup, the
/// guard starts the cleanup itself.
struct CallGuard {
    call: Call,
    slot: Option<OwnedSemaphorePermit>,
    cleanup_started: bool,
}

impl CallGuard {
    /// Hang up, release the call from core and give its slot back.
    async fn clean_up(mut self) {
        self.cleanup_started = true;
        let call = self.call.clone();
        let app = &call.inner.app;
        let conversation_id = &call.inner.conversation_id;
        call.close().await;
        let released = release(app, conversation_id, RELEASE_WITH_SLOT).await;
        drop(self);
        if !released && !release(app, conversation_id, RELEASE_LIMIT).await {
            tracing::error!(
                call_id = %call.inner.id,
                %conversation_id,
                "gave up releasing an ended call; core still holds its connection"
            );
        }
    }
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        self.call.signal_end(CallEndReason::SessionEnded);
        if !self.cleanup_started {
            // No runtime means the process is going away, and core with it.
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let guard = Self {
                    call: self.call.clone(),
                    slot: self.slot.take(),
                    cleanup_started: true,
                };
                runtime.spawn(guard.clean_up());
                return;
            }
        }
        let inner = &self.call.inner;
        // The slot goes back first: whoever sees the call gone can rely on it.
        drop(self.slot.take());
        inner.app.calls.remove(&self.call);
        inner.state.send_replace(CallState::Ended);
    }
}

/// Start one inbound connection's own task. This never waits, so a slow caller
/// cannot delay the next one.
pub(super) fn admit(app: &Arc<AppState>, connection_id: ConnectionId) {
    let app = Arc::clone(app);
    let slot = if app.is_draining() {
        None
    } else {
        Arc::clone(&app.call_slots).try_acquire_owned().ok()
    };
    tokio::spawn(async move {
        match slot {
            Some(slot) => run(app, connection_id, slot).await,
            None => {
                let unavailable = RejectReason::ServiceUnavailable {
                    retry_after_secs: None,
                };
                reject(&app, connection_id, unavailable).await;
            }
        }
    });
}

async fn run(app: Arc<AppState>, connection_id: ConnectionId, slot: OwnedSemaphorePermit) {
    let transport = match caller_transport(&app, &connection_id) {
        Ok(transport) => transport,
        Err(reason) => return reject(&app, connection_id, reason).await,
    };
    let call = match open(&app, connection_id.clone(), transport).await {
        Ok(call) => call,
        Err(error) => {
            tracing::warn!(%connection_id, %error, "failed to open a call");
            return reject(&app, connection_id, RejectReason::ServerError).await;
        }
    };
    // Registered before the caller is accepted, so no lifecycle event that
    // follows acceptance can miss the call.
    app.calls.insert(&call);
    let guard = CallGuard {
        call: call.clone(),
        slot: Some(slot),
        cleanup_started: false,
    };

    let accepted = app
        .orchestrator
        .route_inbound_connection(
            connection_id.clone(),
            InboundAction::Accept {
                session_id: call.inner.session_id.clone(),
                participant_id: call.inner.customer_participant.clone(),
            },
        )
        .await;
    match accepted {
        Ok(()) => {
            call.inner.state.send_replace(CallState::Active);
            announce(&call);
            #[cfg(test)]
            assert!(
                !app.panic_after_accept
                    .load(std::sync::atomic::Ordering::SeqCst),
                "requested by the test"
            );
            call.ended().await;
        }
        Err(error) => {
            // The caller may have cancelled or disconnected meanwhile.
            tracing::warn!(%connection_id, %error, "failed to accept a call");
            call.signal_end(CallEndReason::NotAccepted);
            reject(&app, connection_id, RejectReason::ServerError).await;
        }
    }

    guard.clean_up().await;
}

/// Decide whether a caller may use the transport it arrived on.
fn caller_transport(
    app: &AppState,
    connection_id: &ConnectionId,
) -> Result<Transport, RejectReason> {
    let transport = match app.orchestrator.connection_transport(connection_id) {
        Ok(CoreTransport::Sip) => Transport::Sip,
        Ok(CoreTransport::WebRtc) => Transport::WebRtc,
        _ => return Err(RejectReason::NotAcceptable),
    };
    if !app.customers.allows(transport) {
        return Err(RejectReason::Forbidden);
    }
    Ok(transport)
}

/// Open the Conversation and Session for one caller. On failure nothing is
/// left behind.
async fn open(
    app: &Arc<AppState>,
    connection_id: ConnectionId,
    transport: Transport,
) -> AppResult<Call> {
    let orchestrator = &app.orchestrator;
    let principal = orchestrator.connection_principal(&connection_id).ok();
    let context = principal
        .as_ref()
        .and_then(|principal| {
            orchestrator
                .take_inbound_context(&connection_id, principal)
                .ok()
        })
        .flatten()
        .map(Arc::new);

    let conversation_id = orchestrator
        .open_conversation(
            app.tenant_id.clone(),
            ConversationPolicy::default(),
            [
                (
                    "assigned_employee".to_string(),
                    app.assigned_employee.clone(),
                ),
                ("app_layer".to_string(), "rvoip::app".to_string()),
            ]
            .into(),
        )
        .await?;
    let session_id = match orchestrator
        .start_session(conversation_id.clone(), SessionMedium::Mixed, vec![])
        .await
    {
        Ok(session_id) => session_id,
        Err(error) => {
            let _ = orchestrator
                .close_conversation(conversation_id.clone(), true)
                .await;
            release(app, &conversation_id, RELEASE_WITH_SLOT).await;
            return Err(error.into());
        }
    };
    Ok(Call {
        inner: Arc::new(CallInner {
            id: CallId::new(),
            conversation_id,
            session_id,
            connection_id,
            caller: CallerInfo {
                transport,
                principal,
                context,
            },
            customer_participant: ParticipantId::new(),
            employee_participant: ParticipantId::new(),
            app: Arc::clone(app),
            state: watch::Sender::new(CallState::Accepting),
            end: watch::Sender::new(None),
            read_position: StdMutex::default(),
            bridge: Mutex::new(None),
        }),
    })
}

fn announce(call: &Call) {
    let inner = &call.inner;
    let app = &inner.app;
    app.emit(AppEvent::InboundCallAccepted {
        connection_id: inner.connection_id.clone(),
        transport: inner.caller.transport,
    });
    app.emit(AppEvent::ConversationStarted {
        conversation_id: inner.conversation_id.clone(),
        assigned_employee: app.assigned_employee.clone(),
    });
    app.emit(AppEvent::AssignmentChanged {
        conversation_id: inner.conversation_id.clone(),
        assigned_employee: app.assigned_employee.clone(),
    });
}

async fn reject(app: &AppState, connection_id: ConnectionId, reason: RejectReason) {
    if let Err(error) = app
        .orchestrator
        .route_inbound_connection(connection_id.clone(), InboundAction::Reject { reason })
        .await
    {
        // Normal when the caller has already gone.
        tracing::debug!(%connection_id, %error, "inbound connection was not rejected");
    }
}

/// Release a closed Conversation from core, then delete its messages.
///
/// Core refuses while a connection or a message write still refers to the
/// Conversation, which is normal for a moment after the legs end, so this
/// retries. Deleting after the release is what keeps a late message from
/// bringing the history back.
async fn release(app: &AppState, conversation_id: &ConversationId, limit: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    let mut retry = RELEASE_RETRY_MIN;
    while let Err(error) = app
        .orchestrator
        .release_closed_conversation(conversation_id)
    {
        if tokio::time::Instant::now() >= deadline {
            tracing::debug!(%conversation_id, %error, "call history is still in use");
            return false;
        }
        tokio::time::sleep(retry).await;
        retry = (retry * 2).min(RELEASE_RETRY_MAX);
    }
    if let Err(error) = app
        .orchestrator
        .delete_conversation_messages(conversation_id)
        .await
    {
        tracing::warn!(%conversation_id, %error, "failed to delete call messages");
    }
    true
}
