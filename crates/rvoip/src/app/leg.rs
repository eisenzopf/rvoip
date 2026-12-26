//! A user connected to a call: ringing, bridging and hanging up.
//!
//! A call has at most one user at a time. A user reached through
//! SIP is rung for the call, in the call's Session. A user already on a
//! WebRTC or UCTP connection is bridged as they are, and is on one call at a
//! time. Core's operational events say when a leg answers or ends; the app's
//! dispatcher only records that in the leg's signal.

use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, PoisonError};
use std::time::Duration;

use dashmap::mapref::entry::Entry;
use rvoip_core::adapter::{EndReason, OriginateRequest};
use rvoip_core::capability::CapabilityDescriptor;
use rvoip_core::connection::{Direction, Transport as CoreTransport};
use rvoip_core::ids::{BridgeId, ConnectionId, SessionId};
use rvoip_core::orchestrator::PreparedOutboundConnection;
use rvoip_core::RvoipError;
use rvoip_sip::server::contact_resolver::{ContactRequest, ContactResolver, ResolvedContact};
use rvoip_sip::SipOriginateContext;
use tokio::sync::{watch, Notify};

use super::agent::AgentEndReason;
use super::call::{Call, CallId};
use super::{AppError, AppEventKind, AppResult, AppState, Transport, UserContact};

/// How long hanging up one leg may take before the app moves on.
pub(super) const LEG_END_TIMEOUT: Duration = Duration::from_secs(5);

/// Why a user's leg ended.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum LegEndReason {
    /// The user hung up, or their connection ended or failed.
    EmployeeLeft(EndReason),
    /// The application hung up the leg with [`ConnectedLeg::hang_up`].
    HungUp,
    /// The call ended, and the leg with it.
    CallEnded,
}

/// A user connected to a call by voice, from
/// [`Call::connect_user`].
///
/// Cloning gives another handle to the same leg. The caller stays on the call
/// when the user leaves; [`Self::ended`] says so, and the handler decides
/// what happens next.
#[derive(Clone)]
pub struct ConnectedLeg {
    inner: Arc<LegInner>,
}

struct LegInner {
    user: String,
    bridge_id: BridgeId,
    caller_connection: ConnectionId,
    user_connection: ConnectionId,
    route: String,
    /// Rung for this call, rather than a user's existing connection.
    rung: bool,
    signal: Arc<LegSignal>,
    app: Arc<AppState>,
}

impl fmt::Debug for ConnectedLeg {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConnectedLeg")
            .field("bridge_id", &self.inner.bridge_id)
            .field("caller_connection", &self.inner.caller_connection)
            .field("user_connection", &self.inner.user_connection)
            .field("rung", &self.inner.rung)
            .field("ended", &self.is_ended())
            .finish_non_exhaustive()
    }
}

impl ConnectedLeg {
    /// The user's name.
    pub fn user(&self) -> &str {
        &self.inner.user
    }

    /// The former name of [`Self::user`].
    #[deprecated(since = "0.6.1", note = "use `user`")]
    pub fn employee(&self) -> &str {
        self.user()
    }

    /// Core's bridge between the caller and the user.
    pub fn bridge_id(&self) -> &BridgeId {
        &self.inner.bridge_id
    }

    /// The caller's connection.
    pub fn caller_connection(&self) -> &ConnectionId {
        &self.inner.caller_connection
    }

    /// The former name of [`Self::caller_connection`].
    #[deprecated(since = "0.6.1", note = "use `caller_connection`")]
    pub fn customer_connection(&self) -> &ConnectionId {
        self.caller_connection()
    }

    /// The user's connection.
    pub fn user_connection(&self) -> &ConnectionId {
        &self.inner.user_connection
    }

    /// The former name of [`Self::user_connection`].
    #[deprecated(since = "0.6.1", note = "use `user_connection`")]
    pub fn employee_connection(&self) -> &ConnectionId {
        self.user_connection()
    }

    /// How the user was reached: the SIP contact rung, or the transport
    /// and connection of a user who was already connected.
    pub fn route(&self) -> &str {
        &self.inner.route
    }

    /// Whether the leg has ended.
    pub fn is_ended(&self) -> bool {
        self.inner.signal.end_reason().is_some()
    }

