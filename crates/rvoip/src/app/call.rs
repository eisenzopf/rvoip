//! One inbound call: its identity, registry entry, admission and cleanup.
//!
//! Every admitted caller gets its own Conversation, Session, participants and
//! task. The task admits the caller, runs the application's handler and then
//! releases everything the call held in core. The app's event loops only
//! signal a call; they never wait for one.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::pin;
use std::sync::{Arc, PoisonError};
use std::task::Poll;
use std::time::Duration;

use bytes::Bytes;
use chrono::Utc;
use dashmap::DashMap;
use rvoip_core::adapter::{EndReason, InboundConnectionContext, RejectReason};
use rvoip_core::commands::InboundAction;
use rvoip_core::connection::{Direction, Transport as CoreTransport};
use rvoip_core::conversation::ConversationPolicy;
use rvoip_core::error::RvoipError;
use rvoip_core::ids::{
    ConnectionId, ConversationId, MessageId, ParticipantId, SessionId, TenantId,
};
use rvoip_core::inbound_admission::InboundAdmission;
use rvoip_core::message::{ContentType, Message, MessageOrigin, MessageRecipients};
use rvoip_core::orchestrator::Orchestrator;
use rvoip_core::session::{SessionMedium, SessionState};
use rvoip_core::store::{MessageFilter, PageCursor};
use rvoip_core_traits::identity::AuthenticatedPrincipal;
use tokio::sync::{watch, Mutex, Notify, OwnedSemaphorePermit};
use uuid::Uuid;

use super::agent::{AgentEndReason, ConnectedAgent};
use super::control::Controls;
use super::leg::Legs;
use super::routing::{self, CallDecision, IncomingCall};
use super::uctp::Seat;
use super::{
    AppError, AppEventKind, AppMessage, AppResult, AppState, CallHandler, CallSetup, ConnectedLeg,
    LegEndReason, MessageHandler, RejectCause, Transport,
};

/// How long one leg may take to confirm its end before cleanup moves on.
const LEG_END_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a call keeps its slot while core lets go of its last connection.
const RELEASE_WITH_SLOT: Duration = Duration::from_secs(5);
/// How long cleanup keeps trying after that. A peer that never answers a SIP
/// BYE holds its connection for the 32 second transaction timeout.
pub(super) const RELEASE_LIMIT: Duration = Duration::from_secs(300);
const RELEASE_RETRY_MIN: Duration = Duration::from_millis(5);
const RELEASE_RETRY_MAX: Duration = Duration::from_secs(2);
/// How long to wait before reading messages again after the store failed.
const MESSAGE_RETRY: Duration = Duration::from_secs(1);

tokio::task_local! {
    /// The call whose handler is running.
    static HANDLING: CallId;
}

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
    /// The caller is being accepted, or the person called is being rung.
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
    /// The application ended the call with [`Call::end`], or its handler
    /// returned.
    EndedByApp(EndReason),
    /// The call's handler returned an error or panicked.
    HandlerFailed,
    /// The call's core Session was ended directly, for example by a drain or
    /// `Orchestrator::end_session`. This holds when that end hung up the
    /// caller too; a caller who hung up first is [`Self::CallerLeft`].
    SessionEnded,
    /// The caller could not be accepted, or the person called did not answer.
    NotAccepted,
    /// The [`RvoipApp`](super::RvoipApp) was dropped.
    AppStopped,
}

