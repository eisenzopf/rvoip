//! The UCTP listener: start-up, employees' connections and shutdown.
//!
//! A UCTP customer is a caller like any other and takes the path in
//! `call.rs`. An employee is admitted into a Session of its own, its desk, and
//! added to the directory, so that a call can bridge it in. The desk lasts as
//! long as the employee's connection.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use rvoip_core::adapter::{ConnectionAdapter, EndReason, RejectReason};
use rvoip_core::commands::InboundAction;
use rvoip_core::conversation::ConversationPolicy;
use rvoip_core::ids::{ConnectionId, ConversationId, ParticipantId, SessionId};
use rvoip_core::inbound_admission::InboundAdmission;
use rvoip_core::orchestrator::Orchestrator;
use rvoip_core::session::SessionMedium;
use rvoip_websocket::{UctpWsAdapter, UctpWsConfig};
use tokio::net::TcpListener;

use super::call::{self, CallId, RELEASE_LIMIT};
use super::leg::{LegCleanups, LEG_END_TIMEOUT};
use super::{
    parse_socket_addr, AppError, AppResult, AppState, EmployeeContact, RejectCause, Role,
    Transport, UctpConfig, UctpRoleHook,
};

/// How long dropping the app gives the listener to stop its peers.
const DROP_SHUTDOWN_BUDGET: Duration = Duration::from_secs(5);

/// The running listener and the employees connected through it.
pub(super) struct UctpState {
    pub(super) adapter: Arc<UctpWsAdapter>,
    role: UctpRoleHook,
    /// Each employee's connection, with the Session that holds it.
    desks: DashMap<ConnectionId, Desk>,
    /// Desks being closed.
    cleanups: Arc<LegCleanups>,
}

#[derive(Clone)]
struct Desk {
    conversation_id: ConversationId,
    session_id: SessionId,
}

/// What the app does with a UCTP peer that invites a Session.
pub(super) enum Seat {
    Customer,
    Employee(String),
    Refused,
}

/// The listener's address, once its TLS posture is acceptable.
pub(super) fn check_bind(config: &UctpConfig) -> AppResult<SocketAddr> {
    let bind = parse_socket_addr(&config.bind)?;
    if config.tls.is_none() && !config.allow_plaintext && !bind.ip().is_loopback() {
        return Err(AppError::Policy(
            "a UCTP listener off loopback needs TLS: set UctpConfig::tls, or \
             UctpConfig::allow_plaintext when TLS ends in front of the app"
                .into(),
        ));
    }
    Ok(bind)
}

/// Start the listener and register it with core.
pub(super) async fn start(
    config: UctpConfig,
    bind: SocketAddr,
    orchestrator: &Arc<Orchestrator>,
) -> AppResult<Arc<UctpWsAdapter>> {
    let listener = TcpListener::bind(bind).await?;
    // Core answers the peers' `conversation.*` requests, each scoped to the
    // Conversations that peer created.
    let mut ws =
        UctpWsConfig::new(listener, config.validator).with_orchestrator(Arc::clone(orchestrator));
    if let Some(tls) = config.tls {
        ws = ws.with_tls(tls);
    }
    let adapter = UctpWsAdapter::new(ws)
        .await
        .map_err(|error| AppError::Uctp(error.to_string()))?;
    if let Err(error) = orchestrator.register(Arc::clone(&adapter) as Arc<dyn ConnectionAdapter>) {
        adapter.shutdown(DROP_SHUTDOWN_BUDGET).await;
        return Err(error.into());
    }
    Ok(adapter)
}

impl UctpState {
    pub(super) fn new(adapter: Arc<UctpWsAdapter>, role: UctpRoleHook) -> Self {
        Self {
            adapter,
            role,
            desks: DashMap::new(),
            cleanups: Arc::default(),
        }
    }

    /// Ask the role hook about the peer.
    pub(super) fn role_of(&self, admission: &InboundAdmission) -> Seat {
        // The adapter admits only authenticated peers; without a principal
        // there is no one to treat as an employee.
        let Ok(principal) = admission.authenticated_principal() else {
            return Seat::Customer;
        };
        match catch_unwind(AssertUnwindSafe(|| (self.role)(&principal))) {
            Ok(Role::Customer) => Seat::Customer,
            Ok(Role::Employee) => Seat::Employee(principal.subject),
            Err(_) => {
                tracing::warn!(
                    connection_id = %admission.connection_id(),
                    "the UCTP role hook panicked; turning the peer away"
                );
                Seat::Refused
            }
        }
    }

    /// The employee's connection ended, or the app is stopping: close its
    /// desk, if it has one.
    pub(super) fn leave(&self, orchestrator: &Arc<Orchestrator>, connection_id: &ConnectionId) {
        if let Some((_, desk)) = self.desks.remove(connection_id) {
            let orchestrator = Arc::clone(orchestrator);
            self.cleanups.spawn_within(
                LEG_END_TIMEOUT + RELEASE_LIMIT,
                close_desk(orchestrator, desk),
            );
        }
    }

    /// Close every desk, which hangs up every employee.
    pub(super) fn close_all(&self, orchestrator: &Arc<Orchestrator>) {
        let connections: Vec<ConnectionId> =
            self.desks.iter().map(|desk| desk.key().clone()).collect();
        for connection_id in connections {
            self.leave(orchestrator, &connection_id);
        }
    }

