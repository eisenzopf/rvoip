//! Calls the app places.
//!
//! Each runs in a task of its own that owns its slot, its Conversation and its
//! connection, so giving up on [`RvoipApp::dial`](super::RvoipApp::dial) at any
//! moment leaves nothing behind.

use std::fmt;
use std::future::ready;
use std::sync::Arc;
use std::time::Duration;

use rvoip_core::adapter::OriginateRequest;
use rvoip_core::capability::CapabilityDescriptor;
use rvoip_core::connection::{Direction, Transport as CoreTransport};
use rvoip_core::ids::TenantId;
use rvoip_core::orchestrator::PreparedOutboundConnection;
use rvoip_core::RvoipError;
use rvoip_sip::SipOriginateContext;
use tokio::sync::{oneshot, OwnedSemaphorePermit};

use super::call::{self, Call, CallEndReason};
use super::leg::{ring, LegSignal};
use super::{AppError, AppResult, AppState, RejectCause};

/// Who to call and how, for [`RvoipApp::dial`](super::RvoipApp::dial).
///
/// `Debug` does not show the number.
#[derive(Clone)]
pub struct Dial {
    target: String,
    context: SipOriginateContext,
    ring_timeout: Option<Duration>,
    tenant: Option<TenantId>,
}

impl fmt::Debug for Dial {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Dial")
            .field("context", &self.context)
            .field("ring_timeout", &self.ring_timeout)
            .finish_non_exhaustive()
    }
}

impl Dial {
    /// Call a SIP URI, such as `sip:+15551234567@carrier.example.com`.
    pub fn sip(uri: impl Into<String>) -> Self {
        Self {
            target: uri.into(),
            context: SipOriginateContext::new(),
            ring_timeout: None,
            tenant: None,
        }
    }

    /// Set the caller ID, the login for a carrier, an outbound proxy or extra
    /// headers.
    #[must_use]
    pub fn context(mut self, context: SipOriginateContext) -> Self {
        self.context = context;
        self
    }

    /// How long to wait for an answer. The default is
    /// [`RvoipAppBuilder::user_ring_timeout`](super::RvoipAppBuilder::user_ring_timeout).
    #[must_use]
    pub const fn ring_timeout(mut self, timeout: Duration) -> Self {
        self.ring_timeout = Some(timeout);
        self
    }

    /// Count the call against this tenant's quotas instead of the app's own.
    #[must_use]
    pub fn tenant(mut self, tenant: TenantId) -> Self {
        self.tenant = Some(tenant);
        self
    }
}

/// An answered call on its way to the code that dialed it. If that code is
/// gone, the call ends.
struct Answered(Option<Call>);

impl Answered {
    fn take(mut self) -> Option<Call> {
        self.0.take()
    }
}

impl Drop for Answered {
    fn drop(&mut self) {
        if let Some(call) = &self.0 {
            call.signal_end(CallEndReason::NotAccepted);
        }
    }
}

pub(super) async fn dial(app: &Arc<AppState>, dial: Dial) -> AppResult<Call> {
    let slot = call::take_slot(app).map_err(AppError::CallRefused)?;
    let (reply, answered) = oneshot::channel();
    tokio::spawn(run(Arc::clone(app), dial, slot, reply));
    // The task always replies, unless the runtime is shutting down.
    answered
        .await
        .unwrap_or(Err(AppError::CallEnded))?
        .take()
        .ok_or(AppError::CallEnded)
}

async fn run(
    app: Arc<AppState>,
    dial: Dial,
    slot: OwnedSemaphorePermit,
    mut reply: oneshot::Sender<AppResult<Answered>>,
) {
    let ring_timeout = dial.ring_timeout.unwrap_or(app.user_ring_timeout);
    let (call, prepared) = match prepare(&app, dial).await {
        Ok(prepared) => prepared,
        Err(error) => {
            drop(slot);
            let _ = reply.send(Err(error));
            return;
        }
    };
    let connection_id = call.connection_id().clone();
    // Both known before the call is sent, so no event about it is missed.
    let signal = LegSignal::ringing(call.session_id().clone());
    app.legs.insert(connection_id.clone(), Arc::clone(&signal));
    let guard = call::register(&app, &call, slot);

    let answered = tokio::select! {
        answered = ring(prepared, &signal, |reason| AppError::NotAnswered { reason }) => answered,
        () = tokio::time::sleep(ring_timeout) => Err(AppError::NotAnswered {
            reason: format!("no answer within {} seconds", ring_timeout.as_secs()),
        }),
        // Core reports a decline on the leg and the call at once.
        _ = call.ended() => Err(match signal.why_ended() {
            Some(reason) => AppError::NotAnswered { reason },
            None => AppError::CallEnded,
        }),
        () = reply.closed() => Err(AppError::CallEnded),
    };
    // From here the call's own end is what counts.
    app.legs.remove(&connection_id);
    if let Err(error) = answered {
        call.signal_end(CallEndReason::NotAccepted);
        let released = tokio::spawn(guard.clean_up(ready(())));
        // The slot is free again when `dial` returns.
        call.released().await;
        let _ = reply.send(Err(error));
        let _ = released.await;
        return;
    }
    call.answered();
    // Dropped unsent or unread, this ends the call.
    let _ = reply.send(Ok(Answered(Some(call.clone()))));
    call.ended().await;
    guard.clean_up(ready(())).await;
}

/// Open the call's Conversation and Session and prepare its connection. On
/// failure nothing is left behind.
async fn prepare(app: &Arc<AppState>, dial: Dial) -> AppResult<(Call, PreparedOutboundConnection)> {
    let tenant = dial.tenant.unwrap_or_else(|| app.tenant_id.clone());
    let opened = call::Opened::new(app, tenant, None)
        .await
        .map_err(|error| match error {
            AppError::Core(RvoipError::AdmissionRejected(_)) => {
                AppError::CallRefused(RejectCause::TenantQuota)
            }
            error => error,
        })?;
    let request = OriginateRequest {
        session_id: opened.session_id.clone(),
        participant_id: opened.participant_id.clone(),
        target: dial.target,
        direction: Direction::Outbound,
        capabilities: CapabilityDescriptor::default(),
        transport: Some(CoreTransport::Sip),
        context: Default::default(),
    }
    .with_context(dial.context);
    match app.orchestrator.prepare_outbound_connection(request).await {
        Ok(prepared) => {
            let connection_id = prepared.connection_id().clone();
            Ok((opened.outbound(app, connection_id), prepared))
        }
        Err(error) => {
            opened.discard(app).await;
            Err(error.into())
        }
    }
}