impl CallEndReason {
    /// Why the call's remaining legs are told it ended.
    fn leg_reason(&self) -> EndReason {
        match self {
            Self::EndedByApp(reason) => reason.clone(),
            // What went wrong is not news for the other legs.
            Self::CallerLeft(_) | Self::HandlerFailed | Self::SessionEnded | Self::AppStopped => {
                EndReason::Normal
            }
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

/// Where the app is in a call's message history, and the messages it has read
/// but not handed over yet: never more than one page of them.
///
/// The position is a page and a count within it, because cursors are opaque
/// and the last page has no successor to keep.
#[derive(Default)]
struct Inbox {
    page: Option<PageCursor>,
    read: usize,
    ready: VecDeque<AppMessage>,
    /// The history may hold messages that have not been read.
    behind: bool,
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
    /// The app placed the call.
    outbound: bool,
    /// When the app opened the call.
    opened: std::time::Instant,
    conversation_id: ConversationId,
    session_id: SessionId,
    connection_id: ConnectionId,
    caller: CallerInfo,
    caller_participant: ParticipantId,
    user_participant: ParticipantId,
    app: Arc<AppState>,
    state: watch::Sender<CallState>,
    /// Set once. The signal and the final reason are one value, so neither
    /// can be lost or seen without the other.
    end: watch::Sender<Option<CallEndReason>>,
    /// Says that the history has grown. It holds one signal however many
    /// messages arrive, so whoever sets it never waits.
    new_message: Notify,
    inbox: Mutex<Inbox>,
    /// The users on the call. Held while one is being connected, so two
    /// requests cannot ring the same user twice.
    legs: Mutex<Legs>,
    /// The AI agent on the call, if any. Locked after `legs`.
    agent: Mutex<Option<ConnectedAgent>>,
    controls: Controls,
    /// The user the call is assigned to, if any.
    assigned: std::sync::Mutex<Option<String>>,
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

    /// Whether the app placed this call, with
    /// [`RvoipApp::dial`](super::RvoipApp::dial). "The caller" then means the
    /// person who was called.
    pub fn is_outbound(&self) -> bool {
        self.inner.outbound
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

    /// The user this call is assigned to, if any: the router's choice,
    /// or the last [`Self::assign`].
    pub fn assigned_user(&self) -> Option<String> {
        self.inner
            .assigned
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The former name of [`Self::assigned_user`].
    #[deprecated(since = "0.6.1", note = "use `assigned_user`")]
    pub fn assigned_employee(&self) -> Option<String> {
        self.assigned_user()
    }

    /// Assign the call to `user`, who must be allowed by the app's
    /// [`UserPolicy`](super::UserPolicy). Emits
    /// [`AppEventKind::AssignmentChanged`](super::AppEventKind::AssignmentChanged).
    ///
    /// This changes who the call belongs to, not who is on it: a user
    /// already connected stays, and [`Self::connect_user`] reaches the
    /// user it is given.
    pub fn assign(&self, user: &str) -> AppResult<()> {
        self.ensure_live()?;
        let app = &self.inner.app;
        if !app.users.allows(user) {
            return Err(AppError::Policy(format!("user `{user}` is not allowed")));
        }
        *self
            .inner
            .assigned
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(user.to_string());
        app.emit(
            self.inner.id,
            AppEventKind::AssignmentChanged {
                conversation_id: self.inner.conversation_id.clone(),
                assigned_employee: user.to_string(),
            },
        );
        Ok(())
    }

    /// The caller's next message, oldest first. Waits until there is one.
    ///
    /// Returns `None` once the call is over and the messages that core had
    /// received before the hangup have been read. Each message is returned once, also
    /// when several handles to the call are reading. Dropping the future
    /// loses nothing, so it can be used in `tokio::select!`.
    ///
    /// Unread messages wait in the call's stored history, so a slow reader
    /// misses none of them and delays no other call.
    /// [`AppEventKind::MessageReceived`](super::AppEventKind::MessageReceived) is emitted when a message is read here.
    ///
    /// Leave this to the app when [`RvoipAppBuilder::on_message`] handles the
    /// messages: one that is read here does not reach the callback.
    ///
    /// [`RvoipAppBuilder::on_message`]: super::RvoipAppBuilder::on_message
    pub async fn next_message(&self) -> Option<AppMessage> {
        let mut inbox = self.inner.inbox.lock().await;
        loop {
            if let Some(message) = inbox.ready.pop_front() {
                self.inner.app.emit(
                    self.inner.id,
                    AppEventKind::MessageReceived {
                        conversation_id: message.conversation_id.clone(),
                        message_id: message.message_id.clone(),
                        text: message.text.clone(),
                    },
                );
                return Some(message);
            }
            if inbox.behind {
                if let Err(error) = self.read_page(&mut inbox).await {
                    tracing::warn!(call_id = %self.inner.id, %error, "failed to read call messages");
                    tokio::select! {
                        _ = self.ended() => return None,
                        _ = tokio::time::sleep(MESSAGE_RETRY) => {}
                    }
                }
                continue;
            }
            tokio::select! {
                // First, because a hangup is announced after the messages that
                // came before it.
                biased;
                _ = self.inner.new_message.notified() => inbox.behind = true,
                _ = self.ended() => return None,
            }
        }
    }

    async fn read_page(&self, inbox: &mut Inbox) -> AppResult<()> {
        let page = self
            .inner
            .app
            .orchestrator
            .list_messages(
                self.inner.conversation_id.clone(),
                MessageFilter::default(),
                inbox.page.clone(),
            )
            .await?;
        // Nothing below waits, so a dropped reader leaves the inbox intact.
        let stored = page.messages.len();
        inbox.ready.extend(
            page.messages
                .into_iter()
                .skip(inbox.read)
                .filter(|message| message.direction == Direction::Inbound)
                .map(|message| AppMessage {
                    message_id: message.id,
                    conversation_id: self.inner.conversation_id.clone(),
                    text: String::from_utf8_lossy(&message.body).into_owned(),
                }),
        );
        match page.next {
            Some(next) => {
                inbox.page = Some(next);
                inbox.read = 0;
            }
            None => {
                inbox.read = stored;
                inbox.behind = false;
            }
        }
        Ok(())
    }

    /// Send a text message to the caller.
    pub async fn send_text(&self, text: impl Into<String>) -> AppResult<()> {
        self.ensure_live()?;
        let message = Message {
            id: MessageId::new(),
            conversation_id: self.inner.conversation_id.clone(),
            origin: MessageOrigin::Ai(self.inner.user_participant.clone()),
            from_participant: self.inner.user_participant.clone(),
            to: MessageRecipients::Participants(vec![self.inner.caller_participant.clone()]),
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

    /// Connect the caller to `user` by voice, and return the user's
    /// leg.
    ///
    /// A SIP user is rung, for up to
    /// [`RvoipAppBuilder::user_ring_timeout`]. A user already
    /// connected over WebRTC or UCTP is bridged at once, and is on one call
    /// at a time: while they are on another, this returns
    /// [`AppError::EmployeeBusy`]. If the user does not answer, declines,
    /// or the caller leaves meanwhile, the user's phone stops ringing and
    /// this returns an error. So does dropping the future.
    ///
    /// An AI agent on the call, from [`Call::connect_agent`], stays until the
    /// user answers and then leaves.
    ///
    /// This connects one user at a time; [`Self::add_user`] brings in more. Asking for the same user again
    /// returns the same leg; asking for another while one is connected
    /// returns [`AppError::Policy`]. Once the leg has ended, another can be
    /// connected. The caller stays on the call when the user leaves.
    ///
    /// [`RvoipAppBuilder::user_ring_timeout`]: super::RvoipAppBuilder::user_ring_timeout
    pub async fn connect_user(&self, user: &str) -> AppResult<ConnectedLeg> {
        self.reach(user, false).await
    }

    /// Bring another user into the call, so that everyone hears everyone.
    ///
    /// The user is reached as [`Self::connect_user`] does. The others keep
    /// talking while they ring. A failure leaves the call as it was. The first
    /// user added to a call is simply connected.
    ///
    /// From the second user on, core mixes the audio. That costs more than the
    /// bridge of an ordinary call, adds a little delay, and needs an audio
    /// format that rvoip can decode: a WebRTC caller needs the `opus` feature.
    ///
    /// Each user has a leg of their own. The call goes on when one of them
    /// leaves.
    pub async fn add_user(&self, user: &str) -> AppResult<ConnectedLeg> {
        self.reach(user, true).await
    }

    async fn reach(&self, user: &str, add: bool) -> AppResult<ConnectedLeg> {
        self.ensure_live()?;
        let app = &self.inner.app;
        if !app.users.allows(user) {
            return Err(AppError::Policy(format!("`{user}` is not a user")));
        }
        let mut legs = self.inner.legs.lock().await;
        self.ensure_live()?;
        app.connect_user(self, &mut legs, user, add).await
    }

    /// The former name of [`Self::connect_user`].
    #[deprecated(since = "0.6.1", note = "use `connect_user`")]
    pub async fn connect_employee(&self, employee: &str) -> AppResult<ConnectedLeg> {
        self.connect_user(employee).await
    }

    /// Wait until the call is over.
    ///
    /// This resolves as soon as the end is known. Releasing the call's
    /// resources may still be in progress; see [`Self::state`].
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

    /// End the call: hang up on the caller, and on a user the app rang
    /// for this call, and release everything it holds. Returns once the call
    /// has left the app and its slot is free again.
    ///
    /// The call's own handler is the exception: the call cannot leave while
    /// its handler runs, so there this only starts the hangup and returns.
    ///
    /// Ending a call that is already over succeeds. The first reason wins.
    pub async fn end(&self, reason: EndReason) -> AppResult<()> {
        self.signal_end(CallEndReason::EndedByApp(reason));
        if HANDLING
            .try_with(|id| *id == self.inner.id)
            .unwrap_or(false)
        {
            return Ok(());
        }
        self.released().await;
        Ok(())
    }

    pub(super) fn user_participant(&self) -> &ParticipantId {
        &self.inner.user_participant
    }

    /// The caller is connected.
    pub(super) fn answered(&self) {
        self.inner.state.send_replace(CallState::Active);
        announce(self);
    }

    /// Wait until the call has left the app and its slot is free.
    pub(super) async fn released(&self) {
        let mut state = self.inner.state.subscribe();
        while *state.borrow_and_update() != CallState::Ended {
            if state.changed().await.is_err() {
                break;
            }
        }
    }

    /// End the call because the app is going away.
    pub(super) fn stop(&self) {
        self.signal_end(CallEndReason::AppStopped);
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

    pub(super) fn is_over(&self) -> bool {
        self.inner.end.borrow().is_some()
    }

    pub(super) fn app(&self) -> &Arc<AppState> {
        &self.inner.app
    }

    pub(super) fn legs(&self) -> &Mutex<Legs> {
        &self.inner.legs
    }

    pub(super) fn agent(&self) -> &Mutex<Option<ConnectedAgent>> {
        &self.inner.agent
    }

    pub(super) fn controls(&self) -> &Controls {
        &self.inner.controls
    }

    pub(super) fn ensure_live(&self) -> AppResult<()> {
        if self.is_over() {
            return Err(AppError::CallEnded);
        }
        Ok(())
    }

    /// Whether core still tracks the caller's connection.
    /// Why `connection_id` ended: [`CallEndReason::SessionEnded`] when ending
    /// the call's Session hung it up, otherwise `caller_left`.
    ///
    /// Core lists the connections an explicit end hung up in
    /// `Session::hung_up` before it starts any of them, so this is reliable
    /// however late the event is handled. A caller who hung up before the end
    /// began is never listed.
    pub(super) fn end_reason_for(
        &self,
        connection_id: &ConnectionId,
        caller_left: EndReason,
    ) -> CallEndReason {
        let hung_up = self
            .inner
            .app
            .orchestrator
            .session(&self.inner.session_id)
            .is_some_and(|session| {
                session
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .hung_up
                    .contains(connection_id)
            });
        if hung_up {
            CallEndReason::SessionEnded
        } else {
            CallEndReason::CallerLeft(caller_left)
        }
    }

    pub(super) fn caller_is_connected(&self) -> bool {
        self.inner
            .app
            .orchestrator
            .connection_transport(&self.inner.connection_id)
            .is_ok()
    }

    /// Whether the call's Session has ended in core.
    pub(super) fn session_is_over(&self) -> bool {
        self.inner
            .app
            .orchestrator
            .session(&self.inner.session_id)
            .is_none_or(|session| {
                let session = session.read().unwrap_or_else(PoisonError::into_inner);
                matches!(session.state, SessionState::Ended | SessionState::Failed)
            })
    }

    /// Wake the call's reader. The event loop calls this, so it never waits.
    pub(super) fn signal_message(&self) {
        self.inner.new_message.notify_one();
    }

    /// End the call because its handler finished, and log how it failed. After
    /// a hangup the first reason stands, and an error is expected.
    fn handler_finished(&self, outcome: HandlerOutcome) {
        let call_id = &self.inner.id;
        match outcome {
            HandlerOutcome::Returned(Ok(())) => {
                self.signal_end(CallEndReason::EndedByApp(EndReason::Normal));
            }
            HandlerOutcome::Returned(Err(error)) => {
                if self.is_over() {
                    tracing::debug!(%call_id, %error, "call handler failed after the call ended");
                } else {
                    tracing::warn!(%call_id, %error, "call handler failed; ending the call");
                }
                self.signal_end(CallEndReason::HandlerFailed);
            }
            HandlerOutcome::Panicked => {
                tracing::error!(%call_id, "call handler panicked; ending the call");
                self.signal_end(CallEndReason::HandlerFailed);
            }
        }
    }

    /// End every leg and close the call's Session and Conversation.
    async fn close(&self) {
        self.inner.state.send_replace(CallState::Ending);
        // Waits for a request that is still connecting a user; the call
        // is over, so that request gives up.
        let app = &self.inner.app;
        self.inner.legs.lock().await.end_with_call(app).await;
        self.end_agent(AgentEndReason::CallEnded).await;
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
            // The Session was already over. `end_session_keep_connections`
            // leaves its connections up, so hang up on whoever is still there.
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
    /// Woken when the last call leaves.
    emptied: Notify,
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
        if self.by_id.is_empty() {
            self.emptied.notify_waiters();
        }
    }

    /// Wait until no call is left.
    pub(super) async fn wait_empty(&self) {
        loop {
            let emptied = self.emptied.notified();
            tokio::pin!(emptied);
            emptied.as_mut().enable();
            if self.by_id.is_empty() {
                return;
            }
            emptied.await;
        }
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
pub(super) struct CallGuard {
    call: Call,
    slot: Option<OwnedSemaphorePermit>,
    cleanup_started: bool,
}

impl CallGuard {
    /// Hang up while `handler` finishes, then release the call from core and
    /// give its slot back.
    pub(super) async fn clean_up(mut self, handler: impl Future<Output = ()>) {
        self.cleanup_started = true;
        let call = self.call.clone();
        let app = &call.inner.app;
        let conversation_id = &call.inner.conversation_id;
        tokio::join!(call.close(), handler);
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
                runtime.spawn(guard.clean_up(std::future::ready(())));
                return;
            }
        }
        let inner = &self.call.inner;
        // The slot goes back first: whoever sees the call gone can rely on it.
        drop(self.slot.take());
        inner.app.calls.remove(&self.call);
        inner.state.send_replace(CallState::Ended);
        let reason = inner
            .end
            .borrow()
            .clone()
            .unwrap_or(CallEndReason::SessionEnded);
        inner.app.emit(
            inner.id,
            AppEventKind::CallEnded {
                reason,
                duration: inner.opened.elapsed(),
            },
        );
    }
}

enum HandlerOutcome {
    Returned(AppResult<()>),
    Panicked,
}

/// Run the application's handler for one call, and keep a panic from taking
/// the call's task, and with it the cleanup, down.
async fn handle(app: Arc<AppState>, call: Call) -> HandlerOutcome {
    let mut handler = pin!(async { (app.call_handler)(call).await });
    std::future::poll_fn(|context| {
        match catch_unwind(AssertUnwindSafe(|| handler.as_mut().poll(context))) {
            Ok(poll) => poll.map(HandlerOutcome::Returned),
            Err(_) => Poll::Ready(HandlerOutcome::Panicked),
        }
    })
    .await
}

/// The handler of an app without `on_call`. It reads the caller's messages,
/// runs the escalation command and passes everything else to `on_message`,
/// until the call is over.
pub(super) fn message_handler(on_message: Option<MessageHandler>) -> CallHandler {
    Arc::new(move |call| {
        let on_message = on_message.clone();
        Box::pin(async move {
            let mut user: Option<ConnectedLeg> = None;
            loop {
                let message = match user.clone() {
                    Some(leg) => tokio::select! {
                        message = call.next_message() => message,
                        reason = leg.ended() => {
                            user = None;
                            if matches!(reason, LegEndReason::CallEnded) {
                                continue;
                            }
                            // A voice caller has nobody left to talk to. A
                            // chat caller can still write.
                            if call.caller().transport() == Transport::Sip {
                                return Ok(());
                            }
                            let _ = call.send_text("The other person has left the call.").await;
                            continue;
                        }
                    },
                    None => call.next_message().await,
                };
                let Some(message) = message else {
                    break;
                };
                let app = &call.inner.app;
                if message
                    .text
                    .trim()
                    .eq_ignore_ascii_case(&app.escalation_command)
                {
                    let Some(assigned) = call.assigned_user() else {
                        let _ = call.send_text("Nobody is available.").await;
                        continue;
                    };
                    match call.connect_user(&assigned).await {
                        Ok(leg) => {
                            user = Some(leg);
                            let _ = call.send_text("Voice bridge established.").await;
                        }
                        Err(error) => {
                            let _ = call
                                .send_text(format!(
                                    "Voice escalation failed for {assigned}: {error}"
                                ))
                                .await;
                        }
                    }
                    continue;
                }
                let Some(on_message) = &on_message else {
                    continue;
                };
                let message_id = message.message_id.clone();
                // A failed message is not retried and does not end the call.
                if let Err(error) = on_message(call.clone(), message).await {
                    tracing::warn!(
                        call_id = %call.inner.id,
                        %message_id,
                        %error,
                        "failed to handle inbound app message"
                    );
                }
            }
            Ok(())
        })
    })
}

/// Start one inbound caller's own task. This never waits, so a slow caller
/// cannot delay the next one.
pub(super) fn admit(app: &Arc<AppState>, admission: InboundAdmission) {
    let app = Arc::clone(app);
    let call_id = CallId::new();
    if let Some(uctp) = &app.uctp {
        if admission.transport() == CoreTransport::WebSocket {
            match uctp.role_of(&admission) {
                Seat::Caller => {}
                Seat::User(user) => {
                    tokio::spawn(super::uctp::seat(app, call_id, admission, user));
                    return;
                }
                Seat::Refused => {
                    tokio::spawn(async move {
                        let cause = RejectCause::User;
                        refuse(&app, call_id, admission, cause, RejectReason::Forbidden).await;
                    });
                    return;
                }
            }
        }
    }
    let slot = take_slot(&app);
    tokio::spawn(async move {
        match slot {
            Ok(slot) => run(app, call_id, admission, slot).await,
            Err(cause) => refuse(&app, call_id, admission, cause, unavailable()).await,
        }
    });
}

/// A slot for one more call, unless the app is draining or full.
pub(super) fn take_slot(app: &AppState) -> Result<OwnedSemaphorePermit, RejectCause> {
    if app.is_draining() {
        return Err(RejectCause::Draining);
    }
    Arc::clone(&app.call_slots)
        .try_acquire_owned()
        .map_err(|_| RejectCause::CallLimit)
}

pub(super) fn unavailable() -> RejectReason {
    RejectReason::ServiceUnavailable {
        retry_after_secs: None,
    }
}

/// Who is calling, as far as the admission ticket says.
fn incoming(
    app: &AppState,
    admission: &mut InboundAdmission,
    transport: Transport,
) -> IncomingCall {
    let principal = admission.authenticated_principal().ok();
    let context = admission
        .take_inbound_context()
        .ok()
        .flatten()
        .map(Arc::new);
    IncomingCall {
        connection_id: admission.connection_id().clone(),
        tenant: call_tenant(app, principal.as_ref()),
        caller: CallerInfo {
            transport,
            principal,
            context,
        },
    }
}

async fn run(
    app: Arc<AppState>,
    call_id: CallId,
    mut admission: InboundAdmission,
    slot: OwnedSemaphorePermit,
) {
    let transport = match caller_transport(&app, admission.transport()) {
        Ok(transport) => transport,
        Err(reason) => {
            return refuse(&app, call_id, admission, RejectCause::Transport, reason).await;
        }
    };
    let incoming = incoming(&app, &mut admission, transport);
    let assigned = match decide(&app, &incoming).await {
        Ok(assigned) => assigned,
        Err((cause, reason)) => return refuse(&app, call_id, admission, cause, reason).await,
    };
    let Some((call, guard)) = take(&app, call_id, admission, slot, incoming, assigned).await else {
        return;
    };
    serve(app, call, guard).await;
}

/// Open the call and accept the caller into it. `None` if the caller was
/// turned away or could not be accepted; either way it is dealt with.
async fn take(
    app: &Arc<AppState>,
    call_id: CallId,
    admission: InboundAdmission,
    slot: OwnedSemaphorePermit,
    incoming: IncomingCall,
    assigned: Option<String>,
) -> Option<(Call, CallGuard)> {
    let connection_id = incoming.connection_id.clone();
    let IncomingCall { tenant, caller, .. } = incoming;
    let call = match Opened::new(app, tenant, assigned).await {
        Ok(opened) => opened.into_call(app, call_id, connection_id.clone(), caller, false),
        Err(AppError::Core(RvoipError::AdmissionRejected(why))) => {
            tracing::info!(%connection_id, reason = why, "refused a caller over a tenant quota");
            refuse(
                app,
                call_id,
                admission,
                RejectCause::TenantQuota,
                unavailable(),
            )
            .await;
            return None;
        }
        Err(error) => {
            tracing::warn!(%connection_id, %error, "failed to open a call");
            refuse(
                app,
                call_id,
                admission,
                RejectCause::Failed,
                RejectReason::ServerError,
            )
            .await;
            return None;
        }
    };
    let guard = register(app, &call, slot);

    let accepted = match admission.accept().await {
        Ok(()) => {
            app.orchestrator
                .route_inbound_connection(
                    connection_id.clone(),
                    InboundAction::Accept {
                        session_id: call.inner.session_id.clone(),
                        participant_id: call.inner.caller_participant.clone(),
                    },
                )
                .await
        }
        Err(error) => Err(error),
    };
    if let Err(error) = accepted {
        // The caller may have cancelled or disconnected meanwhile.
        tracing::warn!(%connection_id, %error, "failed to accept a call");
        call.signal_end(CallEndReason::NotAccepted);
        reject(app, connection_id, RejectReason::ServerError).await;
        guard.clean_up(std::future::ready(())).await;
        return None;
    }
    call.answered();
    Some((call, guard))
}

/// Run the handler of an accepted call, then clean up.
async fn serve(app: Arc<AppState>, call: Call, guard: CallGuard) {
    #[cfg(test)]
    assert!(
        !app.panic_after_accept
            .load(std::sync::atomic::Ordering::SeqCst),
        "requested by the test"
    );

    let mut handler =
        Box::pin(HANDLING.scope(call.inner.id, handle(Arc::clone(&app), call.clone())));
    let finished = tokio::select! {
        biased;
        outcome = &mut handler => Some(outcome),
        _ = call.ended() => None,
    };
    if let Some(outcome) = finished {
        call.handler_finished(outcome);
        return guard.clean_up(std::future::ready(())).await;
    }
    // The legs are hung up at once; only the handler gets more time.
    let last_moments = async {
        match tokio::time::timeout(app.hangup_grace, &mut handler).await {
            Ok(outcome) => call.handler_finished(outcome),
            Err(_) => {
                tracing::warn!(
                    call_id = %call.inner.id,
                    "call handler was still running after the hangup grace period; cancelling it"
                );
            }
        }
        // Whatever the handler still holds goes before the call does. Its
        // destructors are application code too.
        if catch_unwind(AssertUnwindSafe(|| drop(handler))).is_err() {
            tracing::error!(call_id = %call.inner.id, "call handler panicked while being dropped");
        }
    };
    guard.clean_up(last_moments).await;
}

/// Take a caller the owner accepted in authoritative mode, and run its call
/// like any other. Returns once the caller is accepted.
pub(super) async fn adopt(
    app: &Arc<AppState>,
    mut admission: InboundAdmission,
    setup: CallSetup,
) -> AppResult<Call> {
    let call_id = CallId::new();
    let refused = |cause| AppError::CallRefused(cause);
    let transport = match caller_transport(app, admission.transport()) {
        Ok(transport) => transport,
        Err(reason) => {
            refuse(app, call_id, admission, RejectCause::Transport, reason).await;
            return Err(refused(RejectCause::Transport));
        }
    };
    if let Some(user) = &setup.assign_to {
        if !app.users.allows(user) {
            refuse(app, call_id, admission, RejectCause::Failed, unavailable()).await;
            return Err(AppError::Policy(format!("user `{user}` is not allowed")));
        }
    }
    let slot = match take_slot(app) {
        Ok(slot) => slot,
        Err(cause) => {
            refuse(app, call_id, admission, cause, unavailable()).await;
            return Err(refused(cause));
        }
    };
    let incoming = incoming(app, &mut admission, transport);
    let Some((call, guard)) = take(app, call_id, admission, slot, incoming, setup.assign_to).await
    else {
        return Err(AppError::CallEnded);
    };
    tokio::spawn(serve(Arc::clone(app), call.clone(), guard));
    Ok(call)
}

/// Ask the router, if there is one, whether to take the call and who it is
/// assigned to. Without a router this does nothing.
async fn decide(
    app: &AppState,
    incoming: &IncomingCall,
) -> Result<Option<String>, (RejectCause, RejectReason)> {
    let Some(router) = &app.router else {
        return Ok(None);
    };
    let connection_id = &incoming.connection_id;
    let failed = (RejectCause::RouterFailed, unavailable());
    match tokio::time::timeout(
        app.router_timeout,
        routing::route(router.as_ref(), incoming),
    )
    .await
    {
        Ok(Some(CallDecision::Accept { assign_to: None })) => Ok(None),
        Ok(Some(CallDecision::Accept {
            assign_to: Some(user),
        })) => {
            if app.users.allows(&user) {
                Ok(Some(user))
            } else {
                tracing::warn!(
                    %connection_id,
                    "the call router assigned a call to a user the app does not allow; \
                     turning the caller away"
                );
                Err(failed)
            }
        }
        Ok(Some(CallDecision::Reject(reason))) => {
            Err((RejectCause::Router(reason), reason.to_core()))
        }
        Ok(None) => Err(failed),
        Err(_) => {
            tracing::warn!(%connection_id, "the call router did not decide in time; turning the caller away");
            Err(failed)
        }
    }
}

/// Decide whether a caller may use the transport it arrived on.
fn caller_transport(app: &AppState, transport: CoreTransport) -> Result<Transport, RejectReason> {
    let transport = match transport {
        CoreTransport::Sip => Transport::Sip,
        CoreTransport::WebRtc => Transport::WebRtc,
        CoreTransport::WebSocket if app.uctp.is_some() => Transport::Uctp,
        _ => return Err(RejectReason::NotAcceptable),
    };
    if !app.callers.allows(transport) {
        return Err(RejectReason::Forbidden);
    }
    Ok(transport)
}

/// The tenant a call belongs to: its caller's authenticated tenant, or the
/// app's.
pub(super) fn call_tenant(app: &AppState, principal: Option<&AuthenticatedPrincipal>) -> TenantId {
    principal
        .and_then(|principal| principal.tenant.as_deref())
        .filter(|tenant| !tenant.trim().is_empty())
        .map_or_else(|| app.tenant_id.clone(), TenantId::from_string)
}

/// A Conversation and Session with nobody in them yet.
pub(super) struct Opened {
    conversation_id: ConversationId,
    pub(super) session_id: SessionId,
    /// Who the call is with.
    pub(super) participant_id: ParticipantId,
    assigned: Option<String>,
}

impl Opened {
    /// Open them. On failure nothing is left behind.
    pub(super) async fn new(
        app: &Arc<AppState>,
        tenant: TenantId,
        assigned: Option<String>,
    ) -> AppResult<Self> {
        let orchestrator = &app.orchestrator;
        let mut metadata = HashMap::from([("app_layer".to_string(), "rvoip::app".to_string())]);
        // The assignment the call started with; `Call::assign` changes the call,
        // not this record.
        if let Some(user) = &assigned {
            metadata.insert("assigned_employee".to_string(), user.clone());
        }
        let conversation_id = orchestrator
            .open_conversation(tenant, ConversationPolicy::default(), metadata)
            .await?;
        match orchestrator
            .start_session(conversation_id.clone(), SessionMedium::Mixed, vec![])
            .await
        {
            Ok(session_id) => Ok(Self {
                conversation_id,
                session_id,
                participant_id: ParticipantId::new(),
                assigned,
            }),
            Err(error) => {
                let _ = orchestrator
                    .close_conversation(conversation_id.clone(), true)
                    .await;
                release(app, &conversation_id, RELEASE_WITH_SLOT).await;
                Err(error.into())
            }
        }
    }

    /// Close them again, because nobody will join.
    pub(super) async fn discard(self, app: &AppState) {
        let _ = app
            .orchestrator
            .end_session_bounded(self.session_id, EndReason::Cancelled, LEG_END_TIMEOUT)
            .await;
        let _ = app
            .orchestrator
            .close_conversation(self.conversation_id.clone(), true)
            .await;
        release(app, &self.conversation_id, RELEASE_WITH_SLOT).await;
    }

    /// The call to someone the app is calling on `connection_id`.
    pub(super) fn outbound(self, app: &Arc<AppState>, connection_id: ConnectionId) -> Call {
        let callee = CallerInfo {
            transport: Transport::Sip,
            principal: None,
            context: None,
        };
        self.into_call(app, CallId::new(), connection_id, callee, true)
    }

    fn into_call(
        self,
        app: &Arc<AppState>,
        id: CallId,
        connection_id: ConnectionId,
        caller: CallerInfo,
        outbound: bool,
    ) -> Call {
        Call {
            inner: Arc::new(CallInner {
                id,
                outbound,
                opened: std::time::Instant::now(),
                conversation_id: self.conversation_id,
                session_id: self.session_id,
                connection_id,
                caller,
                caller_participant: self.participant_id,
                user_participant: ParticipantId::new(),
                app: Arc::clone(app),
                state: watch::Sender::new(CallState::Accepting),
                end: watch::Sender::new(None),
                new_message: Notify::new(),
                inbox: Mutex::default(),
                legs: Mutex::default(),
                agent: Mutex::new(None),
                controls: Controls::default(),
                assigned: std::sync::Mutex::new(self.assigned),
            }),
        }
    }
}

/// Make a call findable, so that no lifecycle event that follows can miss it,
/// and hand its slot to the guard that returns both.
pub(super) fn register(app: &AppState, call: &Call, slot: OwnedSemaphorePermit) -> CallGuard {
    app.calls.insert(call);
    // Dropping the app stops every registered call, so a call registered
    // after that stops itself.
    if app.stopped.load(std::sync::atomic::Ordering::SeqCst) {
        call.stop();
    }
    CallGuard {
        call: call.clone(),
        slot: Some(slot),
        cleanup_started: false,
    }
}

fn announce(call: &Call) {
    let inner = &call.inner;
    let app = &inner.app;
    app.emit(
        inner.id,
        AppEventKind::CallAccepted {
            connection_id: inner.connection_id.clone(),
            transport: inner.caller.transport,
        },
    );
    let assigned = call.assigned_user();
    app.emit(
        inner.id,
        AppEventKind::ConversationStarted {
            conversation_id: inner.conversation_id.clone(),
            assigned_employee: assigned.clone(),
        },
    );
    if let Some(assigned_employee) = assigned {
        app.emit(
            inner.id,
            AppEventKind::AssignmentChanged {
                conversation_id: inner.conversation_id.clone(),
                assigned_employee,
            },
        );
    }
}

/// Turn away a caller that is still waiting in core's admission gate.
pub(super) async fn refuse(
    app: &AppState,
    call_id: CallId,
    admission: InboundAdmission,
    cause: RejectCause,
    reason: RejectReason,
) {
    let connection_id = admission.connection_id().clone();
    app.emit(
        call_id,
        AppEventKind::CallRejected {
            connection_id: connection_id.clone(),
            cause,
        },
    );
    if let Err(error) = admission.reject(reason).await {
        // Normal when the caller has already gone.
        tracing::debug!(%connection_id, %error, "inbound caller was not refused");
    }
}

pub(super) async fn reject(app: &AppState, connection_id: ConnectionId, reason: RejectReason) {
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
///
/// Without bounded lifecycles (an authoritative owner that did not ask for
/// them) core keeps every Conversation, and this keeps the history too.
async fn release(app: &AppState, conversation_id: &ConversationId, limit: Duration) -> bool {
    release_from(&app.orchestrator, conversation_id, limit).await
}

/// [`release`], for work that holds only the orchestrator.
pub(super) async fn release_from(
    orchestrator: &Orchestrator,
    conversation_id: &ConversationId,
    limit: Duration,
) -> bool {
    if !orchestrator.bounded_connection_lifecycles_enabled() {
        return true;
    }
    let deadline = tokio::time::Instant::now() + limit;
    let mut retry = RELEASE_RETRY_MIN;
    while let Err(error) = orchestrator.release_closed_conversation(conversation_id) {
        if tokio::time::Instant::now() >= deadline {
            tracing::debug!(%conversation_id, %error, "call history is still in use");
            return false;
        }
        tokio::time::sleep(retry).await;
        retry = (retry * 2).min(RELEASE_RETRY_MAX);
    }
    if let Err(error) = orchestrator
        .delete_conversation_messages(conversation_id)
        .await
    {
        tracing::warn!(%conversation_id, %error, "failed to delete call messages");
    }
    true
}