    /// Wait until the user leaves the call, and say why.
    pub async fn ended(&self) -> LegEndReason {
        self.inner.signal.ended().await
    }

    /// Take the user off the call. The caller stays. A user rung for
    /// the call is hung up; one who was already connected is only unbridged
    /// and stays connected to the app.
    ///
    /// Hanging up a leg that has ended succeeds.
    pub async fn hang_up(&self) -> AppResult<()> {
        if !self.inner.signal.end(&self.inner.app, LegEndReason::HungUp) {
            return Ok(());
        }
        self.release().await;
        Ok(())
    }

    /// Unbridge the user, or hang up a user rung for the call, and
    /// forget the leg. The reason has already been recorded.
    pub(super) async fn release(&self) {
        let inner = &self.inner;
        let app = &inner.app;
        app.legs.remove(&inner.user_connection);
        if inner.rung {
            end_bounded(app, &inner.user_connection).await;
        } else if let Err(error) = tokio::time::timeout(
            LEG_END_TIMEOUT,
            app.orchestrator
                .unbridge_connections(inner.bridge_id.clone()),
        )
        .await
        .unwrap_or(Err(RvoipError::InvalidState(
            "unbridging the user timed out",
        ))) {
            tracing::debug!(bridge_id = %inner.bridge_id, %error, "user was not unbridged");
        }
    }

    /// End the leg because its call ended.
    pub(super) async fn end_with_call(&self) {
        if self
            .inner
            .signal
            .end(&self.inner.app, LegEndReason::CallEnded)
        {
            self.release().await;
        }
    }
}

/// What the app knows about one user leg. The dispatcher sets it and never
/// waits; the call's task and [`ConnectedLeg`] read it.
pub(super) struct LegSignal {
    /// The call's Session, for a leg rung in it.
    session_id: Option<SessionId>,
    state: watch::Sender<LegState>,
    /// The call and user, once the leg is connected to the call. Its end
    /// is reported from then on.
    established: OnceLock<(CallId, String)>,
    /// `EmployeeLeft` has been emitted.
    left_reported: AtomicBool,
}

#[derive(Clone, Debug)]
enum LegState {
    Ringing,
    Connected,
    Ended(LegEndReason),
}

impl LegSignal {
    /// A leg being rung in `session_id`.
    pub(super) fn ringing(session_id: SessionId) -> Arc<Self> {
        Self::new(Some(session_id), LegState::Ringing)
    }

    fn new(session_id: Option<SessionId>, state: LegState) -> Arc<Self> {
        Arc::new(Self {
            session_id,
            state: watch::Sender::new(state),
            established: OnceLock::new(),
            left_reported: AtomicBool::new(false),
        })
    }

    /// The user answered.
    pub(super) fn connected(&self) {
        self.state.send_if_modified(|state| {
            if matches!(state, LegState::Ringing) {
                *state = LegState::Connected;
                true
            } else {
                false
            }
        });
    }

    /// Record why the leg ended. The first reason wins; returns whether this
    /// one did.
    pub(super) fn end(&self, app: &AppState, reason: LegEndReason) -> bool {
        let ended = self.state.send_if_modified(|state| {
            if matches!(state, LegState::Ended(_)) {
                false
            } else {
                *state = LegState::Ended(reason);
                true
            }
        });
        if ended {
            self.report_left(app);
        }
        ended
    }

    /// The leg is connected to `call_id`: report its end from now on, and
    /// at once if it has already ended.
    fn established(&self, app: &AppState, call_id: CallId, user: &str) {
        let _ = self.established.set((call_id, user.to_string()));
        self.report_left(app);
    }

    /// Emit `EmployeeLeft` once, for a leg that was connected and has ended.
    fn report_left(&self, app: &AppState) {
        let Some((call_id, user)) = self.established.get() else {
            return;
        };
        let Some(reason) = self.end_reason() else {
            return;
        };
        if !self.left_reported.swap(true, Ordering::AcqRel) {
            app.emit(
                *call_id,
                AppEventKind::EmployeeLeft {
                    employee: user.clone(),
                    reason,
                },
            );
        }
    }