    /// Wait until every desk is closed and released.
    pub(super) async fn closed(&self) {
        self.cleanups.wait().await;
    }

    /// Desks still being closed.
    pub(super) fn closing(&self) -> usize {
        self.cleanups.running()
    }

    /// Stop the listener at once, without waiting: dropping the app.
    pub(super) fn stop(&self, orchestrator: &Arc<Orchestrator>) {
        self.adapter.begin_drain();
        self.close_all(orchestrator);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let adapter = Arc::clone(&self.adapter);
            runtime.spawn(async move {
                adapter.shutdown(DROP_SHUTDOWN_BUDGET).await;
            });
        }
    }

    #[cfg(test)]
    pub(super) fn desk_count(&self) -> usize {
        self.desks.len()
    }
}

/// Admit an employee's connection into a desk of its own and add it to the
/// directory. It never becomes a call.
pub(super) async fn seat(
    app: Arc<AppState>,
    call_id: CallId,
    admission: InboundAdmission,
    employee: String,
) {
    let Some(uctp) = app.uctp.as_ref() else {
        return;
    };
    if app.is_draining() {
        let unavailable = call::unavailable();
        return call::refuse(&app, call_id, admission, RejectCause::Draining, unavailable).await;
    }
    if !app.employees.allows(&employee) {
        let cause = RejectCause::Employee;
        return call::refuse(&app, call_id, admission, cause, RejectReason::Forbidden).await;
    }
    let connection_id = admission.connection_id().clone();
    let principal = admission.authenticated_principal().ok();
    let tenant = call::call_tenant(&app, principal.as_ref());
    let desk = match open_desk(&app.orchestrator, tenant).await {
        Ok(desk) => desk,
        Err(error) => {
            tracing::warn!(%connection_id, %error, "failed to open an employee's desk");
            let cause = RejectCause::Failed;
            return call::refuse(&app, call_id, admission, cause, RejectReason::ServerError).await;
        }
    };
    // Registered before the connection is admitted, so its end cannot be
    // missed.
    uctp.desks.insert(connection_id.clone(), desk.clone());
    let accepted = match admission.accept().await {
        Ok(()) => {
            app.orchestrator
                .route_inbound_connection(
                    connection_id.clone(),
                    InboundAction::Accept {
                        session_id: desk.session_id,
                        participant_id: ParticipantId::new(),
                    },
                )
                .await
        }
        Err(error) => Err(error),
    };
    if let Err(error) = accepted {
        // The employee may have disconnected meanwhile.
        tracing::warn!(%connection_id, %error, "failed to admit an employee");
        call::reject(&app, connection_id.clone(), RejectReason::ServerError).await;
        uctp.leave(&app.orchestrator, &connection_id);
        return;
    }
    app.directory.contact_added(
        &employee,
        EmployeeContact::ActiveConnection {
            transport: Transport::Uctp,
            connection_id: connection_id.clone(),
        },
    );
    // The employee left, or the app stopped, while the connection was being
    // admitted; its end may have been handled before it was in the directory.
    if app.stopped.load(Ordering::SeqCst)
        || app
            .orchestrator
            .connection_transport(&connection_id)
            .is_err()
    {
        app.directory.connection_ended(&connection_id);
        uctp.leave(&app.orchestrator, &connection_id);
    }
}

async fn open_desk(
    orchestrator: &Orchestrator,
    tenant: rvoip_core::ids::TenantId,
) -> AppResult<Desk> {
    let metadata = HashMap::from([
        ("app_layer".to_string(), "rvoip::app".to_string()),
        ("app_role".to_string(), "employee".to_string()),
    ]);
    let conversation_id = orchestrator
        .open_conversation(tenant, ConversationPolicy::default(), metadata)
        .await?;
    match orchestrator
        .start_session(conversation_id.clone(), SessionMedium::Mixed, vec![])
        .await
    {
        Ok(session_id) => Ok(Desk {
            conversation_id,
            session_id,
        }),
        Err(error) => {
            let _ = orchestrator
                .close_conversation(conversation_id.clone(), true)
                .await;
            call::release_from(orchestrator, &conversation_id, LEG_END_TIMEOUT).await;
            Err(error.into())
        }
    }
}

/// End the desk's Session, hanging up the employee if still there, then close
/// and release its Conversation.
async fn close_desk(orchestrator: Arc<Orchestrator>, desk: Desk) {
    if let Err(error) = orchestrator
        .end_session_bounded(desk.session_id.clone(), EndReason::Normal, LEG_END_TIMEOUT)
        .await
    {
        tracing::debug!(session_id = %desk.session_id, %error, "employee's desk was already over");
    }
    if let Err(error) = orchestrator
        .close_conversation(desk.conversation_id.clone(), true)
        .await
    {
        tracing::warn!(
            conversation_id = %desk.conversation_id,
            %error,
            "failed to close an employee's desk"
        );
    }
    if !call::release_from(&orchestrator, &desk.conversation_id, RELEASE_LIMIT).await {
        tracing::error!(
            conversation_id = %desk.conversation_id,
            "gave up releasing an employee's desk; core still holds its connection"
        );
    }
}