    /// Record that the user's connection ended. A connection the call's
    /// Session hung up ended with the call.
    pub(super) fn connection_ended(
        &self,
        app: &AppState,
        connection_id: &ConnectionId,
        reason: EndReason,
    ) {
        let hung_up_with_call = self.session_id.as_ref().is_some_and(|session_id| {
            app.orchestrator.session(session_id).is_some_and(|session| {
                session
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .hung_up
                    .contains(connection_id)
            })
        });
        self.end(
            app,
            if hung_up_with_call {
                LegEndReason::CallEnded
            } else {
                LegEndReason::EmployeeLeft(reason)
            },
        );
    }

    /// Why the leg ended, in words, if it has.
    pub(super) fn why_ended(&self) -> Option<String> {
        self.end_reason().as_ref().map(why)
    }

    fn end_reason(&self) -> Option<LegEndReason> {
        match &*self.state.borrow() {
            LegState::Ended(reason) => Some(reason.clone()),
            _ => None,
        }
    }

    async fn ended(&self) -> LegEndReason {
        let mut state = self.state.subscribe();
        loop {
            if let LegState::Ended(reason) = &*state.borrow_and_update() {
                return reason.clone();
            }
            // `self` owns the sender.
            if state.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    /// Wait until the user answers, or say why they never did.
    async fn answered(&self) -> Result<(), LegEndReason> {
        let mut state = self.state.subscribe();
        loop {
            match &*state.borrow_and_update() {
                LegState::Connected => return Ok(()),
                LegState::Ended(reason) => return Err(reason.clone()),
                LegState::Ringing => {}
            }
            if state.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }
}

/// Hang-ups that outlive the code that asked for them: a user still
/// ringing when `connect_user` was cancelled. Each is bounded by
/// [`LEG_END_TIMEOUT`], and a drain waits for them.
#[derive(Default)]
pub(super) struct LegCleanups {
    running: AtomicUsize,
    idle: Notify,
}

impl LegCleanups {
    fn spawn(self: &Arc<Self>, work: impl Future<Output = ()> + Send + 'static) {
        self.spawn_within(LEG_END_TIMEOUT, work);
    }

    /// Run `work` for at most `limit`, counted until it is done.
    pub(super) fn spawn_within(
        self: &Arc<Self>,
        limit: Duration,
        work: impl Future<Output = ()> + Send + 'static,
    ) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            // No runtime: the process is going away, and core with it.
            return;
        };
        self.running.fetch_add(1, Ordering::AcqRel);
        let cleanups = Arc::clone(self);
        runtime.spawn(async move {
            let _ = tokio::time::timeout(limit, work).await;
            if cleanups.running.fetch_sub(1, Ordering::AcqRel) == 1 {
                cleanups.idle.notify_waiters();
            }
        });
    }

    /// Hang-ups still running.
    pub(super) fn running(&self) -> usize {
        self.running.load(Ordering::Acquire)
    }

    /// Wait until none is running.
    pub(super) async fn wait(&self) {
        loop {
            let idle = self.idle.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            if self.running() == 0 {
                return;
            }
            idle.await;
        }
    }
}

/// Hang up one connection, within [`LEG_END_TIMEOUT`].
async fn end_bounded(app: &AppState, connection_id: &ConnectionId) {
    let ended = tokio::time::timeout(
        LEG_END_TIMEOUT,
        app.orchestrator
            .end_connection(connection_id.clone(), EndReason::Normal),
    )
    .await;
    if !matches!(ended, Ok(Ok(()))) && app.orchestrator.connection_transport(connection_id).is_ok()
    {
        tracing::warn!(%connection_id, "user leg did not end cleanly");
    }
}

/// A leg being rung. Unless it is answered and bridged, the user is hung
/// up: at once on an error, and through [`LegCleanups`] if the caller of
/// `connect_user` gives up on it.
struct Ringing {
    app: Arc<AppState>,
    connection_id: ConnectionId,
    signal: Arc<LegSignal>,
    armed: bool,
}

impl Ringing {
    async fn hang_up(mut self, reason: LegEndReason) {
        self.armed = false;
        self.signal.end(&self.app, reason);
        self.app.legs.remove(&self.connection_id);
        end_bounded(&self.app, &self.connection_id).await;
    }

    fn answered(mut self) -> Arc<LegSignal> {
        self.armed = false;
        Arc::clone(&self.signal)
    }
}

impl Drop for Ringing {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.signal.end(&self.app, LegEndReason::HungUp);
        self.app.legs.remove(&self.connection_id);
        let app = Arc::clone(&self.app);
        let connection_id = self.connection_id.clone();
        self.app
            .leg_cleanups
            .spawn(async move { end_bounded(&app, &connection_id).await });
    }
}

impl AppState {
    /// Reach `user` and bridge them to `call`. Every request ends in
    /// exactly one `CallEstablished` or `CallFailed`.
    pub(super) async fn connect_user(
        self: &Arc<Self>,
        call: &Call,
        user: &str,
    ) -> AppResult<ConnectedLeg> {
        self.emit(
            *call.id(),
            AppEventKind::EscalationRequested {
                conversation_id: call.conversation_id().clone(),
                assigned_employee: user.to_string(),
            },
        );
        match self.reach_user(call, user).await {
            Ok(leg) => {
                self.emit(
                    *call.id(),
                    AppEventKind::CallEstablished {
                        conversation_id: call.conversation_id().clone(),
                        leg: leg.clone(),
                    },
                );
                leg.inner.signal.established(self, *call.id(), user);
                Ok(leg)
            }
            Err(error) => {
                // Cleanup hangs up on a user who is still ringing. What
                // core then reports about that leg depends on how far it got;
                // the reason is that the call is over.
                let error = if call.is_over() {
                    AppError::CallEnded
                } else {
                    error
                };
                self.emit(
                    *call.id(),
                    AppEventKind::CallFailed {
                        conversation_id: call.conversation_id().clone(),
                        assigned_employee: user.to_string(),
                        reason: error.to_string(),
                    },
                );
                Err(error)
            }
        }
    }

    async fn reach_user(self: &Arc<Self>, call: &Call, user: &str) -> AppResult<ConnectedLeg> {
        match self
            .directory
            .resolve(user, &self.voice_routing)
            .await
            .ok_or_else(|| AppError::NoVoiceContact(user.to_string()))?
        {
            UserContact::SipAor(aor) => {
                let contact = self
                    .contact_resolver
                    .as_ref()
                    .ok_or_else(|| AppError::NoVoiceContact(user.to_string()))?
                    .resolve_contact(&ContactRequest::Registered { aor })
                    .await
                    .map_err(|error| AppError::ContactResolution(error.to_string()))?;
                self.ring_sip_and_bridge(call, user, contact).await
            }
            UserContact::ActiveConnection {
                transport,
                connection_id,
            } => {
                self.bridge_active_connection(call, user, transport, connection_id)
                    .await
            }
        }
    }

    async fn bridge_active_connection(
        self: &Arc<Self>,
        call: &Call,
        user: &str,
        transport: Transport,
        connection_id: ConnectionId,
    ) -> AppResult<ConnectedLeg> {
        if self
            .orchestrator
            .connection_transport(&connection_id)
            .is_err()
        {
            self.directory.connection_ended(&connection_id);
            return Err(AppError::NoVoiceContact(user.to_string()));
        }
        let signal = LegSignal::new(None, LegState::Connected);
        match self.legs.entry(connection_id.clone()) {
            Entry::Occupied(_) => return Err(AppError::EmployeeBusy(user.to_string())),
            Entry::Vacant(slot) => {
                slot.insert(Arc::clone(&signal));
            }
        }
        let caller_connection = call.connection_id().clone();
        // The agent has kept the caller company until now.
        call.end_agent(AgentEndReason::HungUp).await;
        let bridged = self
            .orchestrator
            .bridge_connections(caller_connection.clone(), connection_id.clone())
            .await;
        let bridge_id = match bridged {
            Ok(bridge_id) => bridge_id,
            Err(error) => {
                self.legs.remove(&connection_id);
                signal.end(self, LegEndReason::HungUp);
                return Err(error.into());
            }
        };
        let leg = ConnectedLeg {
            inner: Arc::new(LegInner {
                user: user.to_string(),
                bridge_id,
                caller_connection,
                route: format!("{transport:?}:{connection_id}"),
                user_connection: connection_id,
                rung: false,
                signal,
                app: Arc::clone(self),
            }),
        };
        // The user left while the bridge was being made.
        if leg.is_ended() {
            leg.release().await;
            return Err(AppError::EmployeeUnavailable {
                employee: user.to_string(),
                reason: "the user left".into(),
            });
        }
        Ok(leg)
    }

    async fn ring_sip_and_bridge(
        self: &Arc<Self>,
        call: &Call,
        user: &str,
        contact: ResolvedContact,
    ) -> AppResult<ConnectedLeg> {
        let caller_connection = call.connection_id().clone();
        let sip_context = if contact.registered_flow_routes.is_empty() {
            SipOriginateContext::new()
        } else {
            SipOriginateContext::new()
                .with_registered_flow_routes(contact.registered_flow_routes.clone())
                .map_err(|_| AppError::Sip("registered SIP flow failed validation".into()))?
        };
        // Prepared first, so the leg is known before core can report on it.
        let prepared = self
            .orchestrator
            .prepare_outbound_connection(
                OriginateRequest {
                    session_id: call.session_id().clone(),
                    participant_id: call.user_participant().clone(),
                    target: contact.uri.clone(),
                    direction: Direction::Outbound,
                    capabilities: CapabilityDescriptor::default(),
                    transport: Some(CoreTransport::Sip),
                    context: Default::default(),
                }
                .with_context(sip_context),
            )
            .await?;
        let user_connection = prepared.connection_id().clone();
        let signal = LegSignal::ringing(call.session_id().clone());
        self.legs
            .insert(user_connection.clone(), Arc::clone(&signal));
        let ringing = Ringing {
            app: Arc::clone(self),
            connection_id: user_connection.clone(),
            signal: Arc::clone(&signal),
            armed: true,
        };
        let unavailable = |reason: String| AppError::EmployeeUnavailable {
            employee: user.to_string(),
            reason,
        };
        // Activating a SIP leg sends the INVITE and lasts until the user
        // answers or the call to them ends, so the ring timeout and the
        // caller leaving cover it too. Dropping it aborts the leg.
        let answered = tokio::select! {
            answered = ring(prepared, &signal, unavailable) => answered,
            () = tokio::time::sleep(self.user_ring_timeout) => Err(unavailable(format!(
                "no answer within {} seconds",
                self.user_ring_timeout.as_secs()
            ))),
            _ = call.ended() => Err(AppError::CallEnded),
        };
        if let Err(error) = answered {
            ringing.hang_up(LegEndReason::HungUp).await;
            return Err(error);
        }
        // The agent has kept the caller company until now.
        call.end_agent(AgentEndReason::HungUp).await;
        let bridged = self
            .orchestrator
            .bridge_connections(caller_connection.clone(), user_connection.clone())
            .await;
        let bridge_id = match bridged {
            Ok(bridge_id) => bridge_id,
            Err(error) => {
                ringing.hang_up(LegEndReason::HungUp).await;
                return Err(error.into());
            }
        };
        Ok(ConnectedLeg {
            inner: Arc::new(LegInner {
                user: user.to_string(),
                bridge_id,
                caller_connection,
                user_connection,
                route: contact.uri,
                rung: true,
                signal: ringing.answered(),
                app: Arc::clone(self),
            }),
        })
    }
}

/// Send the call and wait for its answer. `unavailable` makes the error for
/// someone who did not take it. Dropping this aborts the leg.
pub(super) async fn ring(
    prepared: PreparedOutboundConnection,
    signal: &LegSignal,
    unavailable: impl Fn(String) -> AppError,
) -> AppResult<()> {
    if let Err(error) = prepared.commit().await {
        return Err(match signal.end_reason() {
            Some(reason) => unavailable(why(&reason)),
            None if matches!(
                error,
                RvoipError::OutboundTerminalPublishedDuringActivation
                    | RvoipError::ConnectionNotFound(_)
            ) =>
            {
                unavailable("the call failed".into())
            }
            None => error.into(),
        });
    }
    signal
        .answered()
        .await
        .map_err(|reason| unavailable(why(&reason)))
}

/// Fixed text for why a rung phone was never answered.
fn why(reason: &LegEndReason) -> String {
    match reason {
        LegEndReason::EmployeeLeft(EndReason::Failed { detail }) => detail.clone(),
        LegEndReason::EmployeeLeft(_) => "their phone hung up".into(),
        LegEndReason::HungUp => "hung up".into(),
        LegEndReason::CallEnded => "the call ended".into(),
    }
}
