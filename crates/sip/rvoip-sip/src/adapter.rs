//! `SipAdapter` — the [`rvoip_core::ConnectionAdapter`] implementation that
//! plugs the proven [`crate::api::UnifiedCoordinator`] surface into
//! [`rvoip_core::Orchestrator`].
//!
//! Per CARVE_PLAN §2 layering rule: every method here ultimately calls into
//! [`crate::api::UnifiedCoordinator`] (the sole sanctioned path to
//! [`rvoip_sip_dialog`] / [`rvoip_media_core`] from this crate). No new
//! state machine, no parallel SIP plumbing — just translation between the
//! [`rvoip_core`] vocabulary and the [`UnifiedCoordinator`] API.

use crate::api::events::Event as ApiEvent;
use crate::api::headers::SipRequestOptions;
use crate::api::unified::{Config as ApiConfig, InboundInviteObservation, UnifiedCoordinator};
use crate::originate::SipOriginateContext;
use crate::retained_tasks::RetainedTasks;
use crate::session_registry::SessionRegistryHandle;
use crate::types::CallState;
use crate::SessionId;
use chrono::Utc;
use dashmap::DashMap;
use futures::FutureExt;
use rvoip_core::adapter::{
    legacy_normalized_event_receiver, AdapterEvent, AdapterKind, AdapterLifecycleCapabilities,
    AdapterLifecycleSink, AdapterLifecycleSinkSlot, ConnectionAdapter, ConnectionHandle, EndReason,
    ExternalConnectionReference, InboundAssertedIdentity, InboundConnectionContext,
    InboundContextError, InboundRoutingHint, InboundSignalingMetadata, ObservedCallerNumber,
    ObservedCallerSource, OrchestratorAdapterEvent, OriginateRequest, OutboundActivation,
    RejectReason, SignatureHeaders, TerminalDelivery, TransferAttemptId, TransferStatus,
    TransferTarget, TrustedSignalingMetadata, TrustedSignalingProvenance,
};
use rvoip_core::capability::{CapabilityDescriptor, NegotiatedCodecs};
use rvoip_core::connection::{Connection, ConnectionState, Direction, Transport, TransportHandle};
use rvoip_core::error::{Result as CoreResult, RvoipError};
use rvoip_core::identity::{AuthenticatedPrincipal, IdentityAssurance};
use rvoip_core::ids::{ConnectionId, ParticipantId, SessionId as CoreSessionId};
use rvoip_core::message::Message;
use rvoip_core::stream::{MediaStream, MediaStreamHandle};
use rvoip_core::DataMessage;
use rvoip_sip_core::types::headers::{HeaderAccess, HeaderName, HeaderValue, TypedHeader};
use rvoip_sip_core::types::uri::Scheme;
use rvoip_sip_core::Uri;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch, Mutex as AsyncMutex};
use tracing::{debug, warn};

/// `tracing` target of the orchestrator's `debug!` for unmapped adapter events
/// (it is emitted in `rvoip_core::orchestrator`).
const ORCHESTRATOR_LOG_TARGET: &str = "rvoip_core::orchestrator";

const MAX_SIP_INBOUND_ALLOWLIST_HEADERS: usize = 32;
const MAX_PENDING_SIP_INBOUND_CONTEXTS: usize = 4_096;
const PENDING_SIP_INBOUND_CONTEXT_TTL: Duration = Duration::from_secs(120);
const PENDING_SIP_INBOUND_CONTEXT_REAPER_INTERVAL: Duration = Duration::from_secs(1);
#[cfg(test)]
const SIP_INBOUND_EVENT_DELIVERY_TIMEOUT: Duration = Duration::from_secs(2);
const SIP_ADAPTER_EVENT_CAPACITY: usize = 256;
/// Retained inbound rejections that may run at once before the event
/// translator falls back to rejecting inline.
const SIP_INBOUND_REJECTION_CONCURRENCY: usize = 256;
const DEFAULT_SIP_ACTIVE_CONNECTION_BUDGET: usize = 262_144;
const SIP_OUTBOUND_EVENT_STAGE_CAPACITY: usize = 32;
const MAX_SIP_OUTBOUND_TARGET_BYTES: usize = 4_096;
pub(crate) const SIP_RETAINED_TASK_TIMEOUT: Duration = Duration::from_secs(2);
const SIP_OUTBOUND_ACTIVATION_TIMEOUT: Duration = Duration::from_secs(30);
const SIP_CONFIRMED_HANGUP_TIMEOUT: Duration = Duration::from_secs(3);
/// Cleanup source of an outbound call whose media driver failed.
const SIP_OUTBOUND_MEDIA_FAILED_SOURCE: &str = "media-failed";
const SIP_ADAPTER_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
/// Bound on the forced local reclaim after an inbound end failed. It covers
/// two exact release attempts, each up to the session teardown quiesce plus
/// the exact response drain, and the final slot release.
const SIP_INBOUND_RECLAIM_FINISH_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound on the direct slot release after a reclaim timed out.
const SIP_INBOUND_RECLAIM_SLOT_RELEASE_TIMEOUT: Duration = Duration::from_secs(12);
/// Failure text of an inbound end whose hangup join passed its inline
/// deadline before a BYE transaction existed. The orchestrator treats it like
/// any other end failure.
const INLINE_HANGUP_DEADLINE_EXPIRED: &str =
    "inline hangup deadline expired before a BYE transaction existed (class=inline-hangup-deadline)";
/// Failure text of an inbound end whose hangup join passed its backstop.
const INBOUND_END_BACKSTOP_EXPIRED: &str =
    "inbound end hangup join exceeded its backstop (class=inbound-end-backstop)";
const SIP_RFC4733_INTER_DIGIT_MS: u32 =
    rvoip_media_core::relay::controller::dtmf_transmitter::DEFAULT_DTMF_INTER_DIGIT_MS;

fn parse_sip_info_dtmf(request: &crate::api::incoming::IncomingRequest) -> Option<(String, u32)> {
    let wire = request.raw_request()?;
    let content_type = wire.raw_header_value(&HeaderName::ContentType)?;
    if !content_type
        .split(';')
        .next()
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/dtmf-relay"))
    {
        return None;
    }
    let body = std::str::from_utf8(wire.body()).ok()?;
    let mut signal = None;
    let mut duration_ms = 100_u32;
    for line in body.lines() {
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("signal") {
            signal = Some(value.trim().to_ascii_uppercase());
        } else if name.trim().eq_ignore_ascii_case("duration") {
            duration_ms = value.trim().parse::<u32>().ok()?.clamp(40, 5_000);
        }
    }
    let signal = signal?;
    if signal.len() != 1
        || !signal
            .chars()
            .all(|digit| matches!(digit, '0'..='9' | '*' | '#' | 'A'..='D'))
    {
        return None;
    }
    Some((signal, duration_ms))
}

fn failed_inbound_accept_response(error: &crate::errors::SessionError) -> (u16, &'static str) {
    match error {
        crate::errors::SessionError::SDPNegotiationFailed(_)
        | crate::errors::SessionError::InvalidInput(_)
        | crate::errors::SessionError::ProtocolError(_) => (488, "Not Acceptable Here"),
        _ => (500, "Server Internal Error"),
    }
}

#[derive(Clone)]
struct SipRouteEpoch {
    session_id: SessionId,
    connection_id: ConnectionId,
    owner: SipRouteEpochOwner,
}

/// One route-lifetime transfer reservation.
///
/// The current raw SIP `ApiEvent::Refer*` surface identifies only the call's
/// `SessionId`; it does not expose a REFER transaction or subscription key.
/// Consequently, a delayed NOTIFY cannot be distinguished from a later REFER
/// on the same live route. We fail closed by allowing one transfer submission
/// per exact route epoch. Final status clears `active` correlation while this
/// history entry remains until exact route teardown.
#[derive(Clone)]
struct SipTransferAttemptState {
    epoch: SipRouteEpoch,
    attempt_id: Option<TransferAttemptId>,
    active: bool,
}

#[derive(Clone)]
struct SipSessionBinding {
    connection_id: ConnectionId,
    owner: SipRouteBindingOwner,
}

#[derive(Clone)]
struct SipConnectionBinding {
    session_id: SessionId,
    owner: SipRouteBindingOwner,
    /// Set while a failed-media owner settles this inbound route. The event
    /// translator hands it the call's terminal instead of publishing it.
    failed_media: Option<mpsc::Sender<AdapterEvent>>,
}

#[derive(Clone)]
enum SipRouteBindingOwner {
    Prepared(Weak<SipOutboundRoute>),
    Admitted(SessionRegistryHandle),
}

#[derive(Clone)]
enum SipRouteEpochOwner {
    Prepared(Arc<SipOutboundRoute>),
    Admitted(SessionRegistryHandle),
}

impl SipRouteBindingOwner {
    fn epoch_owner(&self) -> Option<SipRouteEpochOwner> {
        match self {
            Self::Prepared(route) => route.upgrade().map(SipRouteEpochOwner::Prepared),
            Self::Admitted(handle) => Some(SipRouteEpochOwner::Admitted(handle.clone())),
        }
    }

    fn equivalent(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Prepared(left), Self::Prepared(right)) => Weak::ptr_eq(left, right),
            (Self::Admitted(left), Self::Admitted(right)) => left == right,
            _ => false,
        }
    }
}

impl SipRouteEpoch {
    fn admitted_handle(&self) -> Option<&SessionRegistryHandle> {
        match &self.owner {
            SipRouteEpochOwner::Admitted(handle) => Some(handle),
            SipRouteEpochOwner::Prepared(_) => None,
        }
    }

    fn matches_route(&self, route: &Arc<SipOutboundRoute>) -> bool {
        match &self.owner {
            SipRouteEpochOwner::Prepared(expected) => Arc::ptr_eq(expected, route),
            SipRouteEpochOwner::Admitted(handle) => {
                route.lifecycle_handle().as_ref() == Some(handle)
            }
        }
    }
}

impl PartialEq for SipRouteEpoch {
    fn eq(&self, other: &Self) -> bool {
        self.session_id == other.session_id
            && self.connection_id == other.connection_id
            && match (&self.owner, &other.owner) {
                (SipRouteEpochOwner::Prepared(left), SipRouteEpochOwner::Prepared(right)) => {
                    Arc::ptr_eq(left, right)
                }
                (SipRouteEpochOwner::Admitted(left), SipRouteEpochOwner::Admitted(right)) => {
                    left == right
                }
                _ => false,
            }
    }
}

impl Eq for SipRouteEpoch {}

impl fmt::Debug for SipRouteEpoch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SipRouteEpoch")
            .field("session_id", &self.session_id)
            .field("connection_id", &self.connection_id)
            .field("admitted", &self.admitted_handle().is_some())
            .finish()
    }
}

struct SipRemovedEpoch {
    stream: Option<Arc<crate::media_stream::SipMediaStream>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SipOutboundRoutePhase {
    Prepared,
    Activating,
    Flushing,
    Active,
    Terminating,
    Terminated,
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SipOutboundWireState {
    NotStarted,
    Possible,
    Sent,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SipActivationFailure {
    RouteEnded,
    EventOverflow,
    EventPublication,
    InvalidPlan,
    InviteFailed,
    /// The INVITE failed before any of it reached the network.
    InviteNotSent,
    /// The outbound peer lease refused dispatch; no INVITE was sent.
    PeerRevokedBeforeDispatch,
    MediaFailed,
}

impl SipActivationFailure {
    fn into_error(self) -> RvoipError {
        let detail = match self {
            Self::PeerRevokedBeforeDispatch => {
                return RvoipError::OutboundPeerUnavailableBeforeWrite;
            }
            Self::RouteEnded => "SIP outbound route ended during activation",
            Self::EventOverflow => "SIP outbound lifecycle event stage overflowed",
            Self::EventPublication => "SIP outbound lifecycle event publication was unavailable",
            Self::InvalidPlan => "SIP outbound activation plan was invalid",
            Self::InviteFailed => "SIP outbound INVITE activation failed",
            Self::InviteNotSent => return RvoipError::OutboundNotSent,
            Self::MediaFailed => "SIP outbound media activation failed",
        };
        RvoipError::Adapter(detail.to_string())
    }
}

#[derive(Clone, Debug)]
enum SipActivationCompletion {
    Succeeded(OutboundActivation),
    Failed(SipActivationFailure),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SipRouteStageDisposition {
    Retained,
    Forward,
    Discard,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SipInboundPublication {
    Published,
    Backpressured,
    Retired,
}

struct SipOutboundRouteState {
    phase: SipOutboundRoutePhase,
    wire: SipOutboundWireState,
    events: VecDeque<AdapterEvent>,
    terminal: Option<AdapterEvent>,
    cleanup_event: Option<AdapterEvent>,
    remote_terminal_seen: bool,
    overflowed: bool,
    activation_completed: bool,
    cleanup_started: bool,
    /// The route was active when cleanup began, so what the peer sent before
    /// the end of signaling is still forwarded while cleanup runs.
    forward_late_peer_data: bool,
}

struct SipOutboundRoute {
    connection_id: ConnectionId,
    session_id: SessionId,
    lifecycle_handle: OnceLock<SessionRegistryHandle>,
    target: String,
    context: Arc<SipOriginateContext>,
    sip_call_id: Arc<str>,
    stream: Arc<crate::media_stream::SipMediaStream>,
    state: StdMutex<SipOutboundRouteState>,
    activation: watch::Sender<Option<SipActivationCompletion>>,
    cleanup: watch::Sender<Option<bool>>,
    cancel: watch::Sender<bool>,
    /// Set by retained cleanup once the route's terminal event has been
    /// consumed by the Orchestrator (or its direct lifecycle sink).
    terminal_published: AtomicBool,
}

impl SipOutboundRoute {
    fn new(
        connection_id: ConnectionId,
        session_id: SessionId,
        target: String,
        context: Arc<SipOriginateContext>,
        stream: Arc<crate::media_stream::SipMediaStream>,
    ) -> Arc<Self> {
        let (activation, _) = watch::channel(None);
        let (cleanup, _) = watch::channel(None);
        let (cancel, _) = watch::channel(false);
        let sip_call_id: Arc<str> =
            crate::adapters::dialog_adapter::deterministic_outbound_call_id(&session_id).into();
        crate::response_diagnostics::prepared(
            &session_id.to_string(),
            &connection_id.to_string(),
            &sip_call_id,
        );
        Arc::new(Self {
            connection_id,
            session_id,
            lifecycle_handle: OnceLock::new(),
            target,
            context,
            sip_call_id,
            stream,
            state: StdMutex::new(SipOutboundRouteState {
                phase: SipOutboundRoutePhase::Prepared,
                wire: SipOutboundWireState::NotStarted,
                events: VecDeque::with_capacity(SIP_OUTBOUND_EVENT_STAGE_CAPACITY),
                terminal: None,
                cleanup_event: None,
                remote_terminal_seen: false,
                overflowed: false,
                activation_completed: false,
                cleanup_started: false,
                forward_late_peer_data: false,
            }),
            activation,
            cleanup,
            cancel,
            terminal_published: AtomicBool::new(false),
        })
    }

    fn attach_lifecycle_handle(&self, handle: SessionRegistryHandle) -> bool {
        if handle.session_id() != &self.session_id {
            return false;
        }
        if let Some(existing) = self.lifecycle_handle.get() {
            return existing == &handle;
        }
        self.lifecycle_handle.set(handle).is_ok()
    }

    fn lifecycle_handle(&self) -> Option<SessionRegistryHandle> {
        self.lifecycle_handle.get().cloned()
    }

    fn claim_activation(&self) -> Result<bool, SipActivationFailure> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match state.phase {
            SipOutboundRoutePhase::Prepared => {
                if state.overflowed {
                    return Err(SipActivationFailure::EventOverflow);
                }
                state.phase = SipOutboundRoutePhase::Activating;
                Ok(true)
            }
            SipOutboundRoutePhase::Activating
            | SipOutboundRoutePhase::Flushing
            | SipOutboundRoutePhase::Active => Ok(false),
            SipOutboundRoutePhase::Terminating
            | SipOutboundRoutePhase::Terminated
            | SipOutboundRoutePhase::Failed => Err(SipActivationFailure::RouteEnded),
        }
    }

    fn begin_wire_send(&self) -> Result<(), SipActivationFailure> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.phase != SipOutboundRoutePhase::Activating || *self.cancel.borrow() {
            return Err(SipActivationFailure::RouteEnded);
        }
        if state.overflowed {
            return Err(SipActivationFailure::EventOverflow);
        }
        if state.remote_terminal_seen {
            return Err(SipActivationFailure::RouteEnded);
        }
        state.wire = SipOutboundWireState::Possible;
        Ok(())
    }

    /// The coordinator proved the INVITE never reached the network, so
    /// cleanup owes no CANCEL/BYE.
    fn mark_wire_not_sent(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.wire == SipOutboundWireState::Possible {
            state.wire = SipOutboundWireState::NotStarted;
        }
    }

    fn mark_wire_sent(&self) {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .wire = SipOutboundWireState::Sent;
    }

    fn stage_event(&self, event: AdapterEvent) -> SipRouteStageDisposition {
        let terminal = matches!(
            event,
            AdapterEvent::Ended { .. } | AdapterEvent::Failed { .. }
        );
        let late_peer_data = matches!(
            event,
            AdapterEvent::DataMessage { .. }
                | AdapterEvent::TransferStatus { .. }
                | AdapterEvent::Dtmf { .. }
        );
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let disposition = match state.phase {
            SipOutboundRoutePhase::Prepared
            | SipOutboundRoutePhase::Activating
            | SipOutboundRoutePhase::Flushing => {
                if terminal {
                    state.remote_terminal_seen = true;
                    if state.terminal.is_none() {
                        state.terminal = Some(event);
                    }
                    state.phase = SipOutboundRoutePhase::Terminating;
                } else if state.terminal.is_none() {
                    if state.events.len() == SIP_OUTBOUND_EVENT_STAGE_CAPACITY {
                        state.overflowed = true;
                    } else {
                        state.events.push_back(event);
                    }
                }
                SipRouteStageDisposition::Retained
            }
            SipOutboundRoutePhase::Active => {
                if terminal {
                    state.remote_terminal_seen = true;
                    if state.terminal.is_none() {
                        state.terminal = Some(event);
                    }
                    state.phase = SipOutboundRoutePhase::Terminating;
                    SipRouteStageDisposition::Retained
                } else if state.remote_terminal_seen {
                    SipRouteStageDisposition::Discard
                } else {
                    SipRouteStageDisposition::Forward
                }
            }
            SipOutboundRoutePhase::Terminating | SipOutboundRoutePhase::Failed => {
                if terminal && state.terminal.is_none() {
                    state.remote_terminal_seen = true;
                    state.terminal = Some(event);
                    SipRouteStageDisposition::Retained
                } else if late_peer_data
                    && state.forward_late_peer_data
                    && !state.remote_terminal_seen
                {
                    // Media can stop, and start this cleanup, while the event
                    // translator still holds what the peer sent before its
                    // BYE. Cleanup publishes the terminal only after retiring
                    // the route under the mapping lock, so this stays ahead.
                    SipRouteStageDisposition::Forward
                } else {
                    SipRouteStageDisposition::Discard
                }
            }
            SipOutboundRoutePhase::Terminated => SipRouteStageDisposition::Discard,
        };
        drop(state);
        if terminal && disposition == SipRouteStageDisposition::Retained {
            self.cancel.send_replace(true);
        }
        disposition
    }

    async fn publish_staged_events(
        &self,
        events: &mpsc::Sender<OrchestratorAdapterEvent>,
    ) -> Result<bool, SipActivationFailure> {
        let deadline = tokio::time::Instant::now() + SIP_RETAINED_TASK_TIMEOUT;
        let mut cancel = self.cancel.subscribe();
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.phase != SipOutboundRoutePhase::Activating
                || state.remote_terminal_seen
                || *self.cancel.borrow()
            {
                return Err(SipActivationFailure::RouteEnded);
            }
            if state.overflowed {
                return Err(SipActivationFailure::EventOverflow);
            }
            state.phase = SipOutboundRoutePhase::Flushing;
        }
        loop {
            let next = {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if state.phase != SipOutboundRoutePhase::Flushing {
                    return Err(SipActivationFailure::RouteEnded);
                }
                if state.overflowed {
                    return Err(SipActivationFailure::EventOverflow);
                }
                match state.events.pop_front() {
                    Some(event) => Some(event),
                    None => {
                        let remote_terminal = state.remote_terminal_seen;
                        state.phase = if remote_terminal {
                            SipOutboundRoutePhase::Terminating
                        } else {
                            SipOutboundRoutePhase::Active
                        };
                        return Ok(remote_terminal);
                    }
                }
            };

            let Some(event) = next else {
                continue;
            };
            let publication = async {
                tokio::select! {
                    biased;
                    _ = wait_for_route_cancel(&mut cancel) => Err(()),
                    result = events.send(OrchestratorAdapterEvent::Public(event)) => {
                        result.map_err(|_| ())
                    }
                }
            };
            match tokio::time::timeout_at(deadline, publication).await {
                Ok(Ok(())) => {}
                Ok(Err(())) | Err(_) => {
                    return Err(SipActivationFailure::EventPublication);
                }
            }
        }
    }

    fn complete_activation_failure(&self, failure: SipActivationFailure) {
        let publish = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.activation_completed {
                false
            } else {
                state.activation_completed = true;
                if !matches!(
                    state.phase,
                    SipOutboundRoutePhase::Terminating | SipOutboundRoutePhase::Terminated
                ) {
                    state.phase = SipOutboundRoutePhase::Failed;
                }
                true
            }
        };
        if publish {
            self.activation
                .send_replace(Some(SipActivationCompletion::Failed(failure)));
        }
    }

    /// Commit successful activation for receipt publication only if that
    /// commit linearizes before every terminal/cancellation transition.
    /// Controls and media key off this commit point; watch notification follows
    /// synchronously. A terminal already visible makes every activation waiter
    /// fail instead of exposing a successful receipt for a dead route.
    fn complete_activation_success(&self, receipt: OutboundActivation) -> bool {
        let publish = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.activation_completed
                || state.phase != SipOutboundRoutePhase::Active
                || state.remote_terminal_seen
                || *self.cancel.borrow()
            {
                false
            } else {
                state.activation_completed = true;
                self.stream.activate_outbound_writes();
                true
            }
        };
        if publish {
            self.activation
                .send_replace(Some(SipActivationCompletion::Succeeded(receipt)));
        }
        publish
    }

    async fn wait_activation(&self) -> CoreResult<OutboundActivation> {
        let mut activation = self.activation.subscribe();
        loop {
            if let Some(completion) = activation.borrow_and_update().clone() {
                return match completion {
                    SipActivationCompletion::Succeeded(receipt) => Ok(receipt),
                    SipActivationCompletion::Failed(error) => Err(error.into_error()),
                };
            }
            activation.changed().await.map_err(|_| {
                RvoipError::InvalidState("SIP outbound activation supervisor ended")
            })?;
        }
    }

    /// Wait for the activation outcome. A failed activation first waits for
    /// retained cleanup, which publishes the route's own terminal event, so
    /// that terminal (for example the peer's final non-2xx response) reaches
    /// the Orchestrator before core sees the failed receipt and runs its own
    /// abort. When that terminal was consumed, report
    /// [`RvoipError::OutboundTerminalPublishedDuringActivation`] so callers do
    /// not publish a second failure.
    ///
    /// The exception is a failure that proves nothing reached the wire
    /// ([`RvoipError::OutboundNotSent`],
    /// [`RvoipError::OutboundPeerUnavailableBeforeWrite`]): that error is
    /// kept, because it is what tells the caller a retry cannot duplicate the
    /// call and no teardown is owed. Cleanup has still completed first, so the
    /// route's terminal is already ordered ahead of the failed receipt.
    async fn wait_activation_receipt(&self) -> CoreResult<OutboundActivation> {
        let result = self.wait_activation().await;
        if let Err(error) = &result {
            self.wait_cleanup().await?;
            let never_sent = matches!(
                error,
                RvoipError::OutboundNotSent | RvoipError::OutboundPeerUnavailableBeforeWrite
            );
            if !never_sent && self.terminal_published.load(Ordering::Acquire) {
                return Err(RvoipError::OutboundTerminalPublishedDuringActivation);
            }
        }
        result
    }

    fn request_cleanup(&self, event: Option<AdapterEvent>) -> bool {
        let start = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // An explicit cause wins over the signaling terminal its own
            // cleanup produces, but not over a remote terminal (such as the
            // peer's final non-2xx response) staged before cleanup began:
            // that terminal is the cause, not an effect, of the cleanup.
            if let Some(event) = event {
                if state.cleanup_event.is_none() && !state.remote_terminal_seen {
                    state.cleanup_event = Some(event);
                }
            }
            if state.phase == SipOutboundRoutePhase::Active {
                state.forward_late_peer_data = true;
            }
            state.phase = match state.phase {
                SipOutboundRoutePhase::Terminated => SipOutboundRoutePhase::Terminated,
                _ => SipOutboundRoutePhase::Terminating,
            };
            if state.cleanup_started {
                false
            } else {
                state.cleanup_started = true;
                true
            }
        };
        self.cancel.send_replace(true);
        self.stream.request_close();
        start
    }

    /// The media failure that started this cleanup followed the end of
    /// signaling (see `hangup_after_outbound_media_failure`), so the route
    /// reports that end instead. A remote terminal staged since cleanup began
    /// already carries it, including any media security failure the event
    /// translator consumed; otherwise `signaling_end` builds it.
    fn settle_media_failure_as_signaling_end(&self, signaling_end: impl FnOnce() -> AdapterEvent) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.cleanup_event = if state.terminal.is_some() {
            None
        } else {
            Some(signaling_end())
        };
    }

    /// Wait, bounded, until the event translator has staged the call's
    /// signaling terminal. It handles events in order, so everything the peer
    /// sent before that terminal has then been forwarded.
    async fn wait_remote_terminal(&self) {
        let mut staged = self.cancel.subscribe();
        let _ = tokio::time::timeout(SIP_RETAINED_TASK_TIMEOUT, async {
            while !self.cleanup_snapshot().1 {
                if staged.changed().await.is_err() {
                    return;
                }
            }
        })
        .await;
    }

    /// Drop the media failure that started this cleanup in favour of the
    /// signaling terminal already staged on the route.
    fn yield_media_failure_to_staged_terminal(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.terminal.is_some() {
            state.cleanup_event = None;
        }
    }

    fn cleanup_snapshot(&self) -> (SipOutboundWireState, bool) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (state.wire, state.remote_terminal_seen)
    }

    fn session_for_non_terminal_control(&self) -> CoreResult<SessionId> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.phase != SipOutboundRoutePhase::Active
            || !state.activation_completed
            || *self.cancel.borrow()
        {
            return Err(RvoipError::InvalidState(
                "SIP outbound route is not activated",
            ));
        }
        Ok(self.session_id.clone())
    }

    fn is_publicly_live(&self) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        matches!(
            state.phase,
            SipOutboundRoutePhase::Prepared
                | SipOutboundRoutePhase::Activating
                | SipOutboundRoutePhase::Flushing
                | SipOutboundRoutePhase::Active
        ) && !*self.cancel.borrow()
    }

    fn seal_cleanup_event(&self) -> Option<AdapterEvent> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.phase = SipOutboundRoutePhase::Terminated;
        // Once local cleanup has started with an explicit cause, subsequent
        // signaling teardown is an effect of that cause. Preserve the local
        // failure/end classification instead of allowing the resulting BYE or
        // CANCEL callback to overwrite it with a generic remote terminal.
        state.cleanup_event.take().or_else(|| state.terminal.take())
    }

    fn complete_cleanup(&self, success: bool) {
        self.cleanup.send_replace(Some(success));
    }

    fn cleanup_result(&self) -> Option<bool> {
        *self.cleanup.borrow()
    }

    async fn wait_cleanup(&self) -> CoreResult<()> {
        let mut cleanup = self.cleanup.subscribe();
        loop {
            if let Some(success) = *cleanup.borrow_and_update() {
                return if success {
                    Ok(())
                } else {
                    Err(RvoipError::Adapter(
                        "SIP outbound network cleanup failed".to_string(),
                    ))
                };
            }
            cleanup
                .changed()
                .await
                .map_err(|_| RvoipError::InvalidState("SIP outbound cleanup supervisor ended"))?;
        }
    }
}

impl Drop for SipOutboundRoute {
    fn drop(&mut self) {
        self.cancel.send_replace(true);
        self.stream.request_close();
    }
}

/// Configuration error for the SIP inbound signaling-metadata allowlist.
///
/// Variants carry no caller-supplied strings so error formatting cannot
/// accidentally disclose a header value or routing token.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum SipInboundContextPolicyError {
    /// More names were supplied than one inbound context can retain.
    #[error("too many SIP inbound context header names")]
    TooManyHeaders,
    /// A supplied name was empty, malformed, or too large.
    #[error("invalid SIP inbound context header name")]
    InvalidHeaderName,
    /// The name is owned by SIP routing/authentication or Bridgefu identity.
    #[error("forbidden SIP inbound context header name")]
    ForbiddenHeaderName,
}

/// Explicit allowlist for SIP headers exposed as inbound signaling metadata.
///
/// The default allowlist is empty. Request-URI routing remains independent of
/// this list. Only `X-*` application-extension headers are eligible; standard
/// SIP headers and the reserved `X-Bridgefu-*`/`X-Rvoip-*` namespaces remain
/// unavailable even when named explicitly.
#[derive(Clone, Default)]
pub struct SipInboundContextPolicy {
    allowed_headers: Arc<HashSet<String>>,
    trusted_private_headers: Arc<HashSet<String>>,
}

impl SipInboundContextPolicy {
    /// Build a policy from case-insensitive SIP header names.
    pub fn new<I, S>(allowed_headers: I) -> std::result::Result<Self, SipInboundContextPolicyError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut allowed = HashSet::new();
        for supplied in allowed_headers {
            let supplied = supplied.as_ref();
            if supplied.is_empty()
                || supplied.len() > rvoip_core_traits::adapter::MAX_INBOUND_METADATA_NAME_BYTES
                || !supplied.bytes().all(is_sip_metadata_name_byte)
            {
                return Err(SipInboundContextPolicyError::InvalidHeaderName);
            }
            let header = HeaderName::from_str(supplied)
                .map_err(|_| SipInboundContextPolicyError::InvalidHeaderName)?;
            if !sip_inbound_header_is_application_extension(&header) {
                return Err(SipInboundContextPolicyError::ForbiddenHeaderName);
            }
            let normalized = header.as_str().to_ascii_lowercase();
            if allowed.contains(&normalized) {
                continue;
            }
            if allowed.len() >= MAX_SIP_INBOUND_ALLOWLIST_HEADERS {
                return Err(SipInboundContextPolicyError::TooManyHeaders);
            }
            allowed.insert(normalized);
        }
        Ok(Self {
            allowed_headers: Arc::new(allowed),
            trusted_private_headers: Arc::new(HashSet::new()),
        })
    }

    /// Add private SIP headers that may be surfaced only for a peer admitted
    /// by trusted-trunk policy. The default is empty. Identity headers remain
    /// typed fields and cannot be admitted through this raw-header path.
    pub fn with_trusted_private_headers<I, S>(
        mut self,
        headers: I,
    ) -> std::result::Result<Self, SipInboundContextPolicyError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut allowed = HashSet::new();
        for supplied in headers {
            let supplied = supplied.as_ref();
            if supplied.is_empty()
                || supplied.len() > rvoip_core_traits::adapter::MAX_INBOUND_METADATA_NAME_BYTES
                || !supplied.bytes().all(is_sip_metadata_name_byte)
            {
                return Err(SipInboundContextPolicyError::InvalidHeaderName);
            }
            let header = HeaderName::from_str(supplied)
                .map_err(|_| SipInboundContextPolicyError::InvalidHeaderName)?;
            if !sip_inbound_header_is_private_extension(&header) {
                return Err(SipInboundContextPolicyError::ForbiddenHeaderName);
            }
            let normalized = header.as_str().to_ascii_lowercase();
            if allowed.insert(normalized) && allowed.len() > MAX_SIP_INBOUND_ALLOWLIST_HEADERS {
                return Err(SipInboundContextPolicyError::TooManyHeaders);
            }
        }
        self.trusted_private_headers = Arc::new(allowed);
        Ok(self)
    }

    /// Number of distinct case-insensitive header names in the allowlist.
    pub fn allowed_header_count(&self) -> usize {
        self.allowed_headers.len()
    }

    /// Number of private header names accepted from trusted trunks.
    pub fn trusted_private_header_count(&self) -> usize {
        self.trusted_private_headers.len()
    }

    fn captures(&self, header: &HeaderName) -> bool {
        self.allowed_headers
            .contains(&header.as_str().to_ascii_lowercase())
    }

    fn capture(
        &self,
        observation: &InboundInviteObservation,
    ) -> std::result::Result<Option<PendingSipInboundContext>, InboundContextError> {
        if observation.principal.is_none() {
            return Ok(None);
        }
        let mut observed_caller_number = None;
        let (routing_hint, metadata, asserted_identity, trusted_signaling) =
            if let Some(request) = observation.request.as_ref() {
                let routing_hint = request
                    .uri()
                    .username()
                    .map(|username| InboundRoutingHint::new(username.to_owned()))
                    .transpose()?;
                let metadata = request
                    .headers
                    .iter()
                    .filter_map(|header| {
                        let name = header.name();
                        self.captures(&name).then(|| {
                            sip_header_value(header).map(|value| (name.as_str().to_owned(), value))
                        })
                    })
                    .collect::<Option<Vec<_>>>()
                    .ok_or(InboundContextError::InvalidMetadataValue)?;

                // P-Asserted-Identity is the carrier's own statement of who is
                // calling, and unlike From it is not caller-supplied. RFC 3325
                // makes it meaningful only inside a trust domain, so it is
                // surfaced only when this peer was admitted by trusted-trunk
                // policy — from anyone else it is an unverified header that
                // would be worse than the request URI, because it looks
                // authoritative. It is a typed, provenance-marked field rather
                // than generic metadata.
                let trusted_peer = observation
                    .principal
                    .as_ref()
                    .and_then(|principal| principal.issuer.as_deref())
                    == Some(TRUSTED_TRUNK_ISSUER);
                let asserted_identity = if trusted_peer {
                    request
                        .headers
                        .iter()
                        .find(|header| {
                            header
                                .name()
                                .as_str()
                                .eq_ignore_ascii_case("p-asserted-identity")
                        })
                        .and_then(sip_header_value)
                        .map(|asserted| {
                            InboundAssertedIdentity::new(
                                asserted,
                                TrustedSignalingProvenance::SipTrustedTrunk,
                            )
                        })
                        .transpose()?
                } else {
                    None
                };
                if trusted_peer {
                    observed_caller_number = observed_caller_number_of(request);
                }
                let trusted_signaling = if trusted_peer {
                    let fields = request
                        .headers
                        .iter()
                        .filter_map(|header| {
                            let name = header.name();
                            self.trusted_private_headers
                                .contains(&name.as_str().to_ascii_lowercase())
                                .then(|| {
                                    sip_header_value(header)
                                        .map(|value| (name.as_str().to_owned(), value))
                                })
                        })
                        .collect::<Option<Vec<_>>>()
                        .ok_or(InboundContextError::InvalidMetadataValue)?;
                    (!fields.is_empty())
                        .then(|| {
                            InboundSignalingMetadata::new(fields).map(|fields| {
                                TrustedSignalingMetadata::new(
                                    TrustedSignalingProvenance::SipTrustedTrunk,
                                    fields,
                                )
                            })
                        })
                        .transpose()?
                } else {
                    None
                };

                (
                    routing_hint,
                    InboundSignalingMetadata::new(metadata)?,
                    asserted_identity,
                    trusted_signaling,
                )
            } else {
                // Authentication remains usable even when a legacy compatibility
                // event did not retain parseable raw INVITE bytes. The context is
                // still principal-bound; it simply carries no routing metadata.
                (None, InboundSignalingMetadata::default(), None, None)
            };

        Ok(Some(PendingSipInboundContext {
            routing_hint,
            metadata,
            asserted_identity,
            trusted_signaling,
            observed_peer_address: observation.observed_peer_address,
            observed_caller_number,
        }))
    }
}

impl fmt::Debug for SipInboundContextPolicy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SipInboundContextPolicy")
            .field("allowed_header_count", &self.allowed_headers.len())
            .field(
                "trusted_private_header_count",
                &self.trusted_private_headers.len(),
            )
            .finish()
    }
}

const fn is_sip_metadata_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn sip_inbound_header_is_application_extension(header: &HeaderName) -> bool {
    let HeaderName::Other(name) = header else {
        return false;
    };
    let normalized = name.to_ascii_lowercase();
    normalized.len() > 2
        && normalized.starts_with("x-")
        && normalized != "x-bridgefu"
        && normalized != "x-rvoip"
        && !normalized.starts_with("x-bridgefu-")
        && !normalized.starts_with("x-rvoip-")
}

fn sip_inbound_header_is_private_extension(header: &HeaderName) -> bool {
    let normalized = header.as_str().to_ascii_lowercase();
    normalized.starts_with("p-")
        && normalized != "p-asserted-identity"
        && normalized != "p-preferred-identity"
}

fn sip_header_value(header: &TypedHeader) -> Option<String> {
    let rendered = header.to_string();
    let (rendered_name, value) = rendered.split_once(':')?;
    if !rendered_name
        .trim()
        .eq_ignore_ascii_case(header.name().as_str())
    {
        return None;
    }
    Some(value.trim().to_owned())
}

fn validate_sip_principal_at(
    principal: &AuthenticatedPrincipal,
    now: chrono::DateTime<Utc>,
) -> std::result::Result<(), InboundContextError> {
    if principal.tenant.as_deref().is_none_or(str::is_empty) {
        return Err(InboundContextError::MissingTenant);
    }
    if principal.is_expired_at(now) {
        return Err(InboundContextError::ExpiredPrincipal);
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FailedInboundTermination {
    Reject,
    Hangup,
    CleanupOnly,
}

fn failed_inbound_termination(
    state: Option<CallState>,
    fast_auto_accept: bool,
) -> FailedInboundTermination {
    let Some(state) = state else {
        return FailedInboundTermination::CleanupOnly;
    };
    if state.is_final() || state == CallState::Terminating {
        return FailedInboundTermination::CleanupOnly;
    }
    if fast_auto_accept {
        return FailedInboundTermination::Hangup;
    }
    if matches!(
        state,
        CallState::Idle | CallState::Initiating | CallState::Ringing | CallState::EarlyMedia
    ) {
        FailedInboundTermination::Reject
    } else {
        FailedInboundTermination::Hangup
    }
}

/// The final response of a locally rejected inbound INVITE: status, reason
/// phrase and `Retry-After` seconds.
///
/// `ServiceUnavailable` carries its own backoff. Any other 503 (for example a
/// `Custom` 503 for an application's call-slot cap or drain) gets the same
/// backoff the coordinator puts on its own overload 503s
/// ([`ApiConfig::server_overload_retry_after_secs`]), so every capacity
/// rejection tells the caller when to retry.
fn reject_response(
    reason: &RejectReason,
    overload_retry_after_secs: Option<u32>,
) -> (u16, &str, Option<u32>) {
    let (status, phrase, retry_after_secs) = match reason {
        RejectReason::Busy => (486, "Busy Here", None),
        RejectReason::Decline => (603, "Decline", None),
        RejectReason::NotFound => (404, "Not Found", None),
        RejectReason::Forbidden => (403, "Forbidden", None),
        RejectReason::NotAcceptable => (488, "Not Acceptable Here", None),
        RejectReason::ServerError => (500, "Server Internal Error", None),
        RejectReason::Custom { code, phrase } => (*code, phrase.as_str(), None),
        RejectReason::ServiceUnavailable { retry_after_secs } => {
            (503, "Service Unavailable", *retry_after_secs)
        }
    };
    let retry_after_secs = match retry_after_secs {
        Some(seconds) => Some(seconds),
        None if status == 503 => overload_retry_after_secs,
        None => None,
    };
    (status, phrase, retry_after_secs)
}

/// How an inbound end's hangup join finished.
#[derive(Debug, PartialEq, Eq)]
enum InboundHangupJoin<T> {
    Completed(T),
    /// The inline deadline passed before a BYE transaction existed.
    InlineDeadlineExpired,
    /// The backstop passed, BYE or not.
    BackstopExpired,
}

/// Join one inbound hangup under the inline deadline and the backstop of
/// [`crate::api::unified::SessionCleanupConfig`]. Only the waiter stops: the
/// coordinator's retained hangup keeps running. The inline deadline applies
/// only if it falls before the backstop, and is waived once a BYE transaction
/// exists (its Timer F bounds the join); the backstop applies in every case.
async fn join_inbound_hangup<T>(
    hangup: impl std::future::Future<Output = T>,
    inline_deadline: Option<Duration>,
    backstop: Option<Duration>,
    bye_started: impl Fn() -> bool,
) -> InboundHangupJoin<T> {
    let started = tokio::time::Instant::now();
    let backstop_at = backstop.map(|bound| started + bound);
    tokio::pin!(hangup);
    if let Some(inline_at) = inline_deadline
        .map(|deadline| started + deadline)
        .filter(|inline_at| backstop_at.is_none_or(|backstop_at| *inline_at < backstop_at))
    {
        match tokio::time::timeout_at(inline_at, &mut hangup).await {
            Ok(result) => return InboundHangupJoin::Completed(result),
            Err(_) if !bye_started() => return InboundHangupJoin::InlineDeadlineExpired,
            Err(_) => {}
        }
    }
    match backstop_at {
        None => InboundHangupJoin::Completed(hangup.await),
        Some(backstop_at) => match tokio::time::timeout_at(backstop_at, &mut hangup).await {
            Ok(result) => InboundHangupJoin::Completed(result),
            Err(_) => InboundHangupJoin::BackstopExpired,
        },
    }
}

/// The end a failed media pump reports when signaling had already ended on
/// its own and the route claim dropped that terminal's session event. The
/// mapping mirrors `translate_api_event` (`CallEnded`, `CallCancelled`).
///
/// A recorded exact terminal fact is authoritative: the session layer records
/// it before it releases the session, so it also covers a peer BYE that
/// finished releasing before the media owner ran. Session state alone counts
/// only when the owner's `HangupCall` met no transition under the lane
/// (`lane_noop`): `Terminated` without a recorded fact yet is the peer BYE
/// row itself (`DialogBYE` commits `Terminated` and publishes
/// `CallTerminated`). Anything else keeps the media failure.
fn signaling_end_before_media_failure(
    snapshot: &crate::api::lifecycle::CallLifecycleSnapshot,
    lane_noop: bool,
) -> Option<EndReason> {
    use crate::api::lifecycle::CallTerminalInfo;
    match (&snapshot.terminal, snapshot.state) {
        (Some(CallTerminalInfo::Ended { .. }), _) => Some(EndReason::Normal),
        (Some(CallTerminalInfo::Cancelled), _) => Some(EndReason::Cancelled),
        (Some(CallTerminalInfo::Failed { .. }), _) => None,
        (None, Some(CallState::Terminated)) if lane_noop => Some(EndReason::Normal),
        (None, Some(CallState::Cancelled)) if lane_noop => Some(EndReason::Cancelled),
        (None, _) => None,
    }
}

/// Issuer stamped on a principal admitted because its source address fell
/// inside a configured trusted CIDR. Kept in sync with the app builder's
/// `trusted_trunk_principal`.
pub(crate) const TRUSTED_TRUNK_ISSUER: &str = "rvoip-app-trusted-trunk";

struct PendingSipInboundContext {
    routing_hint: Option<InboundRoutingHint>,
    metadata: InboundSignalingMetadata,
    asserted_identity: Option<InboundAssertedIdentity>,
    trusted_signaling: Option<TrustedSignalingMetadata>,
    observed_peer_address: Option<std::net::IpAddr>,
    observed_caller_number: Option<ObservedCallerNumber>,
}

/// An E.164 number from a SIP URI user part: `+` (or `%2B`) and 7 to 15
/// digits without a leading zero. Anything else, including national or
/// dial-string forms, yields `None` rather than a guessed normalization.
fn observed_e164_user(user: Option<&str>) -> Option<String> {
    let user = user?;
    let digits = user
        .strip_prefix('+')
        .or_else(|| user.strip_prefix("%2B"))
        .or_else(|| user.strip_prefix("%2b"))?;
    (digits.len() >= 7
        && digits.len() <= 15
        && !digits.starts_with('0')
        && digits.bytes().all(|byte| byte.is_ascii_digit()))
    .then(|| format!("+{digits}"))
}

/// Caller number of an INVITE from a peer admitted by trusted-trunk policy:
/// the first E.164 `P-Asserted-Identity` URI, otherwise an E.164 `From` user.
fn observed_caller_number_of(request: &rvoip_sip_core::Request) -> Option<ObservedCallerNumber> {
    let asserted = request.headers.iter().find_map(|header| match header {
        TypedHeader::PAssertedIdentity(identity) => identity
            .iter()
            .find_map(|address| observed_e164_user(address.uri().username())),
        _ => None,
    });
    let (number, source) = asserted
        .map(|number| (number, ObservedCallerSource::TrustedAssertedIdentity))
        .or_else(|| {
            request
                .from()
                .and_then(|from| observed_e164_user(from.uri().username()))
                .map(|number| (number, ObservedCallerSource::AdmittedFrom))
        })?;
    ObservedCallerNumber::new(number, source).ok()
}

struct PendingSipInboundObservation {
    observed_at: Instant,
    principal: Option<AuthenticatedPrincipal>,
    context: Option<Box<PendingSipInboundContext>>,
    context_error: Option<InboundContextError>,
}

/// Pending inbound observations with a lower bound on their oldest
/// `observed_at`, so an INVITE only scans for expired entries when at least
/// one can have expired, instead of on every insert.
///
/// The watermark may be older than the true oldest entry (removing the
/// oldest does not recompute it), which can cost an extra scan but never
/// misses an expired entry. It keeps no expiry queue, so churn cannot grow
/// retained state.
#[derive(Default)]
struct PendingSipInboundObservations {
    entries: HashMap<SessionId, PendingSipInboundObservation>,
    oldest_observed_at: Option<Instant>,
    #[cfg(test)]
    expiry_scans: usize,
}

impl PendingSipInboundObservations {
    /// Remove every entry older than `ttl`, returning how many were removed.
    fn purge_expired(&mut self, now: Instant, ttl: Duration) -> usize {
        if self
            .oldest_observed_at
            .is_none_or(|oldest| now.saturating_duration_since(oldest) <= ttl)
        {
            return 0;
        }
        #[cfg(test)]
        {
            self.expiry_scans += 1;
        }
        let before = self.entries.len();
        let mut oldest: Option<Instant> = None;
        self.entries.retain(|_, observation| {
            let fresh = now.saturating_duration_since(observation.observed_at) <= ttl;
            if fresh {
                oldest = Some(oldest.map_or(observation.observed_at, |at| {
                    at.min(observation.observed_at)
                }));
            }
            fresh
        });
        self.oldest_observed_at = oldest;
        before - self.entries.len()
    }

    fn insert(&mut self, session_id: SessionId, observation: PendingSipInboundObservation) {
        self.oldest_observed_at = Some(
            self.oldest_observed_at
                .map_or(observation.observed_at, |at| {
                    at.min(observation.observed_at)
                }),
        );
        self.entries.insert(session_id, observation);
    }

    fn remove(&mut self, session_id: &SessionId) -> Option<PendingSipInboundObservation> {
        let removed = self.entries.remove(session_id);
        if self.entries.is_empty() {
            self.oldest_observed_at = None;
        }
        removed
    }

    fn get(&self, session_id: &SessionId) -> Option<&PendingSipInboundObservation> {
        self.entries.get(session_id)
    }

    fn contains_key(&self, session_id: &SessionId) -> bool {
        self.entries.contains_key(session_id)
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.oldest_observed_at = None;
    }
}

enum SipInboundContextState {
    // Boxed: the context carries fenced lifecycle identities and is far
    // larger than the data-free `Consumed` marker kept for every call.
    Available(Box<InboundConnectionContext>),
    Consumed,
}

// Not boxed: a short-lived return value moved once per inbound call, where a
// box would add an allocation to every call.
#[allow(clippy::large_enum_variant)]
enum SipInboundBinding {
    Observed(Option<AuthenticatedPrincipal>),
    Rejected(InboundContextError),
    Missing,
}

/// Bounds of one adapter's event handoff and pending inbound observations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SipInboundLimits {
    event_capacity: usize,
    pending_context_capacity: usize,
}

impl SipInboundLimits {
    /// Each call may hold one reserved slot across its answer/ACK handoff,
    /// plus one for queued inbound or terminal events. Both bounds stay
    /// finite and never drop below the defaults; this is not an overflow
    /// queue or an admission bypass.
    fn for_call_capacity(calls: Option<usize>) -> Self {
        match calls {
            None => Self {
                event_capacity: SIP_ADAPTER_EVENT_CAPACITY,
                pending_context_capacity: MAX_PENDING_SIP_INBOUND_CONTEXTS,
            },
            Some(calls) => Self {
                event_capacity: calls.saturating_mul(2).max(SIP_ADAPTER_EVENT_CAPACITY),
                pending_context_capacity: calls.max(MAX_PENDING_SIP_INBOUND_CONTEXTS),
            },
        }
    }
}

struct SipInboundContextStore {
    pending_by_session: StdMutex<PendingSipInboundObservations>,
    by_connection: DashMap<ConnectionId, SipInboundContextState>,
    max_pending: usize,
    pending_ttl: Duration,
}

impl Default for SipInboundContextStore {
    fn default() -> Self {
        Self {
            pending_by_session: StdMutex::new(PendingSipInboundObservations::default()),
            by_connection: DashMap::new(),
            max_pending: MAX_PENDING_SIP_INBOUND_CONTEXTS,
            pending_ttl: PENDING_SIP_INBOUND_CONTEXT_TTL,
        }
    }
}

impl SipInboundContextStore {
    #[cfg(test)]
    fn with_pending_limits(max_pending: usize, pending_ttl: Duration) -> Self {
        Self {
            max_pending,
            pending_ttl,
            ..Self::default()
        }
    }

    fn observe(
        &self,
        session_id: SessionId,
        principal: Option<AuthenticatedPrincipal>,
        context: Option<PendingSipInboundContext>,
    ) -> bool {
        self.observe_entry(session_id, principal, context, None)
    }

    fn observe_rejected(
        &self,
        session_id: SessionId,
        principal: Option<AuthenticatedPrincipal>,
        error: InboundContextError,
    ) -> bool {
        self.observe_entry(session_id, principal, None, Some(error))
    }

    fn observe_entry(
        &self,
        session_id: SessionId,
        principal: Option<AuthenticatedPrincipal>,
        context: Option<PendingSipInboundContext>,
        context_error: Option<InboundContextError>,
    ) -> bool {
        let now = Instant::now();
        let mut pending = self
            .pending_by_session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        pending.purge_expired(now, self.pending_ttl);
        if pending.contains_key(&session_id) {
            return true;
        }
        if pending.len() >= self.max_pending {
            return false;
        }
        pending.insert(
            session_id,
            PendingSipInboundObservation {
                observed_at: now,
                principal,
                context: context.map(Box::new),
                context_error,
            },
        );
        true
    }

    fn bind(&self, session_id: &SessionId, connection_id: &ConnectionId) -> SipInboundBinding {
        let pending = self
            .pending_by_session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(session_id)
            .filter(|observation| observation.observed_at.elapsed() <= self.pending_ttl);
        let Some(pending) = pending else {
            self.by_connection
                .insert(connection_id.clone(), SipInboundContextState::Consumed);
            return SipInboundBinding::Missing;
        };
        let principal = pending.principal;
        if let Some(error) = pending.context_error {
            self.by_connection
                .entry(connection_id.clone())
                .or_insert(SipInboundContextState::Consumed);
            return SipInboundBinding::Rejected(error);
        }

        let state = match (principal.as_ref(), pending.context) {
            (Some(principal), Some(pending)) => {
                let pending = *pending;
                match InboundConnectionContext::new(
                    connection_id.clone(),
                    Transport::Sip,
                    principal,
                    pending.routing_hint,
                    pending.metadata,
                )
                .map(|context| {
                    context
                        .with_trusted_signaling(
                            pending.asserted_identity,
                            pending.trusted_signaling,
                        )
                        .with_observed_peer_address(pending.observed_peer_address)
                        .with_observed_caller_number(pending.observed_caller_number)
                }) {
                    Ok(context) => SipInboundContextState::Available(Box::new(context)),
                    Err(error) => {
                        self.by_connection
                            .entry(connection_id.clone())
                            .or_insert(SipInboundContextState::Consumed);
                        return SipInboundBinding::Rejected(error);
                    }
                }
            }
            (Some(_), None) => {
                self.by_connection
                    .entry(connection_id.clone())
                    .or_insert(SipInboundContextState::Consumed);
                return SipInboundBinding::Rejected(InboundContextError::InvalidMetadataValue);
            }
            (None, _) => SipInboundContextState::Consumed,
        };
        self.by_connection
            .entry(connection_id.clone())
            .or_insert(state);
        SipInboundBinding::Observed(principal)
    }

    fn has_pending(&self, session_id: &SessionId) -> bool {
        let now = Instant::now();
        let mut pending = self
            .pending_by_session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let is_fresh = pending.get(session_id).is_some_and(|observation| {
            now.saturating_duration_since(observation.observed_at) <= self.pending_ttl
        });
        if !is_fresh {
            pending.remove(session_id);
        }
        is_fresh
    }

    fn purge_expired(&self) -> usize {
        let now = Instant::now();
        let mut pending = self
            .pending_by_session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        pending.purge_expired(now, self.pending_ttl)
    }

    fn take(&self, connection_id: &ConnectionId) -> Option<InboundConnectionContext> {
        let mut entry = self.by_connection.get_mut(connection_id)?;
        match std::mem::replace(entry.value_mut(), SipInboundContextState::Consumed) {
            SipInboundContextState::Available(context) => Some(*context),
            SipInboundContextState::Consumed => None,
        }
    }

    fn discard(&self, connection_id: &ConnectionId) {
        if let Some(mut entry) = self.by_connection.get_mut(connection_id) {
            *entry = SipInboundContextState::Consumed;
        }
    }

    fn forget(&self, session_id: &SessionId, connection_id: &ConnectionId) {
        self.forget_pending(session_id);
        self.by_connection.remove(connection_id);
    }

    fn forget_pending(&self, session_id: &SessionId) {
        self.pending_by_session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(session_id);
    }

    fn clear(&self) {
        self.pending_by_session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.by_connection.clear();
    }

    #[cfg(test)]
    fn pending_len(&self) -> usize {
        self.pending_by_session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

/// SIP-protocol adapter. Wraps an [`UnifiedCoordinator`]; every
/// `ConnectionAdapter` method dispatches to it.
pub struct SipAdapter {
    /// Weak self-reference used by retained supervisors. Tasks never retain
    /// the adapter that owns their route registry.
    self_weak: Weak<SipAdapter>,
    coordinator: Arc<UnifiedCoordinator>,
    /// rvoip-core ConnectionId → SIP api SessionId.
    by_connection: Arc<DashMap<ConnectionId, SipConnectionBinding>>,
    /// SIP api SessionId → rvoip-core ConnectionId. Used by the event
    /// translator task to map outgoing api::Event → AdapterEvent.
    by_session: Arc<DashMap<SessionId, SipSessionBinding>>,
    /// Serializes paired forward/reverse mapping changes and exact removal.
    mapping_lock: StdMutex<()>,
    /// Route-lifetime transfer history. Every access is serialized by
    /// `mapping_lock` so reservation and exact epoch validation are atomic.
    transfer_attempts: DashMap<ConnectionId, SipTransferAttemptState>,
    /// Configurable active-route limit. Admission identity and anti-reuse are
    /// owned solely by the coordinator's `SessionLeaseAuthority`.
    active_connection_budget: AtomicUsize,
    /// One retained route owns local preparation, activation, event staging,
    /// media binding, receipt capture, and terminal compensation.
    outbound_routes: DashMap<ConnectionId, Arc<SipOutboundRoute>>,
    out_tx: mpsc::Sender<OrchestratorAdapterEvent>,
    /// Single-take receiver for [`ConnectionAdapter::subscribe_events`].
    out_rx: StdMutex<Option<mpsc::Receiver<OrchestratorAdapterEvent>>>,
    /// Cache of `SipMediaStream` instances. One stream per connection —
    /// the orchestrator-side `frames_in() / frames_out()` channels are
    /// single-take, so caching lets the orchestrator hand the same
    /// handle to the bridge pump and to a stats reader. Populated
    /// eagerly at connection-construction time so consumers that
    /// inspect `Connection.streams` off the `InboundConnection` event
    /// see a non-empty vec (QUIC/WT parity, gap plan §2.2).
    streams_cache: Arc<DashMap<ConnectionId, Arc<crate::media_stream::SipMediaStream>>>,
    /// Calls whose media key agreement failed (`MediaSecurityFailed`), so
    /// their terminal event reports the failure instead of a normal end.
    media_security_failures: DashMap<SessionId, crate::api::events::MediaSecurityFailure>,
    inbound_contexts: Arc<SipInboundContextStore>,
    authenticated_inbound_sessions: DashMap<SessionId, ()>,
    lifecycle: AdapterLifecycleSinkSlot,
    translator_cancel: watch::Sender<bool>,
    retained_tasks: Arc<RetainedTasks>,
    /// Bounds concurrently retained inbound rejections.
    inbound_rejection_slots: Arc<tokio::sync::Semaphore>,
    /// Exact lifetimes whose rejection a retained task owns.
    inbound_rejections: Arc<DashMap<SessionRegistryHandle, ()>>,
    /// Exact lifetimes with a retained reclaim in flight (an inbound end
    /// reclaim or an orphan reclaim). The orphan sweeper treats them as owned.
    session_reclaims: Arc<DashMap<SessionRegistryHandle, ()>>,
    /// Bounds concurrent orphan reclaims; the rest wait for a later pass.
    orphan_reclaim_slots: Arc<tokio::sync::Semaphore>,
    /// Ownerless call sessions found by the last orphan sweep, by state.
    orphan_sessions_by_state: StdMutex<Vec<(&'static str, u64)>>,
    draining: AtomicBool,
    drained: AtomicBool,
    /// The first destructive drain failure is sticky. Once route ownership
    /// has been retired, a later invocation must not infer success merely
    /// because the registries are empty.
    drain_failure: StdMutex<Option<String>>,
    #[cfg(test)]
    force_drain_compensation_failure: AtomicBool,
    #[cfg(test)]
    inbound_rejection_test_gate: StdMutex<Option<InboundRejectionTestGate>>,
    /// Stream to cache for the next mapped connection instead of a fresh one.
    #[cfg(test)]
    next_test_stream: StdMutex<Option<Arc<crate::media_stream::SipMediaStream>>>,
    drain_gate: AsyncMutex<()>,
    observer_registered: AtomicBool,
    inbound_invite_observer_id: u64,
    /// Set when the orchestrator takes the event stream
    /// (`subscribe_orchestrator_events`). The orchestrator only logs
    /// unmapped `Native` events at debug, so they are then formatted and
    /// sent only while that log is enabled.
    events_feed_orchestrator: AtomicBool,
}

/// Marks one exact lifetime as owned by a retained inbound rejection.
///
/// Removal on drop survives task cancellation and panic, and keying by the
/// exact handle means a newer incarnation of the same call is never erased.
struct InboundRejectionOwner {
    jobs: Arc<DashMap<SessionRegistryHandle, ()>>,
    handle: SessionRegistryHandle,
}

impl Drop for InboundRejectionOwner {
    fn drop(&mut self) {
        self.jobs.remove(&self.handle);
    }
}

/// Marks one exact lifetime as having a retained reclaim in flight until
/// dropped, so the orphan sweeper never races that reclaim's own bounds.
struct SessionReclaimClaim {
    jobs: Arc<DashMap<SessionRegistryHandle, ()>>,
    handle: SessionRegistryHandle,
}

impl Drop for SessionReclaimClaim {
    fn drop(&mut self) {
        self.jobs.remove(&self.handle);
    }
}

/// Owns the core terminal of an inbound reject after its route epoch has been
/// retired.
///
/// The orchestrator bounds `reject` with an attempt timeout. If that cancels
/// the future between `forget_epoch` and terminal delivery, a later session
/// event finds no mapped epoch, so the orchestrator's admission quarantine
/// (and with it the connection ID) is never resolved. Dropping an armed owner
/// delivers the terminal from retained work instead.
struct RejectTerminalOwner {
    lifecycle: AdapterLifecycleSinkSlot,
    out_tx: mpsc::Sender<OrchestratorAdapterEvent>,
    retained_tasks: Arc<RetainedTasks>,
    event: Option<AdapterEvent>,
}

impl RejectTerminalOwner {
    fn new(adapter: &SipAdapter, event: AdapterEvent) -> Self {
        Self {
            lifecycle: adapter.lifecycle.clone(),
            out_tx: adapter.out_tx.clone(),
            retained_tasks: Arc::clone(&adapter.retained_tasks),
            event: Some(event),
        }
    }

    /// Deliver the terminal inline and disarm the drop compensation.
    async fn deliver(mut self, source: &'static str) {
        if let Some(event) = self.event.clone() {
            SipAdapter::deliver_terminal_event_to(&self.lifecycle, &self.out_tx, event, source)
                .await;
        }
        self.event = None;
    }
}

impl Drop for RejectTerminalOwner {
    fn drop(&mut self) {
        let Some(event) = self.event.take() else {
            return;
        };
        crate::cleanup_diag::record_cancelled_reject_terminal();
        let lifecycle = self.lifecycle.clone();
        let out_tx = self.out_tx.clone();
        let spawned = self.retained_tasks.spawn_or_child(async move {
            SipAdapter::deliver_terminal_event_to(&lifecycle, &out_tx, event, "reject-cancelled")
                .await;
        });
        if !spawned {
            warn!("SipAdapter could not retain a cancelled reject terminal after drain");
        }
    }
}

/// Holds inbound rejections inside their exact teardown until a test
/// releases them, so tests can observe translator progress meanwhile.
#[cfg(test)]
#[derive(Clone)]
struct InboundRejectionTestGate {
    entered: Arc<tokio::sync::Semaphore>,
    release: Arc<tokio::sync::Semaphore>,
}

#[cfg(test)]
impl InboundRejectionTestGate {
    fn install(adapter: &SipAdapter) -> Self {
        let gate = Self {
            entered: Arc::new(tokio::sync::Semaphore::new(0)),
            release: Arc::new(tokio::sync::Semaphore::new(0)),
        };
        *adapter
            .inbound_rejection_test_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(gate.clone());
        gate
    }

    async fn pass(&self) {
        self.entered.add_permits(1);
        self.release
            .acquire()
            .await
            .expect("inbound rejection test gate closed")
            .forget();
    }
}

impl SipAdapter {
    /// Trigger the production media-driver failure monitor for a live route.
    /// This hook is absent from ordinary builds.
    #[cfg(feature = "test-hooks")]
    pub fn inject_media_failure_for_test(&self, connection_id: &ConnectionId) -> CoreResult<()> {
        let stream = self
            .streams_cache
            .get(connection_id)
            .ok_or_else(|| RvoipError::ConnectionNotFound(connection_id.clone()))?;
        if stream.inject_failure_for_test() {
            Ok(())
        } else {
            Err(RvoipError::InvalidState(
                "SIP media stream is already terminal",
            ))
        }
    }

    fn outbound_originate_context(
        request: &OriginateRequest,
    ) -> CoreResult<Arc<SipOriginateContext>> {
        let context = if request.context.is_empty() {
            Arc::new(SipOriginateContext::default())
        } else {
            request
                .context
                .downcast_arc::<SipOriginateContext>()
                .ok_or(RvoipError::AdmissionRejected(
                    "outbound SIP originate context type mismatch",
                ))?
        };
        context.validate().map_err(|_| {
            RvoipError::AdmissionRejected("outbound SIP originate context failed validation")
        })?;
        Ok(context)
    }

    fn validate_outbound_target(target: &str) -> CoreResult<()> {
        if target.is_empty()
            || target.len() > MAX_SIP_OUTBOUND_TARGET_BYTES
            || target.chars().any(char::is_control)
        {
            return Err(RvoipError::AdmissionRejected(
                "outbound SIP target failed local validation",
            ));
        }
        let uri = Uri::from_str(target).map_err(|_| {
            RvoipError::AdmissionRejected("outbound SIP target failed local validation")
        })?;
        if !matches!(uri.scheme, Scheme::Sip | Scheme::Sips) {
            return Err(RvoipError::AdmissionRejected(
                "outbound SIP target must use sip or sips",
            ));
        }
        Ok(())
    }

    /// Construct from a fully-configured [`UnifiedCoordinator`]. Spawns the
    /// background event-translation task; the returned `Arc<SipAdapter>` is
    /// what gets registered with [`rvoip_core::Orchestrator::register`].
    pub async fn new(coordinator: Arc<UnifiedCoordinator>) -> crate::errors::Result<Arc<Self>> {
        Self::new_with_inbound_context_policy(coordinator, SipInboundContextPolicy::default()).await
    }

    /// Construct with an explicit allowlist for sanitized inbound SIP
    /// signaling metadata. The routing hint is always derived solely from the
    /// parsed Request-URI username and is never taken from a header.
    pub async fn new_with_inbound_context_policy(
        coordinator: Arc<UnifiedCoordinator>,
        policy: SipInboundContextPolicy,
    ) -> crate::errors::Result<Arc<Self>> {
        // Open the event subscription before installing the synchronous
        // observer. Calls already in flight before installation safely have no
        // context; calls observed after installation cannot outrun this
        // receiver and lose their matching IncomingCall event.
        let mut events = coordinator.events_with_control().await?;
        let limits = SipInboundLimits::for_call_capacity(coordinator.sip_adapter_call_capacity());
        let (out_tx, out_rx) = mpsc::channel(limits.event_capacity);
        let (translator_cancel, mut translator_cancel_rx) = watch::channel(false);
        let context_reaper_cancel_rx = translator_cancel.subscribe();
        let retained_tasks = RetainedTasks::new();
        let inbound_contexts = Arc::new(SipInboundContextStore {
            max_pending: limits.pending_context_capacity,
            ..SipInboundContextStore::default()
        });
        let contexts_for_observer = Arc::downgrade(&inbound_contexts);
        let inbound_invite_observer_id = coordinator.add_inbound_invite_observer(Arc::new(
            move |observation: InboundInviteObservation| {
                let Some(contexts) = contexts_for_observer.upgrade() else {
                    return;
                };
                let session_id = observation.session_id.clone();
                let principal = observation.principal.clone();
                let captured = policy.capture(&observation);
                let admitted = match captured {
                    Ok(context) => contexts.observe(session_id, principal, context),
                    Err(error) => {
                        warn!(
                            ?error,
                            "SipAdapter rejected malformed inbound signaling context"
                        );
                        contexts.observe_rejected(session_id, principal, error)
                    }
                };
                // First observation wins. Retransmitted/replayed INVITE
                // notifications cannot replace a context already tied to the
                // session's authenticated request.
                if !admitted {
                    warn!("SipAdapter inbound context admission capacity reached");
                }
            },
        ))?;
        let adapter = Arc::new_cyclic(|self_weak| Self {
            self_weak: self_weak.clone(),
            coordinator: Arc::clone(&coordinator),
            by_connection: Arc::new(DashMap::new()),
            by_session: Arc::new(DashMap::new()),
            mapping_lock: StdMutex::new(()),
            transfer_attempts: DashMap::new(),
            active_connection_budget: AtomicUsize::new(DEFAULT_SIP_ACTIVE_CONNECTION_BUDGET),
            outbound_routes: DashMap::new(),
            out_tx: out_tx.clone(),
            out_rx: StdMutex::new(Some(out_rx)),
            streams_cache: Arc::new(DashMap::new()),
            media_security_failures: DashMap::new(),
            inbound_contexts,
            authenticated_inbound_sessions: DashMap::new(),
            lifecycle: AdapterLifecycleSinkSlot::default(),
            translator_cancel,
            retained_tasks: Arc::clone(&retained_tasks),
            inbound_rejection_slots: Arc::new(tokio::sync::Semaphore::new(
                SIP_INBOUND_REJECTION_CONCURRENCY,
            )),
            inbound_rejections: Arc::new(DashMap::new()),
            session_reclaims: Arc::new(DashMap::new()),
            orphan_reclaim_slots: Arc::new(tokio::sync::Semaphore::new(
                crate::orphan_sweep::ORPHAN_RECLAIM_CONCURRENCY,
            )),
            orphan_sessions_by_state: StdMutex::new(Vec::new()),
            draining: AtomicBool::new(false),
            drained: AtomicBool::new(false),
            drain_failure: StdMutex::new(None),
            #[cfg(test)]
            force_drain_compensation_failure: AtomicBool::new(false),
            #[cfg(test)]
            inbound_rejection_test_gate: StdMutex::new(None),
            #[cfg(test)]
            next_test_stream: StdMutex::new(None),
            drain_gate: AsyncMutex::new(()),
            observer_registered: AtomicBool::new(true),
            inbound_invite_observer_id,
            events_feed_orchestrator: AtomicBool::new(false),
        });

        // Subscribe to the coordinator's typed event stream and spawn the
        // translator task. EventReceiver yields api::Event values; we map
        // each into AdapterEvent and forward.
        let me = Arc::downgrade(&adapter);
        let translator_spawned = retained_tasks.spawn(async move {
            loop {
                tokio::select! {
                    changed = translator_cancel_rx.changed() => {
                        if changed.is_err() || *translator_cancel_rx.borrow() {
                            break;
                        }
                    }
                    event = events.next() => {
                        let Some(event) = event else {
                            break;
                        };
                        let Some(adapter) = me.upgrade() else {
                            break;
                        };
                        adapter.translate_api_event(event).await;
                    }
                }
            }
            debug!("SipAdapter event translator stream ended");
        });
        debug_assert!(translator_spawned);
        // The orphan sweeper shares the context reaper's retained task, so
        // the adapter's permanent task count is unchanged.
        let orphan_sweep = coordinator
            .session_cleanup_config()
            .orphan_session_ttl
            .map(crate::orphan_sweep::OrphanSweepConfig::with_ttl);
        let reaper_spawned = adapter.retained_tasks.spawn(Self::run_adapter_maintenance(
            Arc::downgrade(&adapter),
            Arc::downgrade(&adapter.inbound_contexts),
            context_reaper_cancel_rx,
            PENDING_SIP_INBOUND_CONTEXT_REAPER_INTERVAL,
            orphan_sweep,
        ));
        debug_assert!(reaper_spawned);

        Ok(adapter)
    }

    /// Build a coordinator from `Config` and install an explicit inbound
    /// context policy.
    pub async fn from_config_with_inbound_context_policy(
        config: ApiConfig,
        policy: SipInboundContextPolicy,
    ) -> crate::errors::Result<Arc<Self>> {
        let coordinator = UnifiedCoordinator::new(config).await?;
        Self::new_with_inbound_context_policy(coordinator, policy).await
    }

    /// Convenience: build a coordinator from `Config` and wrap it.
    pub async fn from_config(config: ApiConfig) -> crate::errors::Result<Arc<Self>> {
        let coordinator = UnifiedCoordinator::new(config).await?;
        Self::new(coordinator).await
    }

    /// Build a coordinator whose SIP listener enforces the supplied policy,
    /// then wrap it as a core adapter.
    pub async fn from_config_with_listener_auth(
        config: ApiConfig,
        policy: crate::auth::SipListenerAuthPolicy,
    ) -> crate::errors::Result<Arc<Self>> {
        let coordinator = UnifiedCoordinator::new_with_listener_auth(config, policy).await?;
        Self::new(coordinator).await
    }

    /// Borrow the underlying coordinator (for code that needs both surfaces
    /// during the carve transition — e.g. server::*  helpers).
    pub fn coordinator(&self) -> &Arc<UnifiedCoordinator> {
        &self.coordinator
    }

    /// Whether this adapter has crossed its one-way admission/drain boundary.
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }

    /// Number of adapter-owned supervisors that have not yet terminated.
    /// This is intended for shutdown diagnostics and leak assertions.
    pub fn retained_task_count(&self) -> usize {
        self.retained_tasks.count()
    }

    /// Exact number of RTP/RTCP ports currently leased by this adapter's
    /// coordinator-owned SIP media controller.
    pub async fn allocated_media_port_count(&self) -> usize {
        self.coordinator.allocated_media_port_count().await
    }

    fn prior_drain_failure(&self) -> Option<RvoipError> {
        self.drain_failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .map(RvoipError::Adapter)
    }

    fn fail_drain(&self, message: impl Into<String>) -> RvoipError {
        let mut failure = self
            .drain_failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let message = message.into();
        let retained = failure.get_or_insert(message);
        RvoipError::Adapter(retained.clone())
    }

    /// Stop admission, compensate every live SIP route, and wait until every
    /// adapter-owned task and media driver has terminated.
    ///
    /// Outbound routes use their retained wire phase: prepared routes remain
    /// zero-wire, while possibly-sent routes receive CANCEL/BYE cleanup.
    /// Inbound routes are rejected before answer and hung up after answer.
    /// This operation is idempotent but intentionally one-way.
    pub async fn drain(&self) -> CoreResult<()> {
        let adapter = self.self_weak.upgrade().ok_or_else(|| {
            RvoipError::Adapter("SIP adapter drain supervisor is unavailable".to_string())
        })?;
        let panic_owner = Arc::clone(&adapter);
        let driver = tokio::spawn(async move {
            match std::panic::AssertUnwindSafe(adapter.drain_inner())
                .catch_unwind()
                .await
            {
                Ok(result) => result,
                Err(_) => Err(panic_owner.fail_drain("SIP adapter drain driver panicked")),
            }
        });
        match driver.await {
            Ok(result) => result,
            Err(error) => Err(self.fail_drain(format!(
                "SIP adapter drain driver stopped unexpectedly: {error}"
            ))),
        }
    }

    /// Cancellation-safe destructive drain driver. The public waiter owns
    /// only a Tokio join handle; dropping that waiter detaches this future and
    /// leaves the adapter-owned `Arc` alive until cleanup converges.
    async fn drain_inner(self: Arc<Self>) -> CoreResult<()> {
        let _drain = self.drain_gate.lock().await;
        if self.drained.load(Ordering::Acquire) {
            return Ok(());
        }
        if let Some(failure) = self.prior_drain_failure() {
            return Err(failure);
        }

        let (outbound, inbound) = {
            let _mapping = self
                .mapping_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.draining.store(true, Ordering::Release);
            self.coordinator.mark_options_draining();

            let outbound = self
                .outbound_routes
                .iter()
                .map(|entry| Arc::clone(entry.value()))
                .collect::<Vec<_>>();
            let inbound_connection_ids = self
                .by_connection
                .iter()
                .filter(|entry| !self.outbound_routes.contains_key(entry.key()))
                .map(|entry| entry.key().clone())
                .collect::<Vec<_>>();
            let inbound_epochs = inbound_connection_ids
                .iter()
                .filter_map(|connection_id| self.route_epoch_for_connection_locked(connection_id))
                .collect::<Vec<_>>();
            let mut inbound = Vec::with_capacity(inbound_epochs.len());
            for epoch in inbound_epochs {
                let stream = self
                    .remove_epoch_locked(&epoch)
                    .and_then(|removed| removed.stream);
                inbound.push((epoch, stream));
            }
            (outbound, inbound)
        };

        self.translator_cancel.send_replace(true);
        if self.observer_registered.swap(false, Ordering::AcqRel) {
            self.coordinator
                .remove_inbound_invite_observer(self.inbound_invite_observer_id);
        }

        let outbound_results = outbound.clone();
        for route in outbound {
            route.complete_activation_failure(SipActivationFailure::RouteEnded);
            let terminal = AdapterEvent::Ended {
                connection_id: route.connection_id.clone(),
                reason: EndReason::BridgeTorn,
            };
            begin_outbound_cleanup(
                self.self_weak.clone(),
                Arc::clone(&self.coordinator),
                route,
                self.lifecycle.clone(),
                self.out_tx.clone(),
                Some(terminal),
                "adapter-drain-outbound",
            );
        }

        let mut spawn_failed = false;
        let mut inbound_results = Vec::with_capacity(inbound.len());
        let fast_auto_accept = self.coordinator.fast_auto_accept_incoming_calls();
        for (epoch, stream) in inbound {
            if let Some(stream) = stream.as_ref() {
                stream.request_close();
            }
            let coordinator = Arc::clone(&self.coordinator);
            let lifecycle = self.lifecycle.clone();
            let events = self.out_tx.clone();
            let cleanup_result = Arc::new(AtomicBool::new(false));
            inbound_results.push(Arc::clone(&cleanup_result));
            if !self.retained_tasks.spawn(run_inbound_drain(
                coordinator,
                epoch,
                stream,
                fast_auto_accept,
                lifecycle,
                events,
                cleanup_result,
            )) {
                spawn_failed = true;
            }
        }

        for stream in self.streams_cache.iter() {
            stream.value().request_close();
        }
        self.retained_tasks.close();
        if tokio::time::timeout(SIP_ADAPTER_DRAIN_TIMEOUT, self.retained_tasks.wait_idle())
            .await
            .is_err()
        {
            return Err(self.fail_drain(format!(
                "SIP adapter drain timed out with {} retained tasks",
                self.retained_tasks.count()
            )));
        }
        if spawn_failed {
            return Err(
                self.fail_drain("SIP adapter drain could not retain an inbound cleanup task")
            );
        }
        if self.retained_tasks.panicked() {
            return Err(self.fail_drain("SIP adapter retained task panicked during drain"));
        }
        #[cfg(test)]
        let forced_compensation_failure = self
            .force_drain_compensation_failure
            .load(Ordering::Acquire);
        #[cfg(not(test))]
        let forced_compensation_failure = false;
        if forced_compensation_failure
            || outbound_results
                .iter()
                .any(|route| route.cleanup_result() != Some(true))
            || inbound_results
                .iter()
                .any(|result| !result.load(Ordering::Acquire))
        {
            return Err(self
                .fail_drain("SIP adapter drain could not complete network or media compensation"));
        }

        let registry_empty = {
            let _mapping = self
                .mapping_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.by_connection.is_empty()
                && self.by_session.is_empty()
                && self.transfer_attempts.is_empty()
                && self.outbound_routes.is_empty()
                && self.streams_cache.is_empty()
                && self.authenticated_inbound_sessions.is_empty()
        };
        if !registry_empty {
            return Err(
                self.fail_drain("SIP adapter drain completed with live lifecycle registry entries")
            );
        }
        self.inbound_contexts.clear();
        self.drained.store(true, Ordering::Release);
        Ok(())
    }

    /// Drain the adapter and then stop the underlying SIP coordinator.
    pub async fn shutdown(&self) -> CoreResult<()> {
        let drain = self.drain().await;
        let coordinator = self
            .coordinator
            .shutdown_gracefully(Some(SIP_ADAPTER_DRAIN_TIMEOUT))
            .await
            .map_err(|error| RvoipError::Adapter(format!("SIP shutdown failed: {error}")));

        match (drain, coordinator) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(drain), Ok(())) => Err(drain),
            (Ok(()), Err(coordinator)) => Err(coordinator),
            (Err(drain), Err(coordinator)) => Err(RvoipError::Adapter(format!(
                "SIP adapter drain and coordinator shutdown both failed: drain={drain}; shutdown={coordinator}"
            ))),
        }
    }

    fn take_atomic_events(&self) -> CoreResult<mpsc::Receiver<OrchestratorAdapterEvent>> {
        self.out_rx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
            .ok_or(RvoipError::InvalidState(
                "SipAdapter event stream already consumed",
            ))
    }

    /// Subscribe directly while retaining the historical authenticated
    /// inbound sequence (`InboundConnection`, then `PrincipalAuthenticated`).
    pub fn try_subscribe_events(&self) -> CoreResult<mpsc::Receiver<AdapterEvent>> {
        self.take_atomic_events()
            .map(|events| legacy_normalized_event_receiver(events, 512))
    }

    /// Opt in to the raw one-item authenticated inbound stream used by the
    /// Orchestrator.
    pub fn try_subscribe_atomic_events(
        &self,
    ) -> CoreResult<mpsc::Receiver<OrchestratorAdapterEvent>> {
        self.take_atomic_events()
    }

    fn route_epoch_for_session_locked(&self, session_id: &SessionId) -> Option<SipRouteEpoch> {
        let binding = self.by_session.get(session_id)?;
        let reverse = self.by_connection.get(&binding.connection_id)?;
        if reverse.session_id != *session_id || !reverse.owner.equivalent(&binding.owner) {
            return None;
        }
        Some(SipRouteEpoch {
            session_id: session_id.clone(),
            connection_id: binding.connection_id.clone(),
            owner: binding.owner.epoch_owner()?,
        })
    }

    fn route_epoch_for_connection_locked(
        &self,
        connection_id: &ConnectionId,
    ) -> Option<SipRouteEpoch> {
        let binding = self.by_connection.get(connection_id)?;
        let reverse = self.by_session.get(&binding.session_id)?;
        if reverse.connection_id != *connection_id || !reverse.owner.equivalent(&binding.owner) {
            return None;
        }
        Some(SipRouteEpoch {
            session_id: binding.session_id.clone(),
            connection_id: connection_id.clone(),
            owner: binding.owner.epoch_owner()?,
        })
    }

    fn epoch_is_current_locked(&self, epoch: &SipRouteEpoch) -> bool {
        self.route_epoch_for_connection_locked(&epoch.connection_id)
            .is_some_and(|current| current == *epoch)
    }

    fn current_session_handle(&self, session_id: &SessionId) -> Option<SessionRegistryHandle> {
        self.coordinator
            .helpers
            .state_machine
            .store
            .lifecycle_handle(session_id)
    }

    /// Promote a prepared outbound route to the exact coordinator lifetime
    /// created by its reserved-session INVITE.
    ///
    /// This is also called on cancellation/error boundaries. `send()` can be
    /// cancelled after admitting the reserved session but before returning
    /// its raw identifier; retaining the handle here keeps every later
    /// compensator fenced from a future reuse of that identifier.
    fn promote_outbound_route_if_admitted(
        &self,
        route: &Arc<SipOutboundRoute>,
    ) -> Option<SessionRegistryHandle> {
        let handle = self.current_session_handle(&route.session_id)?;
        let promoted = {
            let _mapping = self
                .mapping_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let epoch = self
                .route_epoch_for_connection_locked(&route.connection_id)
                .filter(|epoch| epoch.matches_route(route));
            epoch.and_then(|epoch| self.promote_prepared_epoch_locked(epoch, handle.clone()))
        }?;
        promoted.admitted_handle().cloned()
    }

    fn promote_prepared_epoch_locked(
        &self,
        epoch: SipRouteEpoch,
        handle: SessionRegistryHandle,
    ) -> Option<SipRouteEpoch> {
        if handle.session_id() != &epoch.session_id {
            return None;
        }
        match epoch.owner {
            SipRouteEpochOwner::Admitted(existing) => {
                (existing == handle).then_some(SipRouteEpoch {
                    session_id: epoch.session_id,
                    connection_id: epoch.connection_id,
                    owner: SipRouteEpochOwner::Admitted(existing),
                })
            }
            SipRouteEpochOwner::Prepared(route) => {
                if !route.attach_lifecycle_handle(handle.clone()) {
                    return None;
                }
                let owner = SipRouteBindingOwner::Admitted(handle.clone());
                self.by_session.insert(
                    epoch.session_id.clone(),
                    SipSessionBinding {
                        connection_id: epoch.connection_id.clone(),
                        owner: owner.clone(),
                    },
                );
                self.by_connection.insert(
                    epoch.connection_id.clone(),
                    SipConnectionBinding {
                        session_id: epoch.session_id.clone(),
                        owner,
                        failed_media: None,
                    },
                );
                Some(SipRouteEpoch {
                    session_id: epoch.session_id,
                    connection_id: epoch.connection_id,
                    owner: SipRouteEpochOwner::Admitted(handle),
                })
            }
        }
    }

    /// Lookup-only route resolution for every event after initial inbound
    /// admission. A prepared outbound route may be promoted once the shared
    /// session authority has admitted it, but a raw late event never creates a
    /// new mapping.
    fn existing_mapped_epoch(&self, session_id: &SessionId) -> Option<SipRouteEpoch> {
        let current_handle = self.current_session_handle(session_id);
        let _mapping = self
            .mapping_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let epoch = self.route_epoch_for_session_locked(session_id)?;
        match (&epoch.owner, current_handle) {
            (SipRouteEpochOwner::Prepared(_), Some(handle)) => {
                self.promote_prepared_epoch_locked(epoch, handle)
            }
            (SipRouteEpochOwner::Prepared(_), None) => Some(epoch),
            (SipRouteEpochOwner::Admitted(existing), Some(handle)) if existing == &handle => {
                Some(epoch)
            }
            (SipRouteEpochOwner::Admitted(_), _) => None,
        }
    }

    /// Resolve a route for an already-published terminal API event, or for
    /// what the peer sent before it: a message, a transfer result or a digit.
    ///
    /// Terminal publication deliberately precedes coordinator/session release,
    /// but the adapter's event translator may observe that publication only
    /// after the exact session handle has retired. In that window the adapter
    /// mapping is the last retained exact owner and must still be removable.
    /// A different current handle for the same raw `SessionId` remains a hard
    /// fence so a delayed terminal event cannot retire a reused generation.
    fn existing_mapped_terminal_epoch(&self, session_id: &SessionId) -> Option<SipRouteEpoch> {
        let current_handle = self.current_session_handle(session_id);
        let _mapping = self
            .mapping_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let epoch = self.route_epoch_for_session_locked(session_id)?;
        match (&epoch.owner, current_handle) {
            (SipRouteEpochOwner::Prepared(_), Some(handle)) => {
                self.promote_prepared_epoch_locked(epoch, handle)
            }
            (SipRouteEpochOwner::Prepared(_), None) => Some(epoch),
            (SipRouteEpochOwner::Admitted(existing), Some(handle)) if existing == &handle => {
                Some(epoch)
            }
            (SipRouteEpochOwner::Admitted(_), Some(_)) => None,
            (SipRouteEpochOwner::Admitted(_), None) => Some(epoch),
        }
    }

    /// Admit the first inbound adapter route only when the coordinator already
    /// exposes the exact shared session handle.
    fn ensure_mapped_epoch(&self, session_id: SessionId) -> Option<SipRouteEpoch> {
        let handle = self.current_session_handle(&session_id)?;
        let _mapping = self
            .mapping_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(epoch) = self.route_epoch_for_session_locked(&session_id) {
            return self.promote_prepared_epoch_locked(epoch, handle);
        }
        if self.draining.load(Ordering::Acquire)
            || self.by_session.len() >= self.active_connection_budget.load(Ordering::Acquire)
        {
            return None;
        }
        let connection_id = ConnectionId::new();
        if self.transfer_attempts.contains_key(&connection_id) {
            return None;
        }
        let owner = SipRouteBindingOwner::Admitted(handle.clone());
        self.by_session.insert(
            session_id.clone(),
            SipSessionBinding {
                connection_id: connection_id.clone(),
                owner: owner.clone(),
            },
        );
        self.by_connection.insert(
            connection_id.clone(),
            SipConnectionBinding {
                session_id: session_id.clone(),
                owner,
                failed_media: None,
            },
        );
        Some(SipRouteEpoch {
            session_id,
            connection_id,
            owner: SipRouteEpochOwner::Admitted(handle),
        })
    }

    #[cfg(test)]
    fn ensure_mapped(&self, session_id: SessionId) -> Option<ConnectionId> {
        self.ensure_mapped_epoch(session_id)
            .map(|epoch| epoch.connection_id)
    }

    fn reserve_outbound_route(&self, route: Arc<SipOutboundRoute>) -> CoreResult<()> {
        let _mapping = self
            .mapping_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.draining.load(Ordering::Acquire)
            || self.by_session.contains_key(&route.session_id)
            || self.by_connection.contains_key(&route.connection_id)
            || self.transfer_attempts.contains_key(&route.connection_id)
            || self.outbound_routes.contains_key(&route.connection_id)
            || self.streams_cache.contains_key(&route.connection_id)
            || self.by_session.len() >= self.active_connection_budget.load(Ordering::Acquire)
        {
            return Err(RvoipError::AdmissionRejected(
                "SIP outbound lifecycle reservation was unavailable",
            ));
        }
        let owner = SipRouteBindingOwner::Prepared(Arc::downgrade(&route));
        self.by_session.insert(
            route.session_id.clone(),
            SipSessionBinding {
                connection_id: route.connection_id.clone(),
                owner: owner.clone(),
            },
        );
        self.by_connection.insert(
            route.connection_id.clone(),
            SipConnectionBinding {
                session_id: route.session_id.clone(),
                owner,
                failed_media: None,
            },
        );
        self.streams_cache
            .insert(route.connection_id.clone(), Arc::clone(&route.stream));
        self.outbound_routes
            .insert(route.connection_id.clone(), route);
        Ok(())
    }

    fn adapter_event_connection_id(event: &AdapterEvent) -> Option<&ConnectionId> {
        match event {
            AdapterEvent::InboundConnection { connection } => Some(&connection.id),
            AdapterEvent::Connected { connection_id }
            | AdapterEvent::Progress { connection_id, .. }
            | AdapterEvent::Authenticated { connection_id, .. }
            | AdapterEvent::PrincipalAuthenticated { connection_id, .. }
            | AdapterEvent::Ended { connection_id, .. }
            | AdapterEvent::Failed { connection_id, .. }
            | AdapterEvent::Dtmf { connection_id, .. }
            | AdapterEvent::Quality { connection_id, .. }
            | AdapterEvent::MediaCommitted { connection_id, .. }
            | AdapterEvent::Message { connection_id, .. }
            | AdapterEvent::DataMessage { connection_id, .. }
            | AdapterEvent::TransferStatus { connection_id, .. }
            | AdapterEvent::StepUpResponse { connection_id, .. } => Some(connection_id),
            _ => None,
        }
    }

    /// Configure the maximum number of active SIP mappings. The second value
    /// remains source-compatible but retirement capacity is owned by the
    /// shared `SessionLeaseAuthority` and is intentionally ignored here.
    pub fn configure_lifecycle_limits(
        &self,
        active_connections: usize,
        _retired_sessions: usize,
    ) -> CoreResult<()> {
        if active_connections == 0 {
            return Err(RvoipError::InvalidState(
                "SIP active-connection capacity must be non-zero",
            ));
        }
        let _mapping = self
            .mapping_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.by_session.is_empty() {
            return Err(RvoipError::InvalidState(
                "SIP lifecycle limits cannot change after route admission",
            ));
        }
        self.active_connection_budget
            .store(active_connections, Ordering::Release);
        Ok(())
    }

    #[cfg(test)]
    async fn run_pending_context_reaper(
        contexts: Weak<SipInboundContextStore>,
        cancel: watch::Receiver<bool>,
        interval: Duration,
    ) {
        Self::run_adapter_maintenance(Weak::new(), contexts, cancel, interval, None).await;
    }

    /// Purge expired inbound contexts every `interval` and, when the orphan
    /// sweeper is on, run one orphan sweep pass every sweep interval.
    async fn run_adapter_maintenance(
        adapter: Weak<SipAdapter>,
        contexts: Weak<SipInboundContextStore>,
        mut cancel: watch::Receiver<bool>,
        interval: Duration,
        orphan_sweep: Option<crate::orphan_sweep::OrphanSweepConfig>,
    ) {
        let mut tick = tokio::time::interval(interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tick.tick().await;
        let mut tracker = crate::orphan_sweep::OrphanTracker::default();
        let mut next_sweep =
            orphan_sweep.map(|config| tokio::time::Instant::now() + config.interval);
        loop {
            tokio::select! {
                changed = cancel.changed() => {
                    if changed.is_err() || *cancel.borrow() {
                        break;
                    }
                }
                _ = tick.tick() => {
                    let Some(contexts) = contexts.upgrade() else {
                        break;
                    };
                    let removed = contexts.purge_expired();
                    drop(contexts);
                    if removed > 0 {
                        debug!(removed, "SipAdapter purged expired inbound contexts");
                    }
                    let (Some(config), Some(due_at)) = (orphan_sweep, next_sweep) else {
                        continue;
                    };
                    let now = tokio::time::Instant::now();
                    if now < due_at {
                        continue;
                    }
                    next_sweep = Some(now + config.interval);
                    let Some(adapter) = adapter.upgrade() else {
                        break;
                    };
                    if !adapter.is_draining() {
                        adapter.orphan_sweep_pass(&mut tracker, now, config.ttl).await;
                    }
                }
            }
        }
    }

    /// Whether a lifetime has an owner that will end it: a route (so an
    /// orchestrator connection, or one being published or prepared), an
    /// observed INVITE the translator has not mapped yet, an in-flight
    /// rejection, or a retained reclaim.
    fn session_has_owner(&self, session_id: &SessionId, handle: &SessionRegistryHandle) -> bool {
        self.by_session.contains_key(session_id)
            || self.inbound_rejections.contains_key(handle)
            || self.session_reclaims.contains_key(handle)
            || self.inbound_contexts.has_pending(session_id)
    }

    /// Ownerless call sessions found by the last orphan sweep, by lifecycle
    /// state. Empty when the sweeper is off
    /// ([`SessionCleanupConfig::orphan_session_ttl`](crate::api::unified::SessionCleanupConfig::orphan_session_ttl))
    /// or has not run yet. A state that stays nonzero while the system is
    /// idle names the path that leaks; the sweeper reclaims those sessions
    /// once they pass the TTL.
    pub fn orphan_sessions_by_state(&self) -> Vec<(&'static str, u64)> {
        self.orphan_sessions_by_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// One orphan sweep pass. Classifies every session-store lifetime,
    /// records the ownerless ones by state, and hands each lifetime that has
    /// been ownerless for `ttl` with no new RTP to a bounded, retained
    /// reclaim. Returns how many reclaims it started.
    pub(crate) async fn orphan_sweep_pass(
        &self,
        tracker: &mut crate::orphan_sweep::OrphanTracker,
        now: tokio::time::Instant,
        ttl: Duration,
    ) -> usize {
        use crate::cleanup_diag::{
            record_orphan_session_reclaim_outcome, record_orphan_session_reclaim_started,
            OrphanSessionReclaimOutcome,
        };
        let rtp_coordinator = Arc::clone(&self.coordinator);
        let pass = tracker
            .pass(
                self.coordinator.orphan_sweep_entries(),
                now,
                ttl,
                |session_id: &SessionId, handle: &SessionRegistryHandle| {
                    self.session_has_owner(session_id, handle)
                },
                |session_id: SessionId| {
                    let coordinator = Arc::clone(&rtp_coordinator);
                    async move { coordinator.orphan_rtp_packets_received(&session_id).await }
                },
            )
            .await;
        *self
            .orphan_sessions_by_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = pass
            .orphans_by_state
            .iter()
            .map(|(state, count)| (*state, *count))
            .collect();
        let orphans = pass.orphans();
        let mut started = 0;
        for (handle, state) in pass.due {
            let Ok(permit) = Arc::clone(&self.orphan_reclaim_slots).try_acquire_owned() else {
                break;
            };
            match self.session_reclaims.entry(handle.clone()) {
                dashmap::mapref::entry::Entry::Occupied(_) => continue,
                dashmap::mapref::entry::Entry::Vacant(entry) => {
                    entry.insert(());
                }
            }
            let claim = SessionReclaimClaim {
                jobs: Arc::clone(&self.session_reclaims),
                handle: handle.clone(),
            };
            tracker.forget(&handle);
            let coordinator = Arc::clone(&self.coordinator);
            let mut draining = self.translator_cancel.subscribe();
            let reclaim_handle = handle.clone();
            let spawned = self.retained_tasks.spawn(async move {
                let (_permit, _claim) = (permit, claim);
                // A drain stops only this waiter, as every other bound here does.
                let outcome = tokio::select! {
                    outcome = coordinator.reclaim_orphan_session_exact(&reclaim_handle) => outcome,
                    _ = draining.wait_for(|draining| *draining) => {
                        OrphanSessionReclaimOutcome::TimedOut
                    }
                };
                record_orphan_session_reclaim_outcome(outcome);
            });
            if !spawned {
                break;
            }
            started += 1;
            if let Some(occurrences) = record_orphan_session_reclaim_started() {
                warn!(
                    session = %handle.session_id(),
                    state = crate::orphan_sweep::state_label(state),
                    ttl_ms = ttl.as_millis() as u64,
                    orphans,
                    occurrences,
                    "SIP session had no owner and no media past the orphan TTL; reclaiming it and its media port"
                );
            }
        }
        started
    }

    /// Remove exactly one authority-qualified route while holding
    /// `mapping_lock`.
    ///
    /// The paired maps, stream cache, outbound route, authentication marker,
    /// change as one registry transaction. A stale supervisor can therefore
    /// never retire a newer route that reused an identifier.
    fn remove_epoch_locked(&self, epoch: &SipRouteEpoch) -> Option<SipRemovedEpoch> {
        if !self.epoch_is_current_locked(epoch) {
            return None;
        }
        let owns_transfer_history = self
            .transfer_attempts
            .get(&epoch.connection_id)
            .is_some_and(|state| state.epoch == *epoch);
        if owns_transfer_history {
            self.transfer_attempts.remove(&epoch.connection_id);
        }
        self.by_connection.remove(&epoch.connection_id);
        self.by_session.remove(&epoch.session_id);
        let owns_outbound_route = self
            .outbound_routes
            .get(&epoch.connection_id)
            .is_some_and(|route| epoch.matches_route(route.value()));
        if owns_outbound_route {
            self.outbound_routes.remove(&epoch.connection_id);
        }
        self.authenticated_inbound_sessions
            .remove(&epoch.session_id);
        self.inbound_contexts
            .forget(&epoch.session_id, &epoch.connection_id);
        let stream = self
            .streams_cache
            .remove(&epoch.connection_id)
            .map(|(_, stream)| stream);
        Some(SipRemovedEpoch { stream })
    }

    fn close_stream_retained(&self, stream: Arc<crate::media_stream::SipMediaStream>) {
        stream.request_close();
        let spawned = self.retained_tasks.spawn(async move {
            let _ = tokio::time::timeout(
                SIP_RETAINED_TASK_TIMEOUT,
                (stream as Arc<dyn MediaStream>).close(),
            )
            .await;
        });
        if !spawned {
            debug!("SipAdapter stream close requested after retained-task admission closed");
        }
    }

    fn forget_epoch(&self, epoch: &SipRouteEpoch) -> bool {
        let removed = {
            let _mapping = self
                .mapping_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.remove_epoch_locked(epoch)
        };
        let Some(removed) = removed else {
            return false;
        };
        if let Some(stream) = removed.stream {
            self.close_stream_retained(stream);
        }
        true
    }

    /// Retained inbound end driver. It owns route retirement through terminal
    /// publication; a public `end` caller only joins its result, so
    /// cancelling that waiter cannot skip the core handoff after the
    /// coordinator finishes its wire BYE.
    async fn finish_inbound_end(
        self: Arc<Self>,
        epoch: SipRouteEpoch,
        reason: EndReason,
    ) -> CoreResult<()> {
        let lifecycle_handle = epoch
            .admitted_handle()
            .cloned()
            .ok_or(RvoipError::InvalidState(
                "SIP inbound route has no exact lifecycle authority",
            ))?;
        let removed = {
            let _mapping = self
                .mapping_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.remove_epoch_locked(&epoch)
        }
        .ok_or_else(|| RvoipError::ConnectionNotFound(epoch.connection_id.clone()))?;
        if let Some(stream) = removed.stream.as_ref() {
            stream.request_close();
        }
        // Both bounds stop only this waiter; the coordinator's retained hangup
        // keeps running. Before a BYE transaction exists nothing else bounds
        // the join (a session whose HangupCall never runs, for example behind
        // overflowing dispatch queues, would hold the orchestrator's end, and
        // with it the connection, for good). Once a BYE exists its Timer F
        // bounds the join, and the backstop still caps it.
        let cleanup = self.coordinator.session_cleanup_config();
        let inline_deadline = cleanup.inline_hangup_deadline;
        let backstop = cleanup.inbound_end_backstop;
        let bye_generation_before = self
            .coordinator
            .dialog_adapter()
            .outgoing_bye_generation_exact(&lifecycle_handle)
            .unwrap_or(0);
        // The stream close that `forget_epoch` would retain separately runs
        // inside this driver. Both operations progress independently and
        // neither holds the mapping lock.
        let (network_result, media_result) = tokio::join!(
            async {
                let joined = join_inbound_hangup(
                    self.coordinator.hangup_exact(&lifecycle_handle),
                    inline_deadline,
                    backstop,
                    || {
                        self.coordinator
                            .dialog_adapter()
                            .has_outgoing_bye_after_exact(&lifecycle_handle, bye_generation_before)
                    },
                )
                .await;
                match joined {
                    InboundHangupJoin::Completed(result) => result.map_err(Self::map_session_err),
                    InboundHangupJoin::InlineDeadlineExpired => {
                        crate::cleanup_diag::record_inline_hangup_deadline_expired();
                        warn!(
                            deadline_ms = inline_deadline.map_or(0, |deadline| deadline.as_millis()),
                            "SipAdapter inbound hangup passed its inline deadline before a BYE transaction existed; delivering terminal and reclaiming the session"
                        );
                        Err(RvoipError::Adapter(
                            INLINE_HANGUP_DEADLINE_EXPIRED.to_owned(),
                        ))
                    }
                    InboundHangupJoin::BackstopExpired => {
                        if let Some(occurrences) =
                            crate::cleanup_diag::record_inbound_end_backstop_expired()
                        {
                            warn!(
                                backstop_ms = backstop.map_or(0, |bound| bound.as_millis()),
                                occurrences,
                                "SipAdapter inbound hangup exceeded its backstop; delivering terminal and reclaiming the session"
                            );
                        }
                        Err(RvoipError::Adapter(INBOUND_END_BACKSTOP_EXPIRED.to_owned()))
                    }
                }
            },
            async move {
                let Some(stream) = removed.stream else {
                    return Ok(());
                };
                tokio::time::timeout(
                    SIP_RETAINED_TASK_TIMEOUT,
                    (stream as Arc<dyn MediaStream>).close(),
                )
                .await
                .unwrap_or_else(|_| {
                    Err(RvoipError::Adapter(
                        "retained inbound media close timed out".to_owned(),
                    ))
                })
            },
        );
        self.deliver_terminal_event(
            AdapterEvent::Ended {
                connection_id: epoch.connection_id,
                reason,
            },
            "end",
        )
        .await;
        if network_result.is_err() {
            // The route is already gone, so the orchestrator's retry of this
            // end sees ConnectionNotFound and counts it done. Without a
            // reclaim the ended lifetime would keep its session-store slot.
            self.spawn_inbound_end_reclaim(lifecycle_handle);
        }
        network_result.and(media_result)
    }

    /// Give an inbound lifetime whose hangup failed the same bounded sequence
    /// outbound cleanup uses: wait for its natural release, finalize the local
    /// BYE, then force-reclaim. Every step is bounded and the last one ends in
    /// a counted session-slot release. Retained, so the orchestrator's end
    /// still returns the hangup failure promptly.
    fn spawn_inbound_end_reclaim(&self, handle: SessionRegistryHandle) {
        use crate::cleanup_diag::{record_inbound_end_reclaim_outcome, InboundEndReclaimOutcome};
        crate::cleanup_diag::record_inbound_end_reclaim();
        let coordinator = Arc::clone(&self.coordinator);
        // The orphan sweeper must not race this reclaim's own bounds.
        self.session_reclaims.insert(handle.clone(), ());
        let claim = SessionReclaimClaim {
            jobs: Arc::clone(&self.session_reclaims),
            handle: handle.clone(),
        };
        let spawned = self.retained_tasks.spawn(async move {
            let _claim = claim;
            if wait_for_outbound_session_release(&coordinator, &handle).await {
                record_inbound_end_reclaim_outcome(InboundEndReclaimOutcome::Released);
                return;
            }
            let finalized = matches!(
                tokio::time::timeout(
                    SIP_RETAINED_TASK_TIMEOUT,
                    coordinator.finalize_local_bye_exact(&handle, "SIP inbound hangup failed"),
                )
                .await,
                Ok(Ok(()))
            );
            if finalized && wait_for_outbound_session_release(&coordinator, &handle).await {
                record_inbound_end_reclaim_outcome(InboundEndReclaimOutcome::Finalized);
                return;
            }
            // The forced reclaim is bounded too, so it can never hold this
            // retained task (or the adapter's drain). On timeout the slot
            // release is attempted directly; its own counters say whether the
            // lifecycle authority allowed it.
            let reclaimed = tokio::time::timeout(SIP_INBOUND_RECLAIM_FINISH_TIMEOUT, async {
                if let Ok(cleanup) = tokio::time::timeout(
                    SIP_RETAINED_TASK_TIMEOUT,
                    coordinator.begin_force_reclaim_local_session_exact(&handle),
                )
                .await
                {
                    cleanup.finish().await;
                }
            })
            .await;
            if reclaimed.is_ok() {
                record_inbound_end_reclaim_outcome(InboundEndReclaimOutcome::Forced);
                return;
            }
            if let Some(occurrences) =
                record_inbound_end_reclaim_outcome(InboundEndReclaimOutcome::TimedOut)
            {
                warn!(
                    timeout_ms = SIP_INBOUND_RECLAIM_FINISH_TIMEOUT.as_millis(),
                    occurrences,
                    "SipAdapter inbound end reclaim exceeded its bound; releasing the session slot directly"
                );
            }
            let _ = tokio::time::timeout(
                SIP_INBOUND_RECLAIM_SLOT_RELEASE_TIMEOUT,
                coordinator.force_release_session_slot_exact(&handle, "inbound-end-reclaim-timed-out"),
            )
            .await;
        });
        if !spawned {
            debug!("SipAdapter inbound end reclaim requested after retained-task admission closed");
        }
    }

    fn retire_outbound_route(&self, route: &Arc<SipOutboundRoute>) {
        let owner = match route.lifecycle_handle() {
            Some(handle) => SipRouteEpochOwner::Admitted(handle),
            None => SipRouteEpochOwner::Prepared(Arc::clone(route)),
        };
        let epoch = SipRouteEpoch {
            session_id: route.session_id.clone(),
            connection_id: route.connection_id.clone(),
            owner,
        };
        let stream = {
            let _mapping = self
                .mapping_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let exact_route = self
                .outbound_routes
                .get(&route.connection_id)
                .is_some_and(|entry| Arc::ptr_eq(entry.value(), route));
            if !exact_route {
                return;
            }
            self.remove_epoch_locked(&epoch)
                .and_then(|removed| removed.stream)
        };
        if let Some(stream) = stream {
            stream.request_close();
        }
    }

    /// Capture the exact lifetime of a failed inbound route.
    ///
    /// Call this before the first await and before route retirement can make
    /// the raw identifier reusable. An admitted epoch is authoritative; an
    /// unpublished observation has no epoch yet, so capture its current
    /// coordinator owner at this synchronous boundary.
    fn failed_inbound_handle(
        &self,
        session_id: &SessionId,
        epoch: Option<&SipRouteEpoch>,
    ) -> Option<SessionRegistryHandle> {
        epoch
            .and_then(SipRouteEpoch::admitted_handle)
            .cloned()
            .or_else(|| {
                epoch
                    .is_none()
                    .then(|| self.current_session_handle(session_id))
                    .flatten()
            })
    }

    /// Reject a failed inbound route without blocking the event translator.
    ///
    /// A rejection authors a final response and can fall back to a hangup and
    /// a forced cleanup, each bounded only by `SIP_RETAINED_TASK_TIMEOUT`.
    /// Run inline, that stalled every later event of every call behind one
    /// rejected INVITE. The exact lifetime is captured before scheduling and
    /// the rejection runs as a retained task, which shutdown joins. At most
    /// `SIP_INBOUND_REJECTION_CONCURRENCY` run at once; past that bound the
    /// rejection runs inline, so the translator is backpressured instead of
    /// spawning unbounded work.
    async fn schedule_failed_inbound(
        &self,
        session_id: &SessionId,
        epoch: Option<&SipRouteEpoch>,
        status: u16,
        reason: &'static str,
    ) {
        let handle = self.failed_inbound_handle(session_id, epoch);
        let Some(exact) = handle.clone() else {
            self.cleanup_failed_inbound_route(session_id, epoch);
            return;
        };
        match self.inbound_rejections.entry(exact.clone()) {
            // An earlier rejection already owns this exact lifetime.
            dashmap::mapref::entry::Entry::Occupied(_) => return,
            dashmap::mapref::entry::Entry::Vacant(entry) => {
                entry.insert(());
            }
        }
        let owner = InboundRejectionOwner {
            jobs: Arc::clone(&self.inbound_rejections),
            handle: exact,
        };
        let permit = Arc::clone(&self.inbound_rejection_slots).try_acquire_owned();
        if let (Ok(permit), Some(adapter)) = (permit, self.self_weak.upgrade()) {
            let task_session = session_id.clone();
            let task_epoch = epoch.cloned();
            let task_handle = handle.clone();
            let spawned = self.retained_tasks.spawn(async move {
                let _owned = (permit, owner);
                adapter
                    .terminate_failed_inbound_captured(
                        &task_session,
                        task_epoch.as_ref(),
                        task_handle,
                        status,
                        reason,
                    )
                    .await;
            });
            if spawned {
                return;
            }
            // Retained admission closed for drain and dropped the future with
            // its permit and owner. Finish the captured work inline.
            self.terminate_failed_inbound_captured(session_id, epoch, handle, status, reason)
                .await;
            return;
        }
        let _owner = owner;
        self.terminate_failed_inbound_captured(session_id, epoch, handle, status, reason)
            .await;
    }

    async fn terminate_failed_inbound(
        &self,
        session_id: &SessionId,
        epoch: Option<&SipRouteEpoch>,
        status: u16,
        reason: &'static str,
    ) {
        let handle = self.failed_inbound_handle(session_id, epoch);
        self.terminate_failed_inbound_captured(session_id, epoch, handle, status, reason)
            .await;
    }

    async fn terminate_failed_inbound_captured(
        &self,
        session_id: &SessionId,
        epoch: Option<&SipRouteEpoch>,
        lifecycle_handle: Option<SessionRegistryHandle>,
        status: u16,
        reason: &'static str,
    ) {
        #[cfg(test)]
        {
            let gate = self
                .inbound_rejection_test_gate
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if let Some(gate) = gate {
                gate.pass().await;
            }
        }
        // A retained rejection can start after its exact lifetime retired.
        // Never act on the raw identifier then: it may already name a newly
        // admitted call, and a terminal for it would reach that call.
        if lifecycle_handle
            .as_ref()
            .is_some_and(|handle| self.current_session_handle(session_id).as_ref() != Some(handle))
        {
            self.cleanup_failed_inbound_route(session_id, epoch);
            return;
        }
        let state = lifecycle_handle.as_ref().and_then(|handle| {
            self.coordinator
                .helpers
                .state_machine
                .store
                .get_session_snapshot_exact(handle)
                .ok()
                .map(|session| session.call_state)
        });
        let action =
            failed_inbound_termination(state, self.coordinator.fast_auto_accept_incoming_calls());

        let mut rejected = false;
        let force_cleanup = match action {
            FailedInboundTermination::Reject => {
                let Some(handle) = lifecycle_handle.as_ref() else {
                    return self.cleanup_failed_inbound_route(session_id, epoch);
                };
                match tokio::time::timeout(
                    SIP_RETAINED_TASK_TIMEOUT,
                    crate::api::respond::RejectBuilder::new_captured(
                        Arc::clone(&self.coordinator),
                        session_id.clone(),
                        Some(handle.clone()),
                    )
                    .with_status(status)
                    .with_reason(reason)
                    .send(),
                )
                .await
                {
                    Ok(Ok(())) => {
                        rejected = true;
                        false
                    }
                    rejection => {
                        warn!(
                            rejection = ?rejection,
                            "SipAdapter failed to reject inbound route within its deadline; trying hangup"
                        );
                        match tokio::time::timeout(
                            SIP_RETAINED_TASK_TIMEOUT,
                            self.coordinator.hangup_exact(handle),
                        )
                        .await
                        {
                            Ok(Ok(())) => false,
                            hangup => {
                                warn!(
                                    hangup = ?hangup,
                                    "SipAdapter fallback hangup failed for inbound route"
                                );
                                true
                            }
                        }
                    }
                }
            }
            FailedInboundTermination::Hangup => {
                let Some(handle) = lifecycle_handle.as_ref() else {
                    return self.cleanup_failed_inbound_route(session_id, epoch);
                };
                let hangup = tokio::time::timeout(
                    SIP_RETAINED_TASK_TIMEOUT,
                    self.coordinator.hangup_exact(handle),
                )
                .await;
                if !matches!(hangup, Ok(Ok(()))) {
                    warn!(?hangup, "SipAdapter failed to hang up inbound route");
                    true
                } else {
                    false
                }
            }
            FailedInboundTermination::CleanupOnly => true,
        };

        // Keep the exact route alive until the final SIP response or teardown
        // attempt completes. In particular, an inbound accept failure must not
        // discard the transaction authority while its 488/500 is still being
        // authored, which otherwise leaves the peer with only 100 Trying.
        self.cleanup_failed_inbound_route(session_id, epoch);

        if rejected {
            if let Some(handle) = lifecycle_handle.as_ref() {
                let release = tokio::time::timeout(
                    SIP_RETAINED_TASK_TIMEOUT,
                    self.coordinator
                        .release_after_observed_terminal_exact(handle),
                )
                .await;
                if release.is_err() {
                    warn!(
                        "SipAdapter rejected inbound route but exact release exceeded its deadline"
                    );
                }
            }
            return;
        }

        if force_cleanup {
            if let Some(handle) = lifecycle_handle.as_ref() {
                let cleanup = tokio::time::timeout(
                    SIP_RETAINED_TASK_TIMEOUT,
                    self.coordinator.finalize_local_bye_exact(handle, reason),
                )
                .await;
                if !matches!(cleanup, Ok(Ok(()))) {
                    warn!(
                        ?cleanup,
                        "SipAdapter forced inbound cleanup did not publish terminal state"
                    );
                }
            }
        }
    }

    fn cleanup_failed_inbound_route(&self, session_id: &SessionId, epoch: Option<&SipRouteEpoch>) {
        if let Some(epoch) = epoch {
            self.forget_epoch(epoch);
        } else {
            // No exact adapter route was admitted. It is safe to discard only
            // the unpublished observation; a raw SessionId must never remove
            // a route that may already belong to another authority handle.
            self.inbound_contexts.forget_pending(session_id);
        }
    }

    fn lookup_session(&self, conn: &ConnectionId) -> CoreResult<SessionId> {
        self.by_connection
            .get(conn)
            .map(|e| e.session_id.clone())
            .ok_or_else(|| RvoipError::ConnectionNotFound(conn.clone()))
    }

    fn lookup_session_for_non_terminal_control(
        &self,
        conn: &ConnectionId,
    ) -> CoreResult<SessionId> {
        if let Some(route) = self
            .outbound_routes
            .get(conn)
            .map(|entry| Arc::clone(entry.value()))
        {
            route.session_for_non_terminal_control()
        } else {
            self.lookup_session(conn)
        }
    }

    /// Hold or resume one route, completing on the peer's answer.
    ///
    /// The state machine commits `OnHold` (or `Active`) only when the 2xx to
    /// the re-INVITE arrives, and keeps the call as it was on a non-2xx or
    /// timeout (RFC 3261 section 14.1). This waits for that outcome, as
    /// `renegotiate_media` does, so a rejected hold or resume is an error
    /// instead of a success that only meant the request was sent. A committed
    /// answer is then applied to the live stream as a new media generation:
    /// the answer may select another codec, and the inbound playout restarts
    /// instead of keeping a playout clock that ran on through the hold, which
    /// would drop the resumed audio of a source that paused its RTP clock.
    async fn change_hold_direction(&self, conn: ConnectionId, hold: bool) -> CoreResult<()> {
        let session_id = self.lookup_session_for_non_terminal_control(&conn)?;
        let epoch = {
            let _mapping = self
                .mapping_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.route_epoch_for_connection_locked(&conn)
        };
        let Some((epoch, handle)) = epoch.and_then(|epoch| {
            let handle = epoch.admitted_handle().cloned()?;
            (epoch.session_id == session_id).then_some((epoch, handle))
        }) else {
            // No admitted SIP lifetime to observe: dispatch as before.
            return if hold {
                self.coordinator.hold(&session_id).await
            } else {
                self.coordinator.resume(&session_id).await
            }
            .map_err(Self::map_session_err);
        };
        let target = if hold {
            CallState::OnHold
        } else {
            CallState::Active
        };
        let before = self
            .coordinator
            .get_state_exact(&handle)
            .await
            .map_err(Self::map_session_err)?;
        let mut completions = self.coordinator.subscribe_renegotiation_completions();
        if hold {
            self.coordinator.hold_exact(&handle).await
        } else {
            self.coordinator.resume_exact(&handle).await
        }
        .map_err(Self::map_session_err)?;
        if before == target {
            // Already in the requested direction: the state table answers
            // this without a re-INVITE.
            return Ok(());
        }

        let deadline = tokio::time::sleep(self.coordinator.reinvite_completion_timeout_duration());
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => {
                    return Err(RvoipError::AdmissionRejected(
                        "SIP hold/resume re-INVITE timed out before a committed answer",
                    ));
                }
                result = completions.recv() => {
                    let completion = result.map_err(|_| RvoipError::AdmissionRejected(
                        "SIP hold/resume completion observation was unavailable",
                    ))?;
                    if completion.handle != handle || completion.method != "INVITE" {
                        continue;
                    }
                    if completion.outcome
                        == crate::api::lifecycle::RenegotiationCompletionOutcome::Failed
                    {
                        return Err(RvoipError::AdmissionRejected(
                            "SIP hold/resume re-INVITE was not accepted by the peer",
                        ));
                    }
                    break;
                }
            }
        }
        let state = self
            .coordinator
            .get_state_exact(&handle)
            .await
            .map_err(Self::map_session_err)?;
        if state != target {
            return Err(RvoipError::AdmissionRejected(
                "SIP hold/resume answer did not commit the requested direction",
            ));
        }

        let stream = {
            let _mapping = self
                .mapping_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !self.epoch_is_current_locked(&epoch) {
                return Err(RvoipError::ConnectionNotFound(conn));
            }
            self.streams_cache
                .get(&conn)
                .map(|entry| Arc::clone(entry.value()))
        };
        if let Some(stream) = stream {
            if let Some((config, payload_type)) = self
                .coordinator
                .negotiated_media_config_exact(&handle)
                .await
                .map_err(Self::map_session_err)?
            {
                stream
                    .apply_negotiated_media(&config, payload_type)
                    .map_err(|_| {
                        RvoipError::UnsupportedCodec(
                            "SIP hold/resume answer selected a codec unavailable to the media graph"
                                .into(),
                        )
                    })?;
            }
        }
        Ok(())
    }

    /// Atomically reserve the only transfer attempt permitted for this exact
    /// live route. The history entry is intentionally not reusable after a
    /// terminal status: raw REFER events lack transaction correlation, so a
    /// second attempt on the same route could consume a delayed first result.
    fn reserve_transfer_attempt(
        &self,
        conn: &ConnectionId,
        attempt_id: Option<TransferAttemptId>,
    ) -> CoreResult<SipRouteEpoch> {
        let session_id = self.lookup_session_for_non_terminal_control(conn)?;
        let _mapping = self
            .mapping_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let epoch = self
            .route_epoch_for_connection_locked(conn)
            .ok_or_else(|| RvoipError::ConnectionNotFound(conn.clone()))?;
        if epoch.session_id != session_id {
            return Err(RvoipError::InvalidState(
                "SIP transfer route changed during reservation",
            ));
        }
        if self.transfer_attempts.contains_key(conn) {
            return Err(RvoipError::InvalidState(
                "SIP permits only one transfer attempt per live route",
            ));
        }
        self.transfer_attempts.insert(
            conn.clone(),
            SipTransferAttemptState {
                epoch: epoch.clone(),
                attempt_id,
                active: true,
            },
        );
        Ok(epoch)
    }

    /// Resolve a raw REFER status to the route's active attempt. The outer
    /// `Option` distinguishes a valid legacy attempt (`Some(None)`) from an
    /// uncorrelated or duplicate raw event (`None`). Final status retains only
    /// the route-lifetime used marker until exact epoch cleanup.
    fn transfer_attempt_for_status(
        &self,
        epoch: &SipRouteEpoch,
        terminal: bool,
    ) -> Option<Option<TransferAttemptId>> {
        let _mapping = self
            .mapping_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.epoch_is_current_locked(epoch) {
            return None;
        }
        let mut state = self.transfer_attempts.get_mut(&epoch.connection_id)?;
        if state.epoch != *epoch || !state.active {
            return None;
        }
        let attempt_id = state.attempt_id.clone();
        if terminal {
            state.active = false;
            state.attempt_id = None;
        }
        Some(attempt_id)
    }

    async fn submit_transfer(
        &self,
        conn: ConnectionId,
        attempt_id: Option<TransferAttemptId>,
        target: TransferTarget,
    ) -> CoreResult<()> {
        let refer_to = match target {
            TransferTarget::Uri(uri) => uri,
            TransferTarget::Connection(_) | TransferTarget::Session(_) => {
                return Err(RvoipError::NotImplemented(
                    "unsupported beta feature: attended transfer by Connection/Session target is post-beta for SipAdapter",
                ));
            }
        };
        let epoch = self.reserve_transfer_attempt(&conn, attempt_id)?;
        let result = self
            .coordinator
            .refer(&epoch.session_id, refer_to)
            .send()
            .await
            .map_err(Self::map_session_err);
        if result.is_err() {
            // A submission error is terminal for active correlation but still
            // consumes this route's sole attempt. The lower API does not
            // classify pre-wire versus ambiguous post-wire failure.
            let _ = self.transfer_attempt_for_status(&epoch, true);
        }
        result
    }

    /// Capture one exact live route for a non-terminal operation.
    ///
    /// The returned epoch retains the exact shared lifecycle handle (or the
    /// retained outbound preparation object before admission), preventing a
    /// later raw-`SessionId` lookup from crossing an identifier reuse.
    fn data_message_route_epoch(&self, conn: &ConnectionId) -> CoreResult<SipRouteEpoch> {
        if let Some(route) = self
            .outbound_routes
            .get(conn)
            .map(|entry| Arc::clone(entry.value()))
        {
            route.session_for_non_terminal_control()?;
        }
        let _mapping = self
            .mapping_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.route_epoch_for_connection_locked(conn)
            .ok_or_else(|| RvoipError::ConnectionNotFound(conn.clone()))
    }

    /// Capture the exact lower dialog resource and prove that the route did
    /// not change on either side of that synchronous capture.
    fn data_message_dialog_for_epoch(
        &self,
        epoch: &SipRouteEpoch,
    ) -> CoreResult<rvoip_sip_dialog::DialogId> {
        let handle = epoch.admitted_handle().ok_or(RvoipError::InvalidState(
            "SIP data message route has not completed lifecycle admission",
        ))?;
        {
            let _mapping = self
                .mapping_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !self.epoch_is_current_locked(epoch) {
                return Err(RvoipError::InvalidState(
                    "SIP data message route is no longer current",
                ));
            }
        }
        let dialog_id = self
            .coordinator
            .session_registry
            .get_dialog_exact(handle.key(), handle.slot_revision())
            .map(Into::into)
            .ok_or(RvoipError::InvalidState(
                "SIP data message requires an exact established dialog",
            ))?;
        {
            let _mapping = self
                .mapping_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !self.epoch_is_current_locked(epoch) {
                return Err(RvoipError::InvalidState(
                    "SIP data message route changed during dialog capture",
                ));
            }
        }
        Ok(dialog_id)
    }

    fn publish_sip_data_message_for_epoch(
        &self,
        epoch: &SipRouteEpoch,
        request: &rvoip_sip_core::Request,
    ) -> std::result::Result<bool, crate::sip_data_message::SipDataMessageError> {
        let message = crate::sip_data_message::from_sip_request(request)?;
        Ok(self.try_send_for_epoch(
            epoch,
            AdapterEvent::DataMessage {
                connection_id: epoch.connection_id.clone(),
                message,
            },
        ))
    }

    async fn build_connection(&self, conn_id: ConnectionId, direction: Direction) -> Connection {
        // Eagerly allocate (and cache) one dormant SipMediaStream so consumers
        // can read `connection.streams` synchronously off the
        // `Event::ConnectionInbound` event — QUIC/WT parity, gap plan §2.2.
        // Inbound binding runs independently so a signaling-only coordinator
        // or a media session that becomes ready later cannot block the
        // authenticated connection event. Outbound streams remain dormant
        // until `activate_outbound` runs after core's durable binding.
        let streams = self
            .get_or_insert_dormant_stream(&conn_id, direction)
            .map(|stream| {
                if direction == Direction::Inbound {
                    self.start_stream_bind(conn_id.clone(), Arc::clone(&stream));
                }
                vec![MediaStreamHandle::new(stream as Arc<dyn MediaStream>)]
            })
            .unwrap_or_default();
        Connection {
            id: conn_id,
            session_id: CoreSessionId::new(),
            participant_id: ParticipantId::new(),
            transport: Transport::Sip,
            direction,
            state: ConnectionState::Connecting,
            capabilities: CapabilityDescriptor::default(),
            negotiated_codecs: NegotiatedCodecs::default(),
            streams,
            messaging_enabled: false,
            transport_handle: TransportHandle(Arc::new(())),
            opened_at: Utc::now(),
            closed_at: None,
        }
    }

    /// Return the one stable dormant stream for a mapped connection.
    ///
    /// The mapping and cache check/insert share one lock with retirement, so a
    /// concurrent forget cannot leave an orphan stream behind. No coordinator
    /// or network operation occurs here.
    fn get_or_insert_dormant_stream(
        &self,
        conn: &ConnectionId,
        direction: Direction,
    ) -> Option<Arc<crate::media_stream::SipMediaStream>> {
        let _mapping = self
            .mapping_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.by_connection.get(conn)?;
        if let Some(stream) = self.streams_cache.get(conn) {
            return (stream.direction() == direction).then(|| Arc::clone(stream.value()));
        }
        #[cfg(test)]
        let stream = self
            .next_test_stream
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
            .unwrap_or_else(|| crate::media_stream::SipMediaStream::dormant_deferred(direction));
        #[cfg(not(test))]
        let stream = crate::media_stream::SipMediaStream::dormant_deferred(direction);
        self.streams_cache.insert(conn.clone(), Arc::clone(&stream));
        Some(stream)
    }

    fn start_stream_bind(
        &self,
        conn: ConnectionId,
        stream: Arc<crate::media_stream::SipMediaStream>,
    ) {
        let epoch = {
            let _mapping = self
                .mapping_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.route_epoch_for_connection_locked(&conn)
        };
        let Some(epoch) = epoch else { return };
        let session_id = epoch.session_id.clone();
        let coordinator = Arc::clone(&self.coordinator);
        let weak_adapter = self.self_weak.clone();
        let spawned = self.retained_tasks.spawn(async move {
            let binding = stream
                .bind(Arc::clone(&coordinator), session_id.clone())
                .await;
            let mut lifecycle = stream.subscribe_lifecycle();
            let failed = if binding.is_err() {
                matches!(
                    *lifecycle.borrow_and_update(),
                    crate::media_stream::SipMediaLifecycle::Failed
                )
            } else {
                loop {
                    match *lifecycle.borrow_and_update() {
                        crate::media_stream::SipMediaLifecycle::Failed => break true,
                        crate::media_stream::SipMediaLifecycle::Closing
                        | crate::media_stream::SipMediaLifecycle::Closed => break false,
                        crate::media_stream::SipMediaLifecycle::Dormant
                        | crate::media_stream::SipMediaLifecycle::Binding
                        | crate::media_stream::SipMediaLifecycle::Bound => {}
                    }
                    if lifecycle.changed().await.is_err() {
                        break false;
                    }
                }
            };
            if failed {
                if let Some(adapter) = weak_adapter.upgrade() {
                    adapter.terminate_failed_media(&epoch, coordinator).await;
                }
            }
        });
        if !spawned {
            debug!("SipAdapter skipped media bind after retained-task admission closed");
        }
    }

    async fn terminate_failed_media(
        &self,
        epoch: &SipRouteEpoch,
        coordinator: Arc<UnifiedCoordinator>,
    ) {
        let Some(lifecycle_handle) = epoch.admitted_handle().cloned() else {
            return;
        };
        // Claim the route but keep it mapped: the event translator may still
        // hold what the peer sent before its BYE.
        let (terminal_tx, mut translated_terminal) = mpsc::channel(1);
        let stream = {
            let _mapping = self
                .mapping_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !self.epoch_is_current_locked(epoch)
                || self.outbound_routes.contains_key(&epoch.connection_id)
            {
                return;
            }
            let Some(mut binding) = self.by_connection.get_mut(&epoch.connection_id) else {
                return;
            };
            if binding.failed_media.is_some() {
                return;
            }
            binding.failed_media = Some(terminal_tx);
            drop(binding);
            self.streams_cache
                .get(&epoch.connection_id)
                .map(|stream| Arc::clone(stream.value()))
        };
        if let Some(stream) = stream {
            self.close_stream_retained(stream);
        }
        // The route is claimed, so the translator hands the session layer's own
        // terminal for this call to this owner, which publishes the terminal
        // the call actually reached. A peer BYE stops media from its CleanupMedia
        // action while it still holds the session lane, before it commits
        // Terminated, so a state read here would still see Active. The local
        // HangupCall queued behind that lane is exact: when it meets no
        // transition, signaling had already ended and the call ended
        // normally rather than by media failure. When the BYE has already
        // released the session there is no lane to queue on, and the hangup
        // reports no outcome at all; the exact terminal fact recorded before
        // that release decides instead, provided this owner has no outgoing
        // BYE of its own (a dispatch error can still follow a sent BYE).
        //
        // The terminal is published once the lane has decided the dispatch
        // and before the BYE confirmation is joined, so a genuine media
        // failure does not hold the runtime's terminal for the non-INVITE
        // round trip. As in the inbound end driver, local teardown is
        // already engaged when the terminal is delivered. The retained
        // coordinator operation confirms, finalizes and releases the dialog
        // on its own, and this owner's bounded join and fallback still run.
        let deadline = tokio::time::Instant::now() + SIP_RETAINED_TASK_TIMEOUT;
        let bye_generation_before = coordinator
            .dialog_adapter()
            .outgoing_bye_generation_exact(&lifecycle_handle)
            .unwrap_or(0);
        let (dispatched_tx, mut dispatched_rx) = tokio::sync::oneshot::channel();
        let hangup = coordinator.hangup_exact_reporting_dispatch(&lifecycle_handle, dispatched_tx);
        tokio::pin!(hangup);
        let mut joined = None;
        // The coordinator reports (or drops) the lane outcome before the
        // hangup can complete, so polling it first is ordered, not a race.
        let transitioned = tokio::select! {
            biased;
            outcome = &mut dispatched_rx => outcome.ok(),
            result = &mut hangup => {
                joined = Some(result);
                None
            }
            _ = tokio::time::sleep_until(deadline) => None,
        };
        // `Some(lane_noop)`: signaling may have ended first and the snapshot
        // decides. `None`: this owner authored a hangup, so media failed first.
        let signaling_evidence = match transitioned {
            Some(true) => None,
            Some(false) => Some(true),
            None if coordinator
                .dialog_adapter()
                .has_outgoing_bye_after_exact(&lifecycle_handle, bye_generation_before) =>
            {
                None
            }
            None => Some(false),
        };
        let signaling_end = match signaling_evidence {
            Some(lane_noop) => coordinator
                .lifecycle_snapshot_exact(&lifecycle_handle)
                .await
                .ok()
                .and_then(|snapshot| signaling_end_before_media_failure(&snapshot, lane_noop)),
            None => None,
        };
        // The translator handles events in order: once it hands over the
        // signaling terminal, it has forwarded everything the peer sent before.
        let translated = match signaling_end {
            Some(_) => tokio::time::timeout(SIP_RETAINED_TASK_TIMEOUT, translated_terminal.recv())
                .await
                .ok()
                .flatten(),
            None => None,
        };
        let (terminal, source) = match translated {
            Some(terminal) => (terminal, "media-stopped-signaling-ended"),
            None => self.failed_media_terminal(epoch, signaling_end),
        };
        // An application end or drain that retired the route meanwhile owns
        // its terminal.
        if self.forget_epoch(epoch) {
            self.deliver_terminal_event(terminal, source).await;
        }
        let hangup = match joined {
            Some(result) => Ok(result),
            None => tokio::time::timeout_at(deadline, &mut hangup).await,
        };
        if !matches!(hangup, Ok(Ok(()))) {
            let _ = tokio::time::timeout(
                SIP_RETAINED_TASK_TIMEOUT,
                coordinator.finalize_local_bye_exact(&lifecycle_handle, "SIP media driver failed"),
            )
            .await;
        }
    }

    /// The terminal the failed-media owner publishes for `epoch`, and its
    /// delivery source. `signaling_end` is the end signaling reached before
    /// media failed, if any (see `signaling_end_before_media_failure`).
    ///
    /// The owner has claimed the route, and `translate_api_event` has not
    /// handed it the session layer's own terminal for this call. Every
    /// per-call adapter fact that translation would consult for a `CallEnded`
    /// or `CallCancelled` must therefore be consulted, and consumed, here.
    fn failed_media_terminal(
        &self,
        epoch: &SipRouteEpoch,
        signaling_end: Option<EndReason>,
    ) -> (AdapterEvent, &'static str) {
        let connection_id = epoch.connection_id.clone();
        // A call rvoip-sip ended because its media key agreement failed sends
        // its own BYE, so signaling usually ends first. The recorded failure
        // still decides the terminal, exactly as in `translate_api_event`.
        let security_failure = self
            .media_security_failures
            .remove(&epoch.session_id)
            .map(|(_, failure)| media_security_failure_detail(failure));
        match signaling_end {
            Some(reason) => {
                debug!(
                    ?reason,
                    "SipAdapter media stopped after signaling ended; reporting the signaling terminal"
                );
                let reason = match security_failure {
                    Some(detail) => EndReason::Failed { detail },
                    None => reason,
                };
                (
                    AdapterEvent::Ended {
                        connection_id,
                        reason,
                    },
                    "media-stopped-signaling-ended",
                )
            }
            None => (
                AdapterEvent::Failed {
                    connection_id,
                    detail: match security_failure {
                        Some(detail) => format!("SIP media driver failed; {detail}"),
                        None => "SIP media driver failed".to_string(),
                    },
                },
                "media-failed",
            ),
        }
    }

    async fn translate_api_event(&self, event: ApiEvent) {
        // A retained rejection owns this exact unpublished route. Publish no
        // later event for the same call while that owner settles it.
        if !self.inbound_rejections.is_empty()
            && event
                .call_id()
                .and_then(|call_id| self.current_session_handle(call_id))
                .is_some_and(|handle| self.inbound_rejections.contains_key(&handle))
        {
            return;
        }
        match event {
            ApiEvent::IncomingCall { call_id, .. } => {
                let Some(epoch) = self.ensure_mapped_epoch(call_id.clone()) else {
                    warn!("SipAdapter rejected inbound route after lifecycle retirement/capacity");
                    self.schedule_failed_inbound(
                        &call_id,
                        None,
                        503,
                        "Connection Capacity Exhausted",
                    )
                    .await;
                    return;
                };
                let conn_id = epoch.connection_id.clone();
                let principal = match self.inbound_contexts.bind(&call_id, &conn_id) {
                    SipInboundBinding::Observed(principal) => principal,
                    SipInboundBinding::Rejected(error) => {
                        warn!(
                            ?error,
                            "SipAdapter rejected invalid authenticated inbound route"
                        );
                        self.schedule_failed_inbound(
                            &call_id,
                            Some(&epoch),
                            403,
                            "Authenticated Signaling Context Rejected",
                        )
                        .await;
                        return;
                    }
                    SipInboundBinding::Missing => {
                        // Every new inbound call is synchronously observed
                        // before its public event is emitted. A missing entry
                        // therefore means admission overflow, expiry, or a
                        // startup race; fail closed instead of publishing a
                        // route without its authentication state.
                        warn!("SipAdapter rejected inbound route without its observation");
                        self.schedule_failed_inbound(
                            &call_id,
                            Some(&epoch),
                            503,
                            "Signaling Context Unavailable",
                        )
                        .await;
                        return;
                    }
                };
                let connection = self
                    .build_connection(conn_id.clone(), Direction::Inbound)
                    .await;
                if let Some(principal) = principal.as_ref() {
                    if let Err(error) = validate_sip_principal_at(principal, Utc::now()) {
                        warn!(
                            ?error,
                            "SipAdapter principal expired or became invalid before publication"
                        );
                        self.schedule_failed_inbound(
                            &call_id,
                            Some(&epoch),
                            403,
                            "Authenticated Principal No Longer Active",
                        )
                        .await;
                        return;
                    }
                }
                let adapter_event = if let Some(principal) = principal {
                    self.authenticated_inbound_sessions
                        .insert(call_id.clone(), ());
                    OrchestratorAdapterEvent::AuthenticatedInboundConnection {
                        participant_id: principal.subject.clone(),
                        connection,
                        principal,
                    }
                } else {
                    OrchestratorAdapterEvent::Public(AdapterEvent::InboundConnection { connection })
                };
                match self.try_publish_inbound_for_epoch(&epoch, adapter_event) {
                    SipInboundPublication::Published => {}
                    SipInboundPublication::Backpressured => {
                        // Keep the consumed tombstone until terminal cleanup so a
                        // replayed IncomingCall cannot recreate the secret.
                        self.inbound_contexts.discard(&conn_id);
                        self.schedule_failed_inbound(
                            &call_id,
                            Some(&epoch),
                            503,
                            "Signaling Event Backpressure",
                        )
                        .await;
                    }
                    SipInboundPublication::Retired => {
                        // Drain or a concurrent terminal already owns cleanup.
                        self.inbound_contexts.discard(&conn_id);
                    }
                }
            }
            ApiEvent::IncomingCallAuthenticated { call_id, principal } => {
                if self.authenticated_inbound_sessions.contains_key(&call_id) {
                    return;
                }
                // The coordinator normally publishes IncomingCall first, but
                // its bounded broadcast bridge may report a later auth event
                // first after lag recovery. The synchronous observation is
                // already present, so defer to the atomic inbound event rather
                // than exposing a principal-only route.
                if self.inbound_contexts.has_pending(&call_id) {
                    return;
                }
                // Authentication is published only as part of the atomic
                // inbound handoff. A principal-only event here could create a
                // partially authenticated route after admission overflow,
                // expiry, or an undeliverable inbound queue.
                warn!(
                    subject_present = !principal.subject.is_empty(),
                    subject_bytes = principal.subject.len(),
                    "SipAdapter suppressed unmatched inbound authentication event"
                );
            }
            ApiEvent::CallAnswered { call_id, .. } => {
                let Some(epoch) = self.existing_mapped_epoch(&call_id) else {
                    return;
                };
                self.try_send_for_epoch(
                    &epoch,
                    AdapterEvent::Connected {
                        connection_id: epoch.connection_id.clone(),
                    },
                );
                self.publish_committed_media(&epoch);
            }
            ApiEvent::MediaSecurityNegotiated { call_id, .. } => {
                // A wake-up only: the exact committed snapshot is re-read, so
                // security set up before an inbound ACK publishes nothing.
                if let Some(epoch) = self.existing_mapped_epoch(&call_id) {
                    self.publish_committed_media(&epoch);
                }
            }
            ApiEvent::CallProgress {
                call_id,
                status_code,
                reason,
                sdp,
            } => {
                let Some(epoch) = self.existing_mapped_epoch(&call_id) else {
                    return;
                };
                self.try_send_for_epoch(
                    &epoch,
                    AdapterEvent::Progress {
                        connection_id: epoch.connection_id.clone(),
                        status_code,
                        reason,
                        early_media: status_code == 183 && sdp.is_some(),
                    },
                );
            }
            ApiEvent::MediaSecurityFailed {
                call_id, reason, ..
            } => {
                // rvoip-sip ends the call next; its terminal event carries
                // the failure to the orchestrator.
                if self.existing_mapped_epoch(&call_id).is_some() {
                    self.media_security_failures.insert(call_id, reason);
                }
            }
            ApiEvent::CallEnded { call_id, .. } => {
                let security_failure = self.media_security_failures.remove(&call_id);
                let Some(epoch) = self.existing_mapped_terminal_epoch(&call_id) else {
                    return;
                };
                self.deliver_terminal_for_epoch(
                    &epoch,
                    AdapterEvent::Ended {
                        connection_id: epoch.connection_id.clone(),
                        // `CallEnded` is the session layer's successful
                        // terminal event (including a peer BYE). Signaling
                        // failures arrive separately as `CallFailed`; treating
                        // a normal remote hangup as failed makes every
                        // answered outbound call settle incorrectly. The one
                        // exception is a call rvoip-sip ended because its
                        // media key agreement failed.
                        reason: match security_failure {
                            Some((_, failure)) => EndReason::Failed {
                                detail: media_security_failure_detail(failure),
                            },
                            None => EndReason::Normal,
                        },
                    },
                    "call-ended",
                )
                .await;
            }
            ApiEvent::CallFailed {
                call_id,
                status_code,
                reason,
            } => {
                let security_failure = self.media_security_failures.remove(&call_id);
                let Some(epoch) = self.existing_mapped_terminal_epoch(&call_id) else {
                    return;
                };
                self.deliver_terminal_for_epoch(
                    &epoch,
                    AdapterEvent::Failed {
                        connection_id: epoch.connection_id.clone(),
                        detail: match security_failure {
                            Some((_, failure)) => format!(
                                "{status_code} {reason}; {}",
                                media_security_failure_detail(failure)
                            ),
                            None => format!("{} {}", status_code, reason),
                        },
                    },
                    "call-failed",
                )
                .await;
            }
            ApiEvent::CallCancelled { call_id } => {
                let security_failure = self.media_security_failures.remove(&call_id);
                let Some(epoch) = self.existing_mapped_terminal_epoch(&call_id) else {
                    return;
                };
                self.deliver_terminal_for_epoch(
                    &epoch,
                    AdapterEvent::Ended {
                        connection_id: epoch.connection_id.clone(),
                        reason: match security_failure {
                            Some((_, failure)) => EndReason::Failed {
                                detail: media_security_failure_detail(failure),
                            },
                            None => EndReason::Cancelled,
                        },
                    },
                    "call-cancelled",
                )
                .await;
            }
            ApiEvent::InfoReceived { call_id, request } => {
                let status = if let Some((digits, duration_ms)) = parse_sip_info_dtmf(&request) {
                    match self.existing_mapped_epoch(&call_id) {
                        Some(epoch)
                            if self.try_send_for_epoch(
                                &epoch,
                                AdapterEvent::Dtmf {
                                    connection_id: epoch.connection_id.clone(),
                                    digits,
                                    duration_ms,
                                },
                            ) =>
                        {
                            200
                        }
                        Some(_) => 503,
                        None => 481,
                    }
                } else {
                    501
                };
                match request.respond(status) {
                    Ok(response) => {
                        if let Err(error) = response.send().await {
                            warn!(
                                status_code = status,
                                error_class = "exact-info-response",
                                "SipAdapter failed to answer inbound SIP INFO: {error}"
                            );
                        }
                    }
                    Err(error) => {
                        warn!(
                            status_code = status,
                            error_class = "exact-info-builder",
                            "SipAdapter could not correlate inbound SIP INFO: {error}"
                        );
                    }
                }
            }
            ApiEvent::DtmfReceived { call_id, digit } => {
                // P12.8 — surface inbound DTMF (RFC 2833 + SIP INFO,
                // decoded by media-core's DTMF detector) as an
                // AdapterEvent the orchestrator translates to
                // Event::DtmfReceived. Duration is the typical RFC
                // 4733 default (100ms) — the underlying ApiEvent
                // doesn't carry per-digit timing.
                let Some(epoch) = self.existing_mapped_terminal_epoch(&call_id) else {
                    return;
                };
                self.try_send_for_epoch(
                    &epoch,
                    AdapterEvent::Dtmf {
                        connection_id: epoch.connection_id.clone(),
                        digits: digit.to_string(),
                        duration_ms: 100,
                    },
                );
            }
            ApiEvent::MessageReceived { call_id, request } => {
                // MESSAGE is meaningful only on an already admitted dialog.
                // Never create a route from a late or out-of-dialog event. The
                // session may already be released when a BYE followed.
                let epoch = self.existing_mapped_terminal_epoch(&call_id);
                let Some(epoch) = epoch else {
                    return;
                };
                let Some(raw_request) = request.raw_request() else {
                    warn!("SipAdapter discarded SIP MESSAGE without retained wire request");
                    return;
                };
                match self.publish_sip_data_message_for_epoch(&epoch, raw_request) {
                    Ok(true) => {}
                    Ok(false) => {
                        warn!("SipAdapter data message event channel was unavailable");
                    }
                    Err(error) => {
                        warn!(
                            error_class = if error.is_unsupported() {
                                "unsupported-reliability"
                            } else {
                                "invalid-message"
                            },
                            "SipAdapter rejected inbound SIP MESSAGE"
                        );
                    }
                }
            }
            ApiEvent::TransferAccepted { call_id, .. } => {
                let Some(epoch) = self.existing_mapped_terminal_epoch(&call_id) else {
                    return;
                };
                let Some(attempt_id) = self.transfer_attempt_for_status(&epoch, false) else {
                    return;
                };
                self.try_send_for_epoch(
                    &epoch,
                    AdapterEvent::TransferStatus {
                        connection_id: epoch.connection_id.clone(),
                        attempt_id,
                        status: TransferStatus::Accepted,
                    },
                );
            }
            ApiEvent::ReferProgress {
                call_id,
                status_code,
                reason,
            } => {
                let Some(epoch) = self.existing_mapped_terminal_epoch(&call_id) else {
                    return;
                };
                let Some(attempt_id) = self.transfer_attempt_for_status(&epoch, false) else {
                    return;
                };
                self.try_send_for_epoch(
                    &epoch,
                    AdapterEvent::TransferStatus {
                        connection_id: epoch.connection_id.clone(),
                        attempt_id,
                        status: TransferStatus::Progress {
                            status_code,
                            reason,
                        },
                    },
                );
            }
            ApiEvent::ReferCompleted {
                call_id,
                status_code,
                reason,
                ..
            } => {
                let Some(epoch) = self.existing_mapped_terminal_epoch(&call_id) else {
                    return;
                };
                let Some(attempt_id) = self.transfer_attempt_for_status(&epoch, true) else {
                    return;
                };
                self.try_send_for_epoch(
                    &epoch,
                    AdapterEvent::TransferStatus {
                        connection_id: epoch.connection_id.clone(),
                        attempt_id,
                        status: TransferStatus::Completed {
                            status_code,
                            reason,
                        },
                    },
                );
            }
            ApiEvent::TransferFailed {
                call_id,
                status_code,
                reason,
            } => {
                let Some(epoch) = self.existing_mapped_terminal_epoch(&call_id) else {
                    return;
                };
                let Some(attempt_id) = self.transfer_attempt_for_status(&epoch, true) else {
                    return;
                };
                self.try_send_for_epoch(
                    &epoch,
                    AdapterEvent::TransferStatus {
                        connection_id: epoch.connection_id.clone(),
                        attempt_id,
                        status: TransferStatus::Failed {
                            status_code,
                            reason,
                        },
                    },
                );
            }
            ApiEvent::MediaQualityChanged {
                call_id, quality, ..
            } => {
                // P12.8 — surface per-Connection media quality (RTCP
                // RR / XR, distilled by media-core) into the
                // orchestrator's `QualityAggregator` via
                // `AdapterEvent::Quality`. MOS now rides along: it is
                // media-core's own estimate, which is what makes a
                // quality report actionable rather than two raw numbers
                // an operator has to interpret.
                let Some(epoch) = self.existing_mapped_epoch(&call_id) else {
                    return;
                };
                let snapshot = sip_quality_snapshot(&quality);
                // Retain it on the stream as well as publishing it, so a
                // caller polling `quality_snapshot` sees the same measurement
                // the event carried rather than a default that reads as
                // flawless.
                if let Some(stream) = self.streams_cache.get(&epoch.connection_id) {
                    stream.record_quality(snapshot.clone());
                }
                self.try_send_for_epoch(
                    &epoch,
                    AdapterEvent::Quality {
                        connection_id: epoch.connection_id.clone(),
                        snapshot,
                    },
                );
            }
            other => {
                if self.events_feed_orchestrator.load(Ordering::Relaxed)
                    && !tracing::enabled!(target: ORCHESTRATOR_LOG_TARGET, tracing::Level::DEBUG)
                {
                    return;
                }
                self.try_send(AdapterEvent::Native {
                    kind: "sip.api_event",
                    detail: format!("{:?}", other),
                });
            }
        }
    }

    fn try_send(&self, event: AdapterEvent) -> bool {
        if let Some(connection_id) = Self::adapter_event_connection_id(&event) {
            let epoch = {
                let _mapping = self
                    .mapping_lock
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                self.route_epoch_for_connection_locked(connection_id)
            };
            return epoch.is_some_and(|epoch| self.try_send_for_epoch(&epoch, event));
        }
        if let Err(e) = self
            .out_tx
            .try_send(OrchestratorAdapterEvent::Public(event))
        {
            warn!(
                ?e,
                "SipAdapter event channel full or closed; dropping event"
            );
            false
        } else {
            true
        }
    }

    /// Stage or publish an event while the route epoch remains current.
    ///
    /// The nonblocking channel write occurs under `mapping_lock`, so terminal
    /// retirement cannot linearize between the liveness check and enqueue.
    /// Stale supervisors are treated as successfully discarded.
    /// Publish the epoch's current committed audio selection, if any. Safe
    /// to call on every wake-up: it reads the exact session snapshot.
    fn publish_committed_media(&self, epoch: &SipRouteEpoch) {
        let Some(handle) = epoch.admitted_handle() else {
            return;
        };
        let Ok(snapshot) = self
            .coordinator
            .helpers
            .state_machine
            .store
            .get_session_snapshot_exact(handle)
        else {
            return;
        };
        let Some(media) = committed_audio_media(snapshot.state(), snapshot.revision()) else {
            return;
        };
        self.try_send_for_epoch(
            epoch,
            AdapterEvent::MediaCommitted {
                connection_id: epoch.connection_id.clone(),
                media,
            },
        );
    }

    fn try_send_for_epoch(&self, epoch: &SipRouteEpoch, event: AdapterEvent) -> bool {
        let _mapping = self
            .mapping_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.epoch_is_current_locked(epoch) {
            return true;
        }
        if Self::adapter_event_connection_id(&event)
            .is_some_and(|connection_id| *connection_id != epoch.connection_id)
        {
            warn!("SipAdapter discarded event whose connection did not match its route epoch");
            return true;
        }
        if let Some(route) = self.outbound_routes.get(&epoch.connection_id) {
            if !epoch.matches_route(route.value()) {
                return true;
            }
            match route.stage_event(event.clone()) {
                SipRouteStageDisposition::Retained | SipRouteStageDisposition::Discard => {
                    return true;
                }
                SipRouteStageDisposition::Forward => {}
            }
        }
        if let Err(error) = self
            .out_tx
            .try_send(OrchestratorAdapterEvent::Public(event))
        {
            warn!(%error, "SipAdapter event channel full or closed");
            return false;
        }
        true
    }

    fn try_publish_inbound_for_epoch(
        &self,
        epoch: &SipRouteEpoch,
        event: OrchestratorAdapterEvent,
    ) -> SipInboundPublication {
        let _mapping = self
            .mapping_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.draining.load(Ordering::Acquire) || !self.epoch_is_current_locked(epoch) {
            return SipInboundPublication::Retired;
        }
        match self.out_tx.try_send(event) {
            Ok(()) => SipInboundPublication::Published,
            Err(error) => {
                warn!(%error, "SipAdapter inbound event channel full or closed");
                SipInboundPublication::Backpressured
            }
        }
    }

    #[cfg(test)]
    async fn send_inbound_event(&self, event: OrchestratorAdapterEvent) -> bool {
        Self::send_inbound_event_to(&self.out_tx, event).await
    }

    #[cfg(test)]
    async fn send_inbound_event_to(
        events: &mpsc::Sender<OrchestratorAdapterEvent>,
        event: OrchestratorAdapterEvent,
    ) -> bool {
        match tokio::time::timeout(SIP_INBOUND_EVENT_DELIVERY_TIMEOUT, events.send(event)).await {
            Ok(Ok(())) => true,
            Ok(Err(_)) => {
                warn!("SipAdapter inbound event channel closed");
                false
            }
            Err(_) => {
                warn!("SipAdapter inbound event delivery timed out");
                false
            }
        }
    }

    async fn deliver_terminal_event(&self, event: AdapterEvent, source: &'static str) {
        Self::deliver_terminal_event_to(&self.lifecycle, &self.out_tx, event, source).await;
    }

    async fn deliver_terminal_for_epoch(
        &self,
        epoch: &SipRouteEpoch,
        event: AdapterEvent,
        source: &'static str,
    ) {
        let (route, stream, deliver_inbound) = {
            let _mapping = self
                .mapping_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !self.epoch_is_current_locked(epoch) {
                return;
            }
            if let Some(route) = self.outbound_routes.get(&epoch.connection_id) {
                if !epoch.matches_route(route.value()) {
                    return;
                }
                let route = Arc::clone(route.value());
                match route.stage_event(event.clone()) {
                    SipRouteStageDisposition::Retained => (Some(route), None, false),
                    SipRouteStageDisposition::Forward => {
                        warn!(
                            source,
                            "SipAdapter outbound terminal escaped retained route"
                        );
                        return;
                    }
                    SipRouteStageDisposition::Discard => return,
                }
            } else if let Some(owner) = self
                .by_connection
                .get(&epoch.connection_id)
                .and_then(|binding| binding.failed_media.clone())
            {
                let _ = owner.try_send(event);
                return;
            } else {
                (
                    None,
                    self.remove_epoch_locked(epoch)
                        .and_then(|removed| removed.stream),
                    true,
                )
            }
        };
        if let Some(route) = route {
            begin_outbound_cleanup(
                self.self_weak.clone(),
                Arc::clone(&self.coordinator),
                route,
                self.lifecycle.clone(),
                self.out_tx.clone(),
                None,
                source,
            );
        } else if deliver_inbound {
            if let Some(stream) = stream {
                self.close_stream_retained(stream);
            }
            self.deliver_terminal_event(event, source).await;
        }
    }

    async fn deliver_terminal_event_to(
        lifecycle: &AdapterLifecycleSinkSlot,
        events: &mpsc::Sender<OrchestratorAdapterEvent>,
        event: AdapterEvent,
        source: &'static str,
    ) {
        let delivery = lifecycle
            .queue_or_deliver_orchestrator_terminal(events, event)
            .await;
        if delivery == TerminalDelivery::Undeliverable {
            warn!(source, "SipAdapter terminal event was undeliverable");
        }
    }

    fn map_session_err(err: crate::errors::SessionError) -> RvoipError {
        RvoipError::Adapter(format!("rvoip-sip: {}", err))
    }
}

/// The committed audio selection of one SIP session, or `None` while no
/// offer/answer is complete (or one is pending) or the dialog is not
/// established. Reads the same session-store values the media layer encodes
/// with; the session revision orders successive selections.
fn committed_audio_media(
    session: &crate::session_store::state::SessionState,
    revision: u64,
) -> Option<rvoip_core::adapter::CommittedAudioMedia> {
    if !session.sdp_negotiated
        || session.pending_offer_answer.is_some()
        || !matches!(
            session.call_state,
            CallState::Active | CallState::Bridged | CallState::OnHold
        )
    {
        return None;
    }
    let config = session.negotiated_config.as_ref()?;
    let media = rvoip_core::adapter::CommittedAudioMedia::new(
        revision,
        config.codec.to_ascii_uppercase(),
        session.committed_negotiated_payload_type()?,
        config.sample_rate,
        config.channels,
    );
    let profile = committed_audio_profile(session);
    let media = match session.media_security.as_ref() {
        None => match profile {
            Some(profile) if matches!(profile.as_str(), "RTP/AVP" | "RTP/AVPF") => {
                media.with_media_profile(profile)
            }
            _ => media,
        },
        Some(security) => {
            use crate::api::events::{MediaSecurityKeying, MediaSecurityProfile};
            // A secured selection always names its profile; one that does not
            // match the negotiated security is not reported at all.
            let profile = profile.filter(|profile| match security.profile {
                MediaSecurityProfile::RtpSavp => {
                    matches!(profile.as_str(), "RTP/SAVP" | "RTP/SAVPF")
                }
                MediaSecurityProfile::UdpTlsRtpSavp => {
                    matches!(profile.as_str(), "UDP/TLS/RTP/SAVP" | "UDP/TLS/RTP/SAVPF")
                }
            })?;
            let keying = match security.keying {
                MediaSecurityKeying::Sdes => "sdes",
                MediaSecurityKeying::DtlsSrtp => "dtls_srtp",
            };
            media.with_security(
                profile,
                keying,
                security.suite.as_str(),
                security.contexts_installed,
            )
        }
    };
    media.valid().then_some(media)
}

/// The audio transport profile both completed descriptions agree on for the
/// committed payload type. Unknown or mismatched profiles yield `None`; they
/// never imply plaintext.
fn committed_audio_profile(session: &crate::session_store::state::SessionState) -> Option<String> {
    fn profile(sdp: &str, payload: u8) -> Option<String> {
        let parsed = rvoip_sip_core::types::sdp::SdpSession::from_str(sdp).ok()?;
        let audio = parsed
            .media_descriptions
            .iter()
            .find(|m| m.media.eq_ignore_ascii_case("audio") && m.port != 0)?;
        audio
            .formats
            .iter()
            .any(|p| p.parse::<u8>().ok() == Some(payload))
            .then(|| audio.protocol.to_ascii_uppercase())
    }
    let payload = session.committed_negotiated_payload_type()?;
    let local = profile(session.local_sdp.as_deref()?, payload)?;
    let remote = profile(session.remote_sdp.as_deref()?, payload)?;
    (local == remote).then_some(local)
}

async fn wait_for_route_cancel(cancel: &mut watch::Receiver<bool>) {
    loop {
        if *cancel.borrow_and_update() {
            return;
        }
        if cancel.changed().await.is_err() {
            return;
        }
    }
}

/// Linearize a successful adapter activation with the exact SIP dialog being
/// answered. INVITE dispatch and dormant media binding are not sufficient:
/// returning a receipt while the coordinator is still `Initiating` lets an
/// immediate application hangup enter the CANCEL path even if a peer's fast
/// 200 OK has already won the race. The late-answer compensation then authors
/// a BYE whose final response is outside the caller's teardown result.
async fn wait_for_outbound_session_active(
    coordinator: &UnifiedCoordinator,
    route: &SipOutboundRoute,
) -> Result<(), SipActivationFailure> {
    let lifecycle_handle = route
        .lifecycle_handle()
        .ok_or(SipActivationFailure::RouteEnded)?;
    let deadline = tokio::time::Instant::now() + SIP_OUTBOUND_ACTIVATION_TIMEOUT;
    let mut lifecycle = coordinator.lifecycle_watcher_exact(&lifecycle_handle);
    let mut cancel = route.cancel.subscribe();
    let mut terminal_fact_deadline = None;

    loop {
        let snapshot = coordinator
            .lifecycle_snapshot_exact(&lifecycle_handle)
            .await
            .map_err(|_| SipActivationFailure::RouteEnded)?;
        if let Some(terminal) = snapshot.terminal.as_ref() {
            // The lifecycle records the terminal fact before the adapter's
            // own event translator sees it. Stage it on the route now, so the
            // activation failure it causes reports the actual cause (such as
            // the peer's final response) instead of a generic failure.
            route.stage_event(outbound_terminal_event(
                route.connection_id.clone(),
                terminal,
            ));
            return Err(SipActivationFailure::RouteEnded);
        }
        match snapshot.state {
            Some(CallState::Active) => return Ok(()),
            // A final state is committed just before its terminal fact is
            // recorded. Wait a bounded time for that fact rather than fail
            // activation without its cause.
            Some(state) if state.is_final() => {
                let wait_until = *terminal_fact_deadline.get_or_insert_with(|| {
                    deadline.min(tokio::time::Instant::now() + SIP_RETAINED_TASK_TIMEOUT)
                });
                if tokio::time::Instant::now() >= wait_until {
                    return Err(SipActivationFailure::RouteEnded);
                }
            }
            Some(CallState::CancelPending | CallState::Cancelling | CallState::Terminating) => {
                return Err(SipActivationFailure::RouteEnded);
            }
            None => return Err(SipActivationFailure::RouteEnded),
            Some(_) => {}
        }

        tokio::select! {
            biased;
            _ = wait_for_route_cancel(&mut cancel) => {
                return Err(SipActivationFailure::RouteEnded);
            }
            _ = tokio::time::sleep_until(terminal_fact_deadline.unwrap_or(deadline)) => {
                return Err(if terminal_fact_deadline.is_some() {
                    SipActivationFailure::RouteEnded
                } else {
                    SipActivationFailure::InviteFailed
                });
            }
            changed = lifecycle.changed() => {
                if changed.is_err() {
                    return Err(SipActivationFailure::RouteEnded);
                }
            }
        }
    }
}

/// The adapter event for a terminal lifecycle fact, as the event translator
/// publishes it for `CallFailed`, `CallCancelled` and `CallEnded`.
fn outbound_terminal_event(
    connection_id: ConnectionId,
    terminal: &crate::api::lifecycle::CallTerminalInfo,
) -> AdapterEvent {
    use crate::api::lifecycle::CallTerminalInfo;
    match terminal {
        CallTerminalInfo::Failed {
            status_code,
            reason,
        } => AdapterEvent::Failed {
            connection_id,
            detail: format!("{status_code} {reason}"),
        },
        CallTerminalInfo::Cancelled => AdapterEvent::Ended {
            connection_id,
            reason: EndReason::Cancelled,
        },
        CallTerminalInfo::Ended { .. } => AdapterEvent::Ended {
            connection_id,
            reason: EndReason::Normal,
        },
    }
}

async fn wait_for_outbound_session_release(
    coordinator: &UnifiedCoordinator,
    lifecycle_handle: &SessionRegistryHandle,
) -> bool {
    let deadline = tokio::time::Instant::now() + SIP_RETAINED_TASK_TIMEOUT;
    let mut poll_delay = Duration::from_millis(5);
    loop {
        match tokio::time::timeout_at(deadline, coordinator.get_state_exact(lifecycle_handle)).await
        {
            Ok(Ok(_)) => {}
            Ok(Err(_)) => return true,
            Err(_) => return false,
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return false;
        }
        tokio::time::sleep_until(std::cmp::min(deadline, now + poll_delay)).await;
        poll_delay = std::cmp::min(poll_delay.saturating_mul(2), Duration::from_millis(100));
    }
}

fn outbound_force_reclaim_required(finalized: bool, session_released: bool) -> bool {
    !finalized || !session_released
}

async fn run_inbound_drain(
    coordinator: Arc<UnifiedCoordinator>,
    epoch: SipRouteEpoch,
    stream: Option<Arc<crate::media_stream::SipMediaStream>>,
    fast_auto_accept: bool,
    lifecycle: AdapterLifecycleSinkSlot,
    events: mpsc::Sender<OrchestratorAdapterEvent>,
    cleanup_result: Arc<AtomicBool>,
) {
    let lifecycle_handle = epoch.admitted_handle().cloned();
    let state = if let Some(handle) = lifecycle_handle.as_ref() {
        tokio::time::timeout(
            SIP_RETAINED_TASK_TIMEOUT,
            coordinator.get_state_exact(handle),
        )
        .await
        .ok()
        .and_then(Result::ok)
    } else {
        None
    };
    let action = failed_inbound_termination(state, fast_auto_accept);
    let network_complete = match action {
        FailedInboundTermination::Reject => {
            let rejected = if let Some(handle) = lifecycle_handle.as_ref() {
                matches!(
                    tokio::time::timeout(
                        SIP_RETAINED_TASK_TIMEOUT,
                        crate::api::respond::RejectBuilder::new_captured(
                            Arc::clone(&coordinator),
                            epoch.session_id.clone(),
                            Some(handle.clone()),
                        )
                        .with_status(503)
                        .with_reason("SIP Adapter Draining")
                        .send(),
                    )
                    .await,
                    Ok(Ok(()))
                )
            } else {
                false
            };
            rejected
                || if let Some(handle) = lifecycle_handle.as_ref() {
                    matches!(
                        tokio::time::timeout(
                            SIP_RETAINED_TASK_TIMEOUT,
                            coordinator.hangup_exact(handle),
                        )
                        .await,
                        Ok(Ok(()))
                    )
                } else {
                    false
                }
        }
        FailedInboundTermination::Hangup => {
            if let Some(handle) = lifecycle_handle.as_ref() {
                matches!(
                    tokio::time::timeout(
                        SIP_RETAINED_TASK_TIMEOUT,
                        coordinator.hangup_exact(handle),
                    )
                    .await,
                    Ok(Ok(()))
                )
            } else {
                false
            }
        }
        FailedInboundTermination::CleanupOnly => lifecycle_handle.as_ref().is_some_and(|handle| {
            coordinator
                .helpers
                .state_machine
                .store
                .get_session_snapshot_exact(handle)
                .is_err()
        }),
    };
    let network_success = network_complete
        || if let Some(handle) = lifecycle_handle.as_ref() {
            matches!(
                tokio::time::timeout(
                    SIP_RETAINED_TASK_TIMEOUT,
                    coordinator.finalize_local_bye_exact(handle, "SIP adapter drain"),
                )
                .await,
                Ok(Ok(()))
            )
        } else {
            false
        };

    let media_success = if let Some(stream) = stream {
        matches!(
            tokio::time::timeout(
                SIP_RETAINED_TASK_TIMEOUT,
                (stream as Arc<dyn MediaStream>).close(),
            )
            .await,
            Ok(Ok(()))
        )
    } else {
        true
    };
    cleanup_result.store(network_success && media_success, Ordering::Release);
    SipAdapter::deliver_terminal_event_to(
        &lifecycle,
        &events,
        AdapterEvent::Ended {
            connection_id: epoch.connection_id,
            reason: EndReason::BridgeTorn,
        },
        "adapter-drain-inbound",
    )
    .await;
}

async fn run_outbound_activation(
    weak_adapter: Weak<SipAdapter>,
    coordinator: Arc<UnifiedCoordinator>,
    route: Arc<SipOutboundRoute>,
    lifecycle: AdapterLifecycleSinkSlot,
    events: mpsc::Sender<OrchestratorAdapterEvent>,
    retained_tasks: Arc<RetainedTasks>,
) {
    let result = {
        let activation = activate_outbound_route(
            weak_adapter.clone(),
            Arc::clone(&coordinator),
            Arc::clone(&route),
            events.clone(),
        );
        tokio::pin!(activation);
        if let Some(peer) = route.context.outbound_peer() {
            let mut revoked = peer.revocation();
            tokio::select! {
                biased;
                _ = wait_for_route_cancel(&mut revoked) => {
                    if route.cleanup_snapshot().0 == SipOutboundWireState::NotStarted {
                        Err(SipActivationFailure::PeerRevokedBeforeDispatch)
                    } else {
                        // The INVITE may have left. Capture its exact admitted
                        // lifetime so retained cleanup can CANCEL or BYE it;
                        // never report this as zero-wire.
                        if let Some(adapter) = weak_adapter.upgrade() {
                            adapter.promote_outbound_route_if_admitted(&route);
                        }
                        Err(SipActivationFailure::RouteEnded)
                    }
                }
                result = &mut activation => result,
            }
        } else {
            activation.await
        }
    };
    match result {
        Ok(receipt) => {
            let media_weak_adapter = weak_adapter.clone();
            let media_coordinator = Arc::clone(&coordinator);
            let media_route = Arc::clone(&route);
            let media_lifecycle = lifecycle.clone();
            let media_events = events.clone();
            let monitor_spawned = retained_tasks.spawn(async move {
                monitor_outbound_media(
                    media_weak_adapter,
                    media_coordinator,
                    media_route,
                    media_lifecycle,
                    media_events,
                )
                .await;
            });
            if !monitor_spawned || !route.complete_activation_success(receipt) {
                route.complete_activation_failure(SipActivationFailure::RouteEnded);
                begin_outbound_cleanup(
                    weak_adapter,
                    coordinator,
                    route,
                    lifecycle,
                    events,
                    None,
                    "activation-terminal",
                );
            }
        }
        Err(failure) => {
            route.complete_activation_failure(failure);
            begin_outbound_cleanup(
                weak_adapter,
                coordinator,
                Arc::clone(&route),
                lifecycle,
                events,
                Some(AdapterEvent::Failed {
                    connection_id: route.connection_id.clone(),
                    detail: if failure == SipActivationFailure::PeerRevokedBeforeDispatch {
                        "joined outbound peer unavailable before INVITE"
                    } else {
                        "SIP outbound activation failed"
                    }
                    .to_string(),
                }),
                "activation-failed",
            );
        }
    }
}

async fn activate_outbound_route(
    weak_adapter: Weak<SipAdapter>,
    coordinator: Arc<UnifiedCoordinator>,
    route: Arc<SipOutboundRoute>,
    events: mpsc::Sender<OrchestratorAdapterEvent>,
) -> Result<OutboundActivation, SipActivationFailure> {
    let from = route
        .context
        .from_uri()
        .map(str::to_owned)
        .unwrap_or_else(|| "sip:anonymous@invalid".to_string());
    let mut builder = coordinator
        .invite(Some(from), route.target.clone())
        .with_reserved_session_id(route.session_id.clone());
    if let Some(auth) = route.context.auth() {
        builder = builder.with_auth(auth.clone());
    }
    if let Some(outbound_proxy_uri) = route.context.outbound_proxy_uri() {
        builder = builder.with_outbound_proxy(outbound_proxy_uri.to_owned());
    }
    if !route.context.registered_flow_routes().is_empty() {
        let exact_routes = route
            .context
            .registered_flow_routes()
            .iter()
            .map(|registered| {
                let transport = match registered.transport() {
                    rvoip_sip_registrar::Transport::TCP => {
                        rvoip_sip_transport::transport::TransportType::Tcp
                    }
                    rvoip_sip_registrar::Transport::TLS => {
                        rvoip_sip_transport::transport::TransportType::Tls
                    }
                    rvoip_sip_registrar::Transport::WS => {
                        rvoip_sip_transport::transport::TransportType::Ws
                    }
                    rvoip_sip_registrar::Transport::WSS => {
                        rvoip_sip_transport::transport::TransportType::Wss
                    }
                    _ => return Err(SipActivationFailure::InvalidPlan),
                };
                let flow_id = rvoip_sip_transport::TransportFlowId::from_process_local_value(
                    registered.process_local_flow_id(),
                )
                .ok_or(SipActivationFailure::InvalidPlan)?;
                Ok(
                    rvoip_sip_transport::TransportRoute::new(registered.remote_addr())
                        .with_transport_type(transport)
                        .with_flow_id(flow_id),
                )
            })
            .collect::<Result<Vec<_>, SipActivationFailure>>()?;
        builder = builder.with_registered_flow_routes(exact_routes);
    }
    let headers = route
        .context
        .initial_headers()
        .iter()
        .map(|(name, value)| {
            TypedHeader::Other(name.clone(), HeaderValue::Raw(value.as_bytes().to_vec()))
        })
        .collect();
    builder = builder
        .with_headers(headers)
        .map_err(|_| SipActivationFailure::InvalidPlan)?;

    // A peer-bound call claims its single dispatch at the last moment before
    // the wire becomes possible; a refusal here sent nothing.
    if let Some(peer) = route.context.outbound_peer() {
        if !peer.try_begin_dispatch() {
            return Err(SipActivationFailure::PeerRevokedBeforeDispatch);
        }
    }
    // `Possible` begins immediately before the first poll of `send`: cleanup
    // must assume a packet escaped if this future is subsequently cancelled.
    route.begin_wire_send()?;
    let mut cancel = route.cancel.subscribe();
    let send = builder.send();
    tokio::pin!(send);
    let returned_session = tokio::select! {
        biased;
        _ = wait_for_route_cancel(&mut cancel) => {
            if let Some(adapter) = weak_adapter.upgrade() {
                adapter.promote_outbound_route_if_admitted(&route);
            }
            return Err(SipActivationFailure::RouteEnded);
        }
        // The first INVITE's send includes DNS resolution and the TCP/TLS
        // connect and handshake. The short retained-cleanup budget would
        // cancel a reachable peer whose handshake takes longer than 2 s;
        // bound the send by the outbound activation budget instead.
        result = tokio::time::timeout(SIP_OUTBOUND_ACTIVATION_TIMEOUT, &mut send) => {
            match result {
                Ok(Ok(session_id)) => session_id,
                Ok(Err(crate::errors::SessionError::InviteNotSent(_))) => {
                    route.mark_wire_not_sent();
                    if let Some(adapter) = weak_adapter.upgrade() {
                        adapter.promote_outbound_route_if_admitted(&route);
                    }
                    return Err(SipActivationFailure::InviteNotSent);
                }
                Ok(Err(_)) | Err(_) => {
                    if let Some(adapter) = weak_adapter.upgrade() {
                        adapter.promote_outbound_route_if_admitted(&route);
                    }
                    return Err(SipActivationFailure::InviteFailed);
                }
            }
        },
    };
    if returned_session != route.session_id {
        return Err(SipActivationFailure::InviteFailed);
    }
    route.mark_wire_sent();

    // The coordinator has now admitted the reserved SessionId through the
    // shared authority. Replace the preparation-object identity with that
    // exact handle before any staged event or media binding becomes public.
    let adapter = weak_adapter
        .upgrade()
        .ok_or(SipActivationFailure::RouteEnded)?;
    if adapter.promote_outbound_route_if_admitted(&route).is_none() {
        return Err(SipActivationFailure::RouteEnded);
    }
    drop(adapter);

    let external_reference =
        ExternalConnectionReference::new("sip.call-id", Arc::clone(&route.sip_call_id))
            .map_err(|_| SipActivationFailure::InvalidPlan)?;
    let receipt = OutboundActivation::with_external_reference(external_reference);

    let remote_terminal = route.publish_staged_events(&events).await?;
    if remote_terminal {
        return Err(SipActivationFailure::RouteEnded);
    }

    // Bind the receive path as soon as the exact route is published. The
    // retained driver remains dormant until a 183 or final answer commits
    // negotiated media, while outbound writes stay disabled until
    // complete_activation_success. This permits receive-only early media
    // without treating provisional signaling as final activation.
    let mut cancel = route.cancel.subscribe();
    let bind = route
        .stream
        .start_bind(Arc::clone(&coordinator), route.session_id.clone());
    tokio::pin!(bind);
    tokio::select! {
        biased;
        _ = wait_for_route_cancel(&mut cancel) => {
            return Err(SipActivationFailure::RouteEnded);
        }
        result = tokio::time::timeout(SIP_RETAINED_TASK_TIMEOUT, &mut bind) => {
            result
                .map_err(|_| SipActivationFailure::MediaFailed)?
                .map_err(|_| SipActivationFailure::MediaFailed)?
        },
    }
    if !route.stream.is_bound_to(&coordinator, &route.session_id) {
        return Err(SipActivationFailure::MediaFailed);
    }

    wait_for_outbound_session_active(&coordinator, &route).await?;

    // A final SIP answer and an Active dialog do not imply that the retained
    // media driver has finished binding its negotiated RTP session.  The
    // adapter activation receipt is the public hand-off point used by core to
    // attach bridge sinks, so returning while this exact stream is still
    // `Binding` creates a race where a successfully committed connection is
    // immediately unusable.  Preserve early-media setup above, then make the
    // final receipt wait for the same retained driver to publish `Bound`.
    let mut cancel = route.cancel.subscribe();
    let bind = route
        .stream
        .bind(Arc::clone(&coordinator), route.session_id.clone());
    tokio::pin!(bind);
    tokio::select! {
        biased;
        _ = wait_for_route_cancel(&mut cancel) => {
            return Err(SipActivationFailure::RouteEnded);
        }
        result = tokio::time::timeout(SIP_RETAINED_TASK_TIMEOUT, &mut bind) => {
            result
                .map_err(|_| SipActivationFailure::MediaFailed)?
                .map_err(|_| SipActivationFailure::MediaFailed)?
        },
    }

    Ok(receipt)
}

async fn monitor_outbound_media(
    weak_adapter: Weak<SipAdapter>,
    coordinator: Arc<UnifiedCoordinator>,
    route: Arc<SipOutboundRoute>,
    lifecycle: AdapterLifecycleSinkSlot,
    events: mpsc::Sender<OrchestratorAdapterEvent>,
) {
    let mut media = route.stream.subscribe_lifecycle();
    let mut peer_revoked = route.context.outbound_peer().map(|peer| peer.revocation());
    loop {
        // Copy the state out of the watch guard before an arm can request
        // cleanup. Cleanup closes the same stream and publishes a new
        // lifecycle state; retaining the read guard across that publication
        // would self-deadlock the Tokio worker.
        let media_state = *media.borrow_and_update();
        match media_state {
            crate::media_stream::SipMediaLifecycle::Failed => {
                begin_outbound_cleanup(
                    weak_adapter,
                    coordinator,
                    Arc::clone(&route),
                    lifecycle,
                    events,
                    Some(AdapterEvent::Failed {
                        connection_id: route.connection_id.clone(),
                        detail: "SIP media driver failed".to_string(),
                    }),
                    SIP_OUTBOUND_MEDIA_FAILED_SOURCE,
                );
                return;
            }
            crate::media_stream::SipMediaLifecycle::Closing
            | crate::media_stream::SipMediaLifecycle::Closed => return,
            crate::media_stream::SipMediaLifecycle::Dormant
            | crate::media_stream::SipMediaLifecycle::Binding
            | crate::media_stream::SipMediaLifecycle::Bound => {}
        }
        let revoked = async {
            match peer_revoked.as_mut() {
                Some(signal) => wait_for_route_cancel(signal).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            biased;
            _ = revoked => {
                // The peer this call depends on retired after dispatch:
                // retained cleanup ends the call on the wire.
                begin_outbound_cleanup(
                    weak_adapter,
                    coordinator,
                    Arc::clone(&route),
                    lifecycle,
                    events,
                    Some(AdapterEvent::Failed {
                        connection_id: route.connection_id.clone(),
                        detail: "joined outbound peer retired".to_string(),
                    }),
                    "outbound-peer-retired",
                );
                return;
            }
            changed = media.changed() => {
                if changed.is_err() {
                    return;
                }
            }
        }
    }
}

fn begin_outbound_cleanup(
    weak_adapter: Weak<SipAdapter>,
    coordinator: Arc<UnifiedCoordinator>,
    route: Arc<SipOutboundRoute>,
    lifecycle: AdapterLifecycleSinkSlot,
    events: mpsc::Sender<OrchestratorAdapterEvent>,
    event: Option<AdapterEvent>,
    source: &'static str,
) {
    route.complete_activation_failure(SipActivationFailure::RouteEnded);
    if !route.request_cleanup(event) {
        return;
    }
    let Some(adapter) = weak_adapter.upgrade() else {
        route.complete_cleanup(false);
        return;
    };
    let retained_tasks = Arc::clone(&adapter.retained_tasks);
    let cleanup_tasks = Arc::clone(&retained_tasks);
    drop(adapter);
    let completion_route = Arc::clone(&route);
    let spawned = retained_tasks.spawn(async move {
        run_outbound_cleanup(
            weak_adapter,
            coordinator,
            route,
            lifecycle,
            events,
            source,
            cleanup_tasks,
        )
        .await;
    });
    if !spawned {
        completion_route.complete_cleanup(false);
    }
}

/// Run an outbound cleanup's one hangup after the call's media failed, and
/// report the end signaling had already reached, if any.
///
/// A peer BYE stops the media pump from its CleanupMedia action while it
/// holds the session lane, before it commits Terminated, so the media
/// failure is usually seen before the session layer's `CallEnded`. As in
/// `SipAdapter::terminate_failed_media` for inbound calls, a `HangupCall`
/// that meets no transition under the lane, or no lane outcome at all while
/// this cleanup sent no BYE of its own, means signaling ended first, and the
/// exact lifecycle snapshot decides how. The hangup keeps the same bound as
/// the plain cleanup hangup.
async fn hangup_after_outbound_media_failure(
    coordinator: &UnifiedCoordinator,
    handle: &SessionRegistryHandle,
) -> (
    Result<crate::errors::Result<()>, tokio::time::error::Elapsed>,
    Option<EndReason>,
) {
    let deadline = tokio::time::Instant::now() + SIP_CONFIRMED_HANGUP_TIMEOUT;
    let bye_generation_before = coordinator
        .dialog_adapter()
        .outgoing_bye_generation_exact(handle)
        .unwrap_or(0);
    let (dispatched_tx, mut dispatched_rx) = tokio::sync::oneshot::channel();
    let hangup = coordinator.hangup_exact_reporting_dispatch(handle, dispatched_tx);
    tokio::pin!(hangup);
    let mut joined = None;
    // The coordinator reports (or drops) the lane outcome before the hangup
    // can complete, so polling it first is ordered, not a race.
    let transitioned = tokio::select! {
        biased;
        outcome = &mut dispatched_rx => outcome.ok(),
        result = &mut hangup => {
            joined = Some(result);
            None
        }
        _ = tokio::time::sleep_until(deadline) => None,
    };
    // `Some(lane_noop)`: signaling may have ended first and the snapshot
    // decides. `None`: this cleanup authored a hangup, so media failed first.
    let signaling_evidence = match transitioned {
        Some(true) => None,
        Some(false) => Some(true),
        None if coordinator
            .dialog_adapter()
            .has_outgoing_bye_after_exact(handle, bye_generation_before) =>
        {
            None
        }
        None => Some(false),
    };
    let signaling_end = match signaling_evidence {
        Some(lane_noop) => coordinator
            .lifecycle_snapshot_exact(handle)
            .await
            .ok()
            .and_then(|snapshot| signaling_end_before_media_failure(&snapshot, lane_noop)),
        None => None,
    };
    let hangup = match joined {
        Some(result) => Ok(result),
        None => tokio::time::timeout_at(deadline, &mut hangup).await,
    };
    (hangup, signaling_end)
}

/// Report the signaling end, not a media failure, for an outbound route
/// whose media stopped because signaling had already ended. A media security
/// failure recorded for the call still turns the end into a failure, exactly
/// as in `translate_api_event`.
///
/// The translator may still hold what the peer sent before that end, so this
/// first waits for it to reach the end.
async fn settle_outbound_media_failure(
    weak_adapter: &Weak<SipAdapter>,
    route: &SipOutboundRoute,
    reason: EndReason,
) {
    debug!(
        ?reason,
        "SipAdapter outbound media stopped after signaling ended; reporting the signaling terminal"
    );
    route.wait_remote_terminal().await;
    route.settle_media_failure_as_signaling_end(|| {
        let security_failure = weak_adapter.upgrade().and_then(|adapter| {
            adapter
                .media_security_failures
                .remove(&route.session_id)
                .map(|(_, failure)| media_security_failure_detail(failure))
        });
        AdapterEvent::Ended {
            connection_id: route.connection_id.clone(),
            reason: match security_failure {
                Some(detail) => EndReason::Failed { detail },
                None => reason,
            },
        }
    });
}

async fn run_outbound_cleanup(
    weak_adapter: Weak<SipAdapter>,
    coordinator: Arc<UnifiedCoordinator>,
    route: Arc<SipOutboundRoute>,
    lifecycle: AdapterLifecycleSinkSlot,
    events: mpsc::Sender<OrchestratorAdapterEvent>,
    source: &'static str,
    retained_tasks: Arc<RetainedTasks>,
) {
    let (wire, remote_terminal) = route.cleanup_snapshot();
    let lifecycle_handle = route.lifecycle_handle();
    let mut wire_teardown_success = wire == SipOutboundWireState::NotStarted || remote_terminal;
    let mut confirmed_hangup_timed_out = false;
    let mut local_release_success = true;
    // A media failure may only be the effect of signaling that had already
    // ended (a peer BYE); the cleanup's hangup below tells the two apart.
    let media_failed = source == SIP_OUTBOUND_MEDIA_FAILED_SOURCE && !remote_terminal;
    if source == SIP_OUTBOUND_MEDIA_FAILED_SOURCE && remote_terminal {
        // The signaling end was staged between the media failure's request for
        // this cleanup and now. This cleanup has sent nothing yet, so that end
        // is the cause of the media failure, not an effect of the cleanup.
        route.yield_media_failure_to_staged_terminal();
    }
    if wire != SipOutboundWireState::NotStarted {
        let exact_already_released = lifecycle_handle.as_ref().is_some_and(|handle| {
            coordinator
                .helpers
                .state_machine
                .store
                .get_session_snapshot_exact(handle)
                .is_err()
        });
        if exact_already_released {
            wire_teardown_success = true;
            local_release_success = true;
            if let Some(handle) = lifecycle_handle.as_ref().filter(|_| media_failed) {
                // Signaling released the session before this cleanup sent
                // anything, so its recorded terminal fact decides.
                let signaling_end = coordinator
                    .lifecycle_snapshot_exact(handle)
                    .await
                    .ok()
                    .and_then(|snapshot| signaling_end_before_media_failure(&snapshot, false));
                if let Some(reason) = signaling_end {
                    settle_outbound_media_failure(&weak_adapter, &route, reason).await;
                }
            }
        } else if let Some(handle) = lifecycle_handle.as_ref() {
            if !remote_terminal {
                // `hangup` is the sole network compensation authority. Depending
                // on dialog phase it emits the one legal CANCEL or BYE; this
                // helper never retries it and therefore cannot duplicate the
                // teardown request.
                let hangup = if media_failed {
                    let (hangup, signaling_end) =
                        hangup_after_outbound_media_failure(&coordinator, handle).await;
                    if let Some(reason) = signaling_end {
                        settle_outbound_media_failure(&weak_adapter, &route, reason).await;
                    }
                    hangup
                } else {
                    tokio::time::timeout(
                        SIP_CONFIRMED_HANGUP_TIMEOUT,
                        coordinator.hangup_exact(handle),
                    )
                    .await
                };
                confirmed_hangup_timed_out = hangup.is_err();
                wire_teardown_success = matches!(hangup, Ok(Ok(())));
            }

            // Early CANCEL returns after dispatch and the coordinator's normal
            // peer-terminal watchdog is intentionally much longer than adapter
            // drain. Give the peer one bounded window, then release local dialog,
            // media, and session ownership without sending another packet. An
            // established BYE whose confirmed-hangup deadline already elapsed has
            // consumed that bounded window, so proceed directly to exact local
            // finalization instead of spending a second full wait interval.
            local_release_success = if confirmed_hangup_timed_out {
                false
            } else {
                wait_for_outbound_session_release(&coordinator, handle).await
            };
            if !local_release_success {
                let finalized = matches!(
                    tokio::time::timeout(
                        SIP_RETAINED_TASK_TIMEOUT,
                        coordinator
                            .finalize_local_bye_exact(handle, "SIP outbound retained cleanup",),
                    )
                    .await,
                    Ok(Ok(()))
                );
                let released_after_finalization = if finalized {
                    wait_for_outbound_session_release(&coordinator, handle).await
                } else {
                    false
                };
                if outbound_force_reclaim_required(finalized, released_after_finalization) {
                    // Terminal event publication is deliberately synchronous on
                    // the normal path, but a blocked/failed application consumer
                    // must never retain SIP capacity. This fallback omits event
                    // publication and makes authoritative local reclamation the
                    // first cancellation-safe operation.
                    if let Ok(cleanup) = tokio::time::timeout(
                        SIP_RETAINED_TASK_TIMEOUT,
                        coordinator.begin_force_reclaim_local_session_exact(handle),
                    )
                    .await
                    {
                        // Authoritative store/registry ownership was already
                        // released. The lower continuation remains retained even
                        // if adapter drain closes new task admission while this
                        // parent cleanup is running.
                        retained_tasks.spawn_child(cleanup.finish());
                    }
                }
                local_release_success =
                    wait_for_outbound_session_release(&coordinator, handle).await;
            }
        } else {
            // A possibly-sent route without an exact admitted lifetime cannot
            // safely author CANCEL/BYE or local reclamation against a raw ID.
            wire_teardown_success = false;
            local_release_success = false;
        }
    }

    // SipMediaStream::close owns bounded driver joins and publishes Closed
    // only after they finish or are aborted.
    let stream: Arc<dyn MediaStream> = Arc::clone(&route.stream) as Arc<dyn MediaStream>;
    let media_success = stream.close().await.is_ok();
    let terminal = route.seal_cleanup_event();
    if let Some(adapter) = weak_adapter.upgrade() {
        adapter.retire_outbound_route(&route);
    }
    let terminal_delivered = if let Some(event) = terminal {
        // Wait for core consumption, not queue admission: a failed
        // activation receipt is released only after this, so the route's
        // own terminal wins over core's fallback abort.
        let delivery = tokio::time::timeout(
            SIP_RETAINED_TASK_TIMEOUT,
            lifecycle.queue_or_deliver_orchestrator_terminal_with_receipt(&events, event),
        )
        .await;
        let delivered = matches!(
            delivery,
            Ok(TerminalDelivery::Queued | TerminalDelivery::Fallback)
        );
        if !delivered {
            warn!(
                source,
                "SipAdapter outbound terminal event was undeliverable"
            );
        }
        route.terminal_published.store(delivered, Ordering::Release);
        delivered
    } else {
        true
    };
    route.complete_cleanup(
        wire_teardown_success && local_release_success && media_success && terminal_delivered,
    );
}

impl Drop for SipAdapter {
    fn drop(&mut self) {
        self.draining.store(true, Ordering::Release);
        self.translator_cancel.send_replace(true);
        for stream in self.streams_cache.iter() {
            stream.value().request_close();
        }
        self.retained_tasks.close();
        if self.observer_registered.swap(false, Ordering::AcqRel) {
            self.coordinator
                .remove_inbound_invite_observer(self.inbound_invite_observer_id);
        }
    }
}

#[async_trait::async_trait]
impl ConnectionAdapter for SipAdapter {
    async fn resource_snapshot(
        &self,
    ) -> CoreResult<Option<rvoip_core::resources::AdapterResourceCounts>> {
        let mut counts = rvoip_core::resources::AdapterResourceCounts::default();
        counts.registered_connections = Some(self.by_connection.len());
        counts.outbound_owners = Some(self.outbound_routes.len());
        counts.media_streams = Some(self.streams_cache.len());
        counts.tasks.retained_workers = Some(self.retained_task_count());
        counts.allocated_media_ports = Some(self.allocated_media_port_count().await);
        Ok(Some(counts))
    }

    fn transport(&self) -> Transport {
        Transport::Sip
    }

    fn kind(&self) -> AdapterKind {
        AdapterKind::Interop
    }

    fn lifecycle_capabilities(&self) -> AdapterLifecycleCapabilities {
        AdapterLifecycleCapabilities {
            authoritative_liveness: true,
            atomic_inbound_handoff: true,
            terminal_fallback: true,
            staged_outbound_activation: true,
        }
    }

    fn install_lifecycle_sink(&self, sink: Arc<dyn AdapterLifecycleSink>) -> CoreResult<()> {
        self.lifecycle
            .install(sink)
            .map_err(|_| RvoipError::InvalidState("SIP lifecycle sink already installed"))
    }

    fn is_connection_live(&self, conn: &ConnectionId) -> bool {
        let _mapping = self
            .mapping_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self
            .by_connection
            .get(conn)
            .is_none_or(|binding| binding.failed_media.is_some())
        {
            return false;
        }
        self.outbound_routes
            .get(conn)
            .is_none_or(|route| route.is_publicly_live())
    }

    fn take_inbound_context(&self, conn: &ConnectionId) -> Option<InboundConnectionContext> {
        self.inbound_contexts.take(conn)
    }

    async fn originate(&self, request: OriginateRequest) -> CoreResult<ConnectionHandle> {
        Self::validate_outbound_target(&request.target)?;
        let originate_context = Self::outbound_originate_context(&request)?;
        let session_id = SessionId::new();
        let conn_id = ConnectionId::new();
        let stream = crate::media_stream::SipMediaStream::dormant_deferred(Direction::Outbound);
        let route = SipOutboundRoute::new(
            conn_id.clone(),
            session_id,
            request.target.clone(),
            originate_context,
            stream,
        );
        self.reserve_outbound_route(Arc::clone(&route))?;
        let mut connection = self
            .build_connection(conn_id.clone(), Direction::Outbound)
            .await;
        if !self.is_connection_live(&conn_id) {
            return Err(RvoipError::AdmissionRejected(
                "SIP outbound route ended during connection construction",
            ));
        }
        // Carry the caller-supplied vocabulary IDs through so the consumer's
        // session/participant stay coherent.
        connection.session_id = request.session_id;
        connection.participant_id = request.participant_id;
        connection.capabilities = request.capabilities;
        Ok(ConnectionHandle::new(connection))
    }

    async fn activate_outbound(&self, conn: ConnectionId) -> CoreResult<()> {
        self.activate_outbound_with_receipt(conn).await.map(|_| ())
    }

    async fn activate_outbound_with_receipt(
        &self,
        conn: ConnectionId,
    ) -> CoreResult<OutboundActivation> {
        let route = self
            .outbound_routes
            .get(&conn)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| RvoipError::ConnectionNotFound(conn.clone()))?;
        if self.draining.load(Ordering::Acquire) {
            route.complete_activation_failure(SipActivationFailure::RouteEnded);
            begin_outbound_cleanup(
                self.self_weak.clone(),
                Arc::clone(&self.coordinator),
                Arc::clone(&route),
                self.lifecycle.clone(),
                self.out_tx.clone(),
                None,
                "activation-during-drain",
            );
            return Err(SipActivationFailure::RouteEnded.into_error());
        }
        match route.claim_activation() {
            Ok(true) => {
                let weak_adapter = self.self_weak.clone();
                let coordinator = Arc::clone(&self.coordinator);
                let lifecycle = self.lifecycle.clone();
                let events = self.out_tx.clone();
                let retained_route = Arc::clone(&route);
                let retained_tasks = Arc::clone(&self.retained_tasks);
                let activation_tasks = Arc::clone(&retained_tasks);
                let spawned = retained_tasks.spawn(async move {
                    run_outbound_activation(
                        weak_adapter,
                        coordinator,
                        retained_route,
                        lifecycle,
                        events,
                        activation_tasks,
                    )
                    .await;
                });
                if !spawned {
                    route.complete_activation_failure(SipActivationFailure::RouteEnded);
                    begin_outbound_cleanup(
                        self.self_weak.clone(),
                        Arc::clone(&self.coordinator),
                        Arc::clone(&route),
                        self.lifecycle.clone(),
                        self.out_tx.clone(),
                        None,
                        "activation-not-admitted",
                    );
                }
            }
            Ok(false) => {}
            Err(error) => return Err(error.into_error()),
        }
        route.wait_activation_receipt().await
    }

    async fn start_inbound_early_media(&self, conn: ConnectionId) -> CoreResult<()> {
        if self.outbound_routes.contains_key(&conn) {
            return Err(RvoipError::InvalidState(
                "SIP provisional early media requires an inbound route",
            ));
        }
        let epoch = {
            let _mapping = self
                .mapping_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.route_epoch_for_connection_locked(&conn)
        }
        .ok_or_else(|| RvoipError::ConnectionNotFound(conn.clone()))?;
        let stream = self
            .streams_cache
            .get(&conn)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| RvoipError::InvalidState("SIP inbound media stream is unavailable"))?;

        self.coordinator
            .send_early_media(&epoch.session_id, None)
            .await
            .map_err(Self::map_session_err)?;
        // The eager inbound bind task and this waiter converge on the same
        // immutable coordinator/session target. Waiting here makes a
        // successful core provisional-route call mean the negotiated codec
        // and SRTP-backed writer are ready, without taking the source receiver.
        stream
            .bind(Arc::clone(&self.coordinator), epoch.session_id.clone())
            .await
            .map_err(Self::map_session_err)?;
        let still_current = {
            let _mapping = self
                .mapping_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.epoch_is_current_locked(&epoch)
        };
        if !still_current {
            return Err(RvoipError::ConnectionNotFound(conn));
        }
        Ok(())
    }

    async fn accept(&self, conn: ConnectionId) -> CoreResult<()> {
        let outbound = self.outbound_routes.contains_key(&conn);
        if outbound {
            self.activate_outbound(conn.clone()).await?;
        }
        let inbound_epoch = if outbound {
            None
        } else {
            let _mapping = self
                .mapping_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            Some(
                self.route_epoch_for_connection_locked(&conn)
                    .ok_or_else(|| RvoipError::ConnectionNotFound(conn.clone()))?,
            )
        };
        // Subscribe before the 200 OK can reach the peer: its ACK may commit
        // before accept returns, and the watch retains that committed state.
        let mut inbound_states = match inbound_epoch.as_ref() {
            Some(epoch) => Some(
                self.coordinator
                    .subscribe_call_state_exact(epoch.admitted_handle().ok_or(
                        RvoipError::InvalidState(
                            "SIP inbound route has no exact lifecycle authority",
                        ),
                    )?)
                    .ok_or_else(|| RvoipError::ConnectionNotFound(conn.clone()))?,
            ),
            None => None,
        };
        let mut draining = self.translator_cancel.subscribe();
        let session_id = inbound_epoch
            .as_ref()
            .map(|epoch| epoch.session_id.clone())
            .unwrap_or(self.lookup_session(&conn)?);
        // Reserve the Connected handoff before answering. A full event queue
        // must reject the still-unanswered call with 503; answering first
        // would strand an answered call without its Connected event.
        let connected_permit = match inbound_epoch.as_ref() {
            Some(epoch) => match self.out_tx.try_reserve() {
                Ok(permit) => Some(permit),
                Err(_) => {
                    self.terminate_failed_inbound(
                        &session_id,
                        Some(epoch),
                        503,
                        "Signaling Event Backpressure",
                    )
                    .await;
                    return Err(RvoipError::AdmissionRejected(
                        "SIP connected event capacity unavailable before answer",
                    ));
                }
            },
            None => None,
        };
        let accept_result = if let Some(epoch) = inbound_epoch.as_ref() {
            let lifecycle_handle = epoch.admitted_handle().ok_or(RvoipError::InvalidState(
                "SIP inbound route has no exact lifecycle authority",
            ))?;
            self.coordinator
                .accept_call_with_response(&session_id, lifecycle_handle, None, Vec::new())
                .await
        } else {
            self.coordinator.accept_call(&session_id).await
        };
        if let Err(error) = accept_result {
            drop(connected_permit);
            if let Some(epoch) = inbound_epoch.as_ref() {
                let (status, reason) = failed_inbound_accept_response(&error);
                self.terminate_failed_inbound(&session_id, Some(epoch), status, reason)
                    .await;
            }
            return Err(Self::map_session_err(error));
        }
        let Some(connected_permit) = connected_permit else {
            // Outbound routes publish Connected from their answer event.
            return Ok(());
        };

        // `accept_call` completes after sending the inbound UAS 200 response;
        // the SIP connection is not established until the peer's ACK moves
        // the shared session from Answering to Active. Outbound UAC sessions
        // publish `CallAnswered` when their 200 arrives, but no equivalent API
        // event is emitted for an inbound ACK. Waiting here keeps that
        // protocol distinction out of the public event stream and lets the
        // adapter publish exactly the transport-neutral Connected event at
        // the real establishment boundary. The wait wakes on committed
        // call-state changes of this exact lifetime, drain, or the deadline,
        // instead of polling the session map every 10 ms.
        let Some(states) = inbound_states.as_mut() else {
            return Err(RvoipError::InvalidState(
                "SIP inbound route has no exact lifecycle authority",
            ));
        };
        let deadline = tokio::time::sleep(self.coordinator.setup_teardown_timeout_duration());
        tokio::pin!(deadline);
        loop {
            if self.draining.load(Ordering::Acquire) {
                return Err(RvoipError::AdmissionRejected(
                    "SIP adapter began draining while an inbound accept awaited ACK",
                ));
            }
            let state = *states.borrow_and_update();
            match state {
                Some(CallState::Active | CallState::Bridged) => {
                    let epoch = self
                        .existing_mapped_epoch(&session_id)
                        .filter(|epoch| epoch.connection_id == conn)
                        .ok_or_else(|| RvoipError::ConnectionNotFound(conn.clone()))?;
                    // The ACK establishes signaling, but the inbound stream's
                    // media bind runs independently and may not have finished.
                    // `Connected` tells consumers the stream can be written,
                    // so join that bind (it shares the stream's one retained
                    // driver) within the same setup deadline, as outbound
                    // activation does before its receipt.
                    let stream = self
                        .streams_cache
                        .get(&conn)
                        .map(|entry| Arc::clone(entry.value()))
                        .ok_or_else(|| RvoipError::ConnectionNotFound(conn.clone()))?;
                    tokio::select! {
                        bound = stream.bind(Arc::clone(&self.coordinator), session_id.clone()) => {
                            bound.map_err(Self::map_session_err)?;
                        }
                        _ = draining.changed() => {
                            return Err(RvoipError::AdmissionRejected(
                                "SIP adapter began draining while an inbound accept awaited media",
                            ));
                        }
                        () = &mut deadline => {
                            return Err(RvoipError::AdmissionRejected(
                                "SIP inbound accept timed out awaiting media readiness",
                            ));
                        }
                    }
                    if self.draining.load(Ordering::Acquire) {
                        return Err(RvoipError::AdmissionRejected(
                            "SIP adapter began draining while an inbound accept awaited media",
                        ));
                    }
                    if !matches!(
                        *states.borrow_and_update(),
                        Some(CallState::Active | CallState::Bridged)
                    ) {
                        return Err(RvoipError::InvalidState(
                            "SIP inbound session ended while awaiting media readiness",
                        ));
                    }
                    stream.try_frames_out()?;
                    // As in `try_send_for_epoch`, the epoch check and the
                    // enqueue share `mapping_lock`, so retirement cannot slip
                    // between them. The reserved slot cannot be full.
                    let mapping = self
                        .mapping_lock
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if !self.epoch_is_current_locked(&epoch) {
                        return Err(RvoipError::ConnectionNotFound(conn));
                    }
                    connected_permit.send(OrchestratorAdapterEvent::Public(
                        AdapterEvent::Connected {
                            connection_id: conn.clone(),
                        },
                    ));
                    drop(mapping);
                    self.publish_committed_media(&epoch);
                    return Ok(());
                }
                Some(state) if state.is_final() || state == CallState::Terminating => {
                    return Err(RvoipError::InvalidState(
                        "SIP inbound session ended before ACK establishment",
                    ));
                }
                Some(_) => {}
                // The exact lifetime was removed.
                None => return Err(RvoipError::ConnectionNotFound(conn)),
            }
            tokio::select! {
                changed = states.changed() => {
                    if changed.is_err() {
                        return Err(RvoipError::ConnectionNotFound(conn));
                    }
                }
                _ = draining.changed() => {
                    return Err(RvoipError::AdmissionRejected(
                        "SIP adapter began draining while an inbound accept awaited ACK",
                    ));
                }
                () = &mut deadline => {
                    return Err(RvoipError::AdmissionRejected(
                        "SIP inbound accept timed out awaiting ACK",
                    ));
                }
            }
        }
    }

    async fn reject(&self, conn: ConnectionId, reason: RejectReason) -> CoreResult<()> {
        let epoch = {
            let _mapping = self
                .mapping_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.route_epoch_for_connection_locked(&conn)
        }
        .ok_or_else(|| RvoipError::ConnectionNotFound(conn.clone()))?;
        let session_id = epoch.session_id.clone();
        let terminal_detail = format!("session rejected locally: {reason:?}");
        if let Some(route) = self
            .outbound_routes
            .get(&conn)
            .map(|entry| Arc::clone(entry.value()))
        {
            route.complete_activation_failure(SipActivationFailure::RouteEnded);
            begin_outbound_cleanup(
                self.self_weak.clone(),
                Arc::clone(&self.coordinator),
                Arc::clone(&route),
                self.lifecycle.clone(),
                self.out_tx.clone(),
                Some(AdapterEvent::Failed {
                    connection_id: conn,
                    detail: terminal_detail,
                }),
                "reject",
            );
            return route.wait_cleanup().await;
        }
        let (status, phrase, retry_after_secs) =
            reject_response(&reason, self.coordinator.server_overload_retry_after_secs());
        if !self.forget_epoch(&epoch) {
            return Err(RvoipError::ConnectionNotFound(conn));
        }
        // From here the route is retired: every exit, including cancellation
        // by the orchestrator's attempt timeout, must hand over the terminal.
        let terminal = RejectTerminalOwner::new(
            self,
            AdapterEvent::Failed {
                connection_id: conn,
                detail: terminal_detail,
            },
        );
        let lifecycle_handle = epoch
            .admitted_handle()
            .cloned()
            .ok_or(RvoipError::InvalidState(
                "SIP inbound route has no exact lifecycle authority",
            ))?;
        let mut rejection = crate::api::respond::RejectBuilder::new_captured(
            Arc::clone(&self.coordinator),
            session_id,
            Some(lifecycle_handle),
        )
        .with_status(status)
        .with_reason(phrase);
        if let Some(seconds) = retry_after_secs {
            rejection = rejection.with_retry_after(seconds);
        }
        let network_result = rejection.send().await.map_err(Self::map_session_err);
        terminal.deliver("reject").await;
        network_result
    }

    async fn end(&self, conn: ConnectionId, reason: EndReason) -> CoreResult<()> {
        let epoch = {
            let _mapping = self
                .mapping_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.route_epoch_for_connection_locked(&conn)
        }
        .ok_or_else(|| RvoipError::ConnectionNotFound(conn.clone()))?;
        if let Some(route) = self
            .outbound_routes
            .get(&conn)
            .map(|entry| Arc::clone(entry.value()))
        {
            route.complete_activation_failure(SipActivationFailure::RouteEnded);
            begin_outbound_cleanup(
                self.self_weak.clone(),
                Arc::clone(&self.coordinator),
                Arc::clone(&route),
                self.lifecycle.clone(),
                self.out_tx.clone(),
                Some(AdapterEvent::Ended {
                    connection_id: conn,
                    reason,
                }),
                "end",
            );
            return route.wait_cleanup().await;
        }
        let adapter = self.self_weak.upgrade().ok_or(RvoipError::InvalidState(
            "SIP adapter end owner is unavailable",
        ))?;
        let (reply, completion) = tokio::sync::oneshot::channel();
        // Register the retained driver before retiring the route, so a
        // draining adapter refuses the end with the route still mapped for
        // its drain.
        if !self.retained_tasks.spawn(async move {
            let result = adapter.finish_inbound_end(epoch, reason).await;
            let _ = reply.send(result);
        }) {
            return Err(RvoipError::InvalidState("SIP adapter is draining"));
        }
        completion.await.map_err(|_| {
            RvoipError::InvalidState("retained SIP inbound end stopped unexpectedly")
        })?
    }

    async fn hold(&self, conn: ConnectionId) -> CoreResult<()> {
        self.change_hold_direction(conn, true).await
    }

    async fn resume(&self, conn: ConnectionId) -> CoreResult<()> {
        self.change_hold_direction(conn, false).await
    }

    async fn transfer(&self, conn: ConnectionId, target: TransferTarget) -> CoreResult<()> {
        self.submit_transfer(conn, None, target).await
    }

    async fn transfer_with_attempt(
        &self,
        conn: ConnectionId,
        attempt_id: TransferAttemptId,
        target: TransferTarget,
    ) -> CoreResult<()> {
        self.submit_transfer(conn, Some(attempt_id), target).await
    }

    async fn streams(&self, conn: ConnectionId) -> CoreResult<Vec<Arc<dyn MediaStream>>> {
        // Streams are allocated locally in `build_connection`, so this lookup
        // never waits for coordinator media. Inbound binding starts in the
        // background; outbound binding starts only after durable activation.
        self.lookup_session(&conn)?;
        self.streams_cache
            .get(&conn)
            .map(|entry| vec![Arc::clone(entry.value()) as Arc<dyn MediaStream>])
            .ok_or_else(|| RvoipError::Adapter("SipAdapter media stream is unavailable".into()))
    }

    async fn send_message(&self, _conn: ConnectionId, _message: Message) -> CoreResult<()> {
        // SIP MESSAGE wiring lives in api::UnifiedCoordinator::send_message
        // (Step 8 hooks it up once the rvoip-core Message → SIP MESSAGE body
        //  shape is decided).
        Err(RvoipError::NotImplemented(
            "unsupported beta feature: rvoip-core Message to SIP MESSAGE bridging is post-beta for SipAdapter",
        ))
    }

    async fn send_data_message(&self, conn: ConnectionId, message: DataMessage) -> CoreResult<()> {
        let message = crate::sip_data_message::to_sip_data_message(&message).map_err(|error| {
            if error.is_unsupported() {
                RvoipError::NotImplemented(
                    "SIP MESSAGE supports reliable-ordered DataMessage delivery only",
                )
            } else {
                RvoipError::AdmissionRejected(
                    "SIP data message failed local header or body validation",
                )
            }
        })?;
        let epoch = self.data_message_route_epoch(&conn)?;
        let dialog_id = self.data_message_dialog_for_epoch(&epoch)?;
        self.coordinator
            .dialog_adapter()
            .send_data_message_on_dialog(&dialog_id, message)
            .await
            .map_err(|error| match error {
                crate::errors::SessionError::SessionNotFound(_)
                | crate::errors::SessionError::InvalidTransition(_) => {
                    RvoipError::InvalidState("SIP data message dialog is unavailable")
                }
                _ => RvoipError::Adapter(
                    "SIP data message dispatch failed (class=dialog-dispatch)".to_string(),
                ),
            })
    }

    async fn send_dtmf(
        &self,
        conn: ConnectionId,
        digits: &str,
        duration_ms: u32,
    ) -> CoreResult<()> {
        rvoip_media_core::relay::controller::dtmf_transmitter::validate_dtmf_sequence(
            digits,
            duration_ms,
            SIP_RFC4733_INTER_DIGIT_MS,
        )
        .map_err(|_| {
            RvoipError::AdmissionRejected(
                "SIP RFC 4733 sequence failed digit, duration, or schedule validation",
            )
        })?;
        let session_id = self.lookup_session_for_non_terminal_control(&conn)?;
        self.coordinator
            .send_dtmf_sequence(&session_id, digits, duration_ms, SIP_RFC4733_INTER_DIGIT_MS)
            .await
            .map_err(Self::map_session_err)
    }

    async fn set_inbound_audio_codecs(
        &self,
        conn: ConnectionId,
        codecs: Vec<String>,
    ) -> CoreResult<()> {
        if codecs.is_empty()
            || codecs.len() > 4
            || codecs.iter().enumerate().any(|(index, codec)| {
                !matches!(codec.as_str(), "PCMU" | "PCMA" | "opus" | "AMR-WB")
                    || (codec == "opus" && !cfg!(feature = "opus"))
                    || (codec == "AMR-WB" && !cfg!(feature = "amr-wb"))
                    || codecs[..index].contains(codec)
            })
        {
            return Err(RvoipError::UnsupportedCodec(
                "invalid inbound audio policy".into(),
            ));
        }
        let session_id = self.lookup_session(&conn)?;
        let epoch = self
            .existing_mapped_epoch(&session_id)
            .filter(|epoch| epoch.connection_id == conn)
            .ok_or_else(|| RvoipError::ConnectionNotFound(conn.clone()))?;
        let handle = match &epoch.owner {
            SipRouteEpochOwner::Admitted(handle) => handle.clone(),
            SipRouteEpochOwner::Prepared(_) => {
                return Err(RvoipError::InvalidState(
                    "audio policy requires an inbound session",
                ));
            }
        };
        let store = &self.coordinator.helpers.state_machine.store;
        let lane = store
            .state_machine_lane_exact(&handle)
            .ok_or_else(|| RvoipError::ConnectionNotFound(conn.clone()))?;
        let _lane = lane.lock_owned().await;
        {
            let _mapping = self
                .mapping_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !self.epoch_is_current_locked(&epoch) {
                return Err(RvoipError::ConnectionNotFound(conn));
            }
        }
        store
            .update_session_exact_now(&handle, |session| {
                if session.role != crate::state_table::Role::UAS
                    || session.sdp_negotiated
                    || session.local_sdp.is_some()
                    || session.call_state.is_final()
                    || matches!(
                        session.call_state,
                        CallState::Terminating | CallState::CancelPending | CallState::Cancelling
                    )
                    || session
                        .inbound_audio_codecs
                        .as_ref()
                        .is_some_and(|current| current != &codecs)
                {
                    return Err(RvoipError::InvalidState(
                        "inbound audio policy must precede SDP answer",
                    ));
                }
                session.inbound_audio_codecs = Some(codecs);
                Ok(())
            })
            .map_err(|_| RvoipError::InvalidState("inbound audio policy session changed"))?
    }

    async fn renegotiate_media(
        &self,
        conn: ConnectionId,
        capabilities: CapabilityDescriptor,
    ) -> CoreResult<NegotiatedCodecs> {
        if capabilities.audio_codecs.is_empty() {
            return Err(RvoipError::UnsupportedCodec(
                "SipAdapter::renegotiate_media: empty audio_codecs in new capabilities".into(),
            ));
        }
        let mut offered_codecs = Vec::with_capacity(capabilities.audio_codecs.len() + 1);
        for codec in &capabilities.audio_codecs {
            // A new SIP offer owns its dynamic payload assignments. Prefer
            // rvoip's canonical assignment for named codecs; retain an exact
            // negotiated PT only for codecs (such as AMR variants) that have
            // no single name-to-PT mapping.
            let payload_type = rvoip_core::bridge::codec_to_pt(&codec.name)
                .or(codec.payload_type)
                .ok_or_else(|| {
                    RvoipError::UnsupportedCodec(
                        "SipAdapter::renegotiate_media: codec has no SIP payload identity".into(),
                    )
                })?;
            if !offered_codecs.contains(&payload_type) {
                offered_codecs.push(payload_type);
            }
        }
        // Keep RFC 4733 available during an audio-only codec change. It is a
        // media event format, not an alternative primary audio codec.
        if !offered_codecs.contains(&101) {
            offered_codecs.push(101);
        }
        let epoch = {
            let _mapping = self
                .mapping_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.route_epoch_for_connection_locked(&conn)
        }
        .ok_or_else(|| RvoipError::ConnectionNotFound(conn.clone()))?;
        let handle = epoch
            .admitted_handle()
            .cloned()
            .ok_or(RvoipError::InvalidState(
                "SIP renegotiation requires an admitted route generation",
            ))?;
        let session_id = epoch.session_id.clone();
        let mut completions = self.coordinator.subscribe_renegotiation_completions();
        let sdp = self
            .coordinator
            .generate_reinvite_sdp_for_codecs_exact(&handle, &offered_codecs)
            .await
            .map_err(Self::map_session_err)?;
        crate::api::send::ReInviteBuilder::new_captured(
            Arc::clone(&self.coordinator),
            session_id.clone(),
            Some(handle.clone()),
        )
        .with_sdp(sdp)
        .send()
        .await
        .map_err(Self::map_session_err)?;

        let deadline = tokio::time::sleep(self.coordinator.reinvite_completion_timeout_duration());
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => {
                    return Err(RvoipError::AdmissionRejected(
                        "SIP re-INVITE timed out before a committed media result",
                    ));
                }
                result = completions.recv() => {
                    let completion = result.map_err(|_| RvoipError::AdmissionRejected(
                        "SIP re-INVITE completion observation was unavailable",
                    ))?;
                    if completion.handle != handle || completion.method != "INVITE" {
                        continue;
                    }
                    if completion.outcome
                        == crate::api::lifecycle::RenegotiationCompletionOutcome::Failed
                    {
                        return Err(RvoipError::AdmissionRejected(
                            "SIP re-INVITE was not committed by the peer",
                        ));
                    }
                    break;
                }
            }
        }

        let still_current = {
            let _mapping = self
                .mapping_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.epoch_is_current_locked(&epoch)
        };
        if !still_current {
            return Err(RvoipError::ConnectionNotFound(conn));
        }
        let (config, payload_type) = self
            .coordinator
            .negotiated_media_config_exact(&handle)
            .await
            .map_err(Self::map_session_err)?
            .ok_or(RvoipError::InvalidState(
                "SIP re-INVITE committed without negotiated audio media",
            ))?;
        let stream = self
            .streams_cache
            .get(&conn)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or(RvoipError::InvalidState(
                "SIP re-INVITE committed after its media stream disappeared",
            ))?;
        let chosen = stream
            .apply_negotiated_media(&config, payload_type)
            .map_err(|_| {
                RvoipError::UnsupportedCodec(
                    "SIP re-INVITE selected a codec unavailable to the media graph".into(),
                )
            })?;
        self.publish_committed_media(&epoch);
        Ok(NegotiatedCodecs {
            audio: Some(chosen),
            video: None,
        })
    }

    fn subscribe_events(&self) -> mpsc::Receiver<AdapterEvent> {
        self.try_subscribe_events()
            .expect("SipAdapter::subscribe_events already consumed")
    }

    fn subscribe_orchestrator_events(&self) -> mpsc::Receiver<OrchestratorAdapterEvent> {
        let events = self
            .try_subscribe_atomic_events()
            .expect("SipAdapter atomic event stream already consumed");
        self.events_feed_orchestrator.store(true, Ordering::Relaxed);
        events
    }

    fn capabilities(&self) -> CapabilityDescriptor {
        // Step-7 returns the empty descriptor. Real codec/feature discovery
        // happens by inspecting the negotiated session in step 8+.
        CapabilityDescriptor::default()
    }

    async fn verify_request_signature(
        &self,
        _conn: ConnectionId,
        _signature: SignatureHeaders,
    ) -> CoreResult<IdentityAssurance> {
        // Per INTERFACE_DESIGN §6: SIP/WebRTC interop adapters return
        // Anonymous unless the peer presents an HTTP-mediated AAuth/OAuth
        // surface. For v1 SIP we always return Anonymous.
        Ok(IdentityAssurance::Anonymous)
    }
}

/// Project one rvoip-sip quality sample onto the transport-neutral snapshot
/// the orchestrator aggregates. Full precision is kept (the event's legacy
/// integer fields are truncated), and the RTCP-derived values stay `None`
/// when the call has no peer report.
fn sip_quality_snapshot(
    quality: &crate::api::events::MediaQualityStats,
) -> rvoip_core::stream::QualitySnapshot {
    rvoip_core::stream::QualitySnapshot {
        jitter_ms: quality.jitter_ms,
        packet_loss_pct: quality.packet_loss_percent,
        mos: quality.mos,
        rtt_ms: quality.rtt_ms,
        remote_packet_loss_pct: quality.remote_packet_loss_percent,
        remote_jitter_ms: quality.remote_jitter_ms,
    }
}

/// Orchestrator-facing detail for a call rvoip-sip ended because its media
/// key agreement failed: a fixed prefix plus the bounded failure class.
fn media_security_failure_detail(failure: crate::api::events::MediaSecurityFailure) -> String {
    format!("media-security-failed: {failure}")
}

#[cfg(test)]
mod inbound_context_tests {
    use super::*;
    use crate::state_table::types::Role;
    use rvoip_core::identity::{AuthenticationMethod, IdentityAssurance};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct RecordingLifecycleSink {
        deliveries: AtomicUsize,
    }

    #[tokio::test]
    async fn resource_snapshot_reports_measured_zero_after_drain() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("resource-snapshot", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let before = adapter.resource_snapshot().await.unwrap().unwrap();
        assert_eq!(before.registered_connections, Some(0));
        assert_eq!(before.allocated_media_ports, Some(0));
        assert!(before.tasks.retained_workers.unwrap() > 0);
        assert_eq!(before.tasks.peer_workers, None);
        adapter.drain().await.expect("adapter drain");
        let after = adapter.resource_snapshot().await.unwrap().unwrap();
        assert_eq!(after.tasks.retained_workers, Some(0));
        assert_eq!(after.media_streams, Some(0));
        coordinator
            .shutdown_gracefully(Some(Duration::ZERO))
            .await
            .expect("shutdown");
    }

    #[test]
    fn sip_info_dtmf_parser_accepts_only_valid_dtmf_relay_payloads() {
        let raw = b"INFO sip:bob@example.test SIP/2.0\r\n\
Via: SIP/2.0/UDP 127.0.0.1:5060;branch=z9hG4bK-adapter-info\r\n\
From: <sip:alice@example.test>;tag=from\r\n\
To: <sip:bob@example.test>;tag=to\r\n\
Call-ID: adapter-info\r\n\
CSeq: 1 INFO\r\n\
Content-Type: application/dtmf-relay\r\n\
Content-Length: 24\r\n\r\n\
Signal=5\r\nDuration=160\r\n";
        let request = match rvoip_sip_core::parse_message(raw).expect("parse INFO") {
            rvoip_sip_core::Message::Request(request) => request,
            other => panic!("expected INFO request, got {other:?}"),
        };
        let incoming = crate::api::incoming::IncomingRequest::from_bus_request(
            SessionId::new(),
            "sip:alice@example.test".into(),
            "sip:bob@example.test".into(),
            rvoip_sip_core::Method::Info,
            Arc::new(request),
        );
        assert_eq!(parse_sip_info_dtmf(&incoming), Some(("5".into(), 160)));
    }

    #[tokio::test]
    async fn sip_adapter_claims_the_single_response_capable_control_stream() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("adapter-control", 35998))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");

        assert!(
            coordinator.events_with_control().await.is_err(),
            "SipAdapter did not claim the exact-response control stream"
        );

        adapter.drain().await.expect("adapter drain");
        coordinator
            .shutdown_gracefully(Some(Duration::ZERO))
            .await
            .expect("coordinator shutdown");
    }

    #[test]
    fn inbound_accept_failures_choose_protocol_specific_final_responses() {
        for error in [
            crate::errors::SessionError::SDPNegotiationFailed("malformed".into()),
            crate::errors::SessionError::InvalidInput("invalid".into()),
            crate::errors::SessionError::ProtocolError("unsupported".into()),
        ] {
            assert_eq!(
                failed_inbound_accept_response(&error),
                (488, "Not Acceptable Here")
            );
        }
        assert_eq!(
            failed_inbound_accept_response(&crate::errors::SessionError::MediaError(
                "internal".into()
            )),
            (500, "Server Internal Error")
        );
    }

    /// Send one out-of-dialog OPTIONS to `port` and return the response's
    /// status and `Retry-After` delay.
    async fn options_answer(port: u16, call_id: &str) -> (u16, Option<u32>) {
        use rvoip_sip_core::builder::SimpleRequestBuilder;
        use rvoip_sip_core::types::{ContentLength, HeaderName, TypedHeader};
        use rvoip_sip_core::{parse_message, Message as SipMessage, Method};

        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let source = socket.local_addr().unwrap();
        let target = format!("sip:edge@127.0.0.1:{port}");
        let request = SimpleRequestBuilder::new(Method::Options, &target)
            .unwrap()
            .from("Monitor", "sip:monitor@example.com", Some("monitor-tag"))
            .to("Edge", &target, None)
            .call_id(call_id)
            .cseq(1)
            .via(
                &source.to_string(),
                "UDP",
                Some(&format!("z9hG4bK-{call_id}")),
            )
            .max_forwards(70)
            .header(TypedHeader::ContentLength(ContentLength::new(0)))
            .build();
        socket
            .send_to(
                &SipMessage::Request(request).to_bytes(),
                ("127.0.0.1", port),
            )
            .await
            .unwrap();
        let mut buf = [0u8; 4096];
        let (len, _) = tokio::time::timeout(Duration::from_secs(2), socket.recv_from(&mut buf))
            .await
            .expect("OPTIONS response")
            .unwrap();
        let SipMessage::Response(response) = parse_message(&buf[..len]).unwrap() else {
            panic!("expected an OPTIONS response");
        };
        rvoip_sip_core::validation::validate_wire_response(&response).unwrap();
        assert!(response.header(&HeaderName::Allow).is_some());
        let retry_after = match response.header(&HeaderName::RetryAfter) {
            Some(TypedHeader::RetryAfter(retry_after)) => Some(retry_after.delay),
            _ => None,
        };
        (response.status_code(), retry_after)
    }

    /// Issue #207: an application policy decides 200 or 503 + Retry-After
    /// per inbound OPTIONS, and follows the application's own drain flag.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn inbound_options_follow_the_application_policy() {
        use crate::api::unified::{OptionsPolicy, OptionsReadiness};

        let draining = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&draining);
        let policy = OptionsPolicy::new(move |_, _| {
            if flag.load(Ordering::Acquire) {
                OptionsReadiness::unavailable(Duration::from_secs(30))
            } else {
                OptionsReadiness::Ready
            }
        });
        let (coordinator, port) = crate::test_ports::coordinator_on_free_udp_port(|port| {
            let mut config =
                ApiConfig::local("options-policy", port).with_options_policy(policy.clone());
            config.media_mode = crate::api::unified::MediaMode::SignalingOnly { sdp_rtp_port: 9 };
            config
        })
        .await;
        assert_eq!(options_answer(port, "options-policy-1").await, (200, None));
        draining.store(true, Ordering::Release);
        assert_eq!(
            options_answer(port, "options-policy-2").await,
            (503, Some(30))
        );
        draining.store(false, Ordering::Release);
        assert_eq!(options_answer(port, "options-policy-3").await, (200, None));
        let _ = coordinator.shutdown_gracefully(None).await;
    }

    /// Issue #207: the built-in rule answers 200 until the SIP adapter
    /// drains, then 503 with Retry-After. Without it, a drained adapter's
    /// coordinator still answers 200, as before.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn inbound_options_answer_503_once_the_adapter_drains_when_opted_in() {
        for opted_in in [true, false] {
            let (coordinator, port) = crate::test_ports::coordinator_on_free_udp_port(|port| {
                let mut config = ApiConfig::local("options-drain", port);
                if opted_in {
                    config = config
                        .with_options_unavailable_while_draining(Duration::from_millis(4_500));
                }
                config.media_mode =
                    crate::api::unified::MediaMode::SignalingOnly { sdp_rtp_port: 9 };
                config
            })
            .await;
            let adapter = SipAdapter::new(Arc::clone(&coordinator))
                .await
                .expect("adapter");
            assert_eq!(options_answer(port, "options-drain-1").await, (200, None));
            adapter.drain().await.expect("drain");
            let expected = if opted_in {
                (503, Some(5))
            } else {
                (200, None)
            };
            assert_eq!(options_answer(port, "options-drain-2").await, expected);
            let _ = coordinator.shutdown_gracefully(None).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn malformed_inbound_invite_accept_sends_488_before_exact_cleanup() {
        use rvoip_sip_core::{parse_message, Message as SipMessage};

        let (coordinator, port) = crate::test_ports::coordinator_on_free_udp_port(|port| {
            let mut config = ApiConfig::local("adapter-malformed-inbound", port);
            config.media_mode = crate::api::unified::MediaMode::SignalingOnly { sdp_rtp_port: 9 };
            config
        })
        .await;
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let mut events = adapter
            .try_subscribe_atomic_events()
            .expect("adapter events");
        let uac = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("UAC socket");
        let uac_addr = uac.local_addr().expect("UAC address");
        let destination = format!("127.0.0.1:{port}");
        let body = "this is not an SDP offer";
        let invite = format!(
            "INVITE sip:bridge@{destination} SIP/2.0\r\n\
             Via: SIP/2.0/UDP {uac_addr};branch=z9hG4bK-malformed-adapter;rport\r\n\
             From: <sip:caller@{uac_addr}>;tag=malformed-adapter\r\n\
             To: <sip:bridge@{destination}>\r\n\
             Call-ID: malformed-adapter@localhost\r\n\
             CSeq: 1 INVITE\r\n\
             Max-Forwards: 70\r\n\
             Contact: <sip:caller@{uac_addr}>\r\n\
             Content-Type: application/sdp\r\n\
             Content-Length: {}\r\n\r\n\
             {body}",
            body.len()
        );
        uac.send_to(invite.as_bytes(), &destination)
            .await
            .expect("send malformed INVITE");

        let connection = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match events.recv().await.expect("adapter event stream closed") {
                    OrchestratorAdapterEvent::Public(AdapterEvent::InboundConnection {
                        connection,
                    }) => break connection,
                    _ => continue,
                }
            }
        })
        .await
        .expect("malformed INVITE was not published for generic acceptance");
        let connection_id = connection.id.clone();

        let accept = tokio::time::timeout(
            Duration::from_secs(5),
            ConnectionAdapter::accept(adapter.as_ref(), connection_id.clone()),
        )
        .await
        .expect("malformed inbound accept exceeded its bounded failure path");
        assert!(
            accept.is_err(),
            "malformed SDP must fail generic acceptance"
        );

        let final_status = tokio::time::timeout(Duration::from_secs(5), async {
            let mut packet = [0_u8; 8_192];
            loop {
                let (bytes, _) = uac.recv_from(&mut packet).await.expect("SIP response");
                let Ok(SipMessage::Response(response)) = parse_message(&packet[..bytes]) else {
                    continue;
                };
                let status = response.status.as_u16();
                if status >= 200 {
                    break status;
                }
            }
        })
        .await
        .expect("malformed INVITE received only provisional responses or timed out");
        assert_eq!(final_status, 488);

        let cleaned = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if adapter.by_connection.is_empty()
                    && adapter.by_session.is_empty()
                    && adapter.streams_cache.is_empty()
                    && adapter.inbound_contexts.by_connection.is_empty()
                    && adapter.authenticated_inbound_sessions.is_empty()
                    && coordinator.list_sessions().await.is_empty()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        if cleaned.is_err() {
            panic!(
                "malformed inbound INVITE retained exact ownership: by_connection={}, by_session={}, streams={}, contexts={}, authenticated={}, sessions={:?}",
                adapter.by_connection.len(),
                adapter.by_session.len(),
                adapter.streams_cache.len(),
                adapter.inbound_contexts.by_connection.len(),
                adapter.authenticated_inbound_sessions.len(),
                coordinator.list_sessions().await,
            );
        }

        adapter.shutdown().await.expect("adapter shutdown");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rejected_inbound_burst_does_not_stall_unrelated_terminal_translation() {
        const REJECTED: usize = 16;
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("rejection-burst", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let mut events = adapter.try_subscribe_atomic_events().expect("events");
        let mut rejected = Vec::with_capacity(REJECTED);
        for _ in 0..REJECTED {
            let session = SessionId::new();
            let handle = admit_test_session(&coordinator, &session).await;
            rejected.push((session, handle));
        }
        let other = SessionId::new();
        let other_handle = admit_test_session(&coordinator, &other).await;
        let other_epoch = adapter
            .ensure_mapped_epoch(other.clone())
            .expect("other epoch");
        let gate = InboundRejectionTestGate::install(&adapter);

        // None of these calls has an INVITE observation, so each must fail
        // closed with a 503. Hold every rejection inside its exact teardown.
        for (session, handle) in &rejected {
            coordinator
                .publish_app_event_exact_for_test(
                    handle,
                    ApiEvent::IncomingCall {
                        call_id: session.clone(),
                        from: "sip:a@example.test".into(),
                        to: "sip:b@example.test".into(),
                        sdp: None,
                    },
                )
                .expect("incoming publication");
        }
        let all_entered = tokio::time::timeout(
            Duration::from_secs(2),
            gate.entered.acquire_many(REJECTED as u32),
        )
        .await
        .map(|permits| permits.expect("test gate open").forget())
        .is_ok();
        // An unrelated terminal must still cross the real translator.
        coordinator
            .publish_app_event_exact_for_test(
                &other_handle,
                ApiEvent::CallEnded {
                    call_id: other.clone(),
                    reason: "peer BYE".into(),
                },
            )
            .expect("terminal publication");
        let ended = tokio::time::timeout(Duration::from_millis(250), async {
            loop {
                match events.recv().await {
                    Some(OrchestratorAdapterEvent::Public(AdapterEvent::Ended {
                        connection_id,
                        ..
                    })) if connection_id == other_epoch.connection_id => break true,
                    Some(_) => continue,
                    None => break false,
                }
            }
        })
        .await
        .unwrap_or(false);
        gate.release.add_permits(REJECTED);
        assert!(
            all_entered,
            "inbound rejections ran one at a time on the event translator"
        );
        assert!(
            ended,
            "rejected inbound calls blocked an unrelated terminal event"
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            while !adapter.inbound_rejections.is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("retained rejections completed");
        assert_eq!(
            adapter.inbound_rejection_slots.available_permits(),
            SIP_INBOUND_REJECTION_CONCURRENCY
        );
        retire_test_session_if_current(&coordinator, &other_handle).await;
    }

    #[tokio::test]
    async fn configured_event_capacity_covers_answer_reservations_and_inbound_handoffs() {
        assert_eq!(
            SipInboundLimits::for_call_capacity(None),
            SipInboundLimits {
                event_capacity: SIP_ADAPTER_EVENT_CAPACITY,
                pending_context_capacity: MAX_PENDING_SIP_INBOUND_CONTEXTS,
            }
        );
        assert_eq!(
            SipInboundLimits::for_call_capacity(Some(1)),
            SipInboundLimits::for_call_capacity(None)
        );
        let limits = SipInboundLimits::for_call_capacity(Some(2_000));
        assert_eq!(
            limits.pending_context_capacity,
            MAX_PENDING_SIP_INBOUND_CONTEXTS
        );
        // Every call can hold a reserved Connected slot while one more event
        // per call is queued, and the reservations still deliver in order.
        let (sender, mut receiver) = mpsc::channel(limits.event_capacity);
        let reserved: Vec<_> = (0..2_000)
            .map(|_| sender.try_reserve().expect("answer reservation"))
            .collect();
        for n in 0..2_000 {
            sender.try_send(n).expect("queued event");
        }
        assert!(sender.try_reserve().is_err());
        for (n, permit) in reserved.into_iter().enumerate() {
            assert_eq!(receiver.recv().await, Some(n));
            permit.send(n + 2_000);
        }
        for n in 2_000..4_000 {
            assert_eq!(receiver.recv().await, Some(n));
        }
        assert_eq!(sender.capacity(), limits.event_capacity);

        let mut config =
            ApiConfig::local("adapter-capacity", 0).with_sip_adapter_call_capacity(2_000);
        config.media_mode = crate::api::unified::MediaMode::SignalingOnly { sdp_rtp_port: 9 };
        let coordinator = UnifiedCoordinator::new(config).await.expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        assert_eq!(adapter.out_tx.max_capacity(), 4_000);
        assert_eq!(
            adapter.inbound_contexts.max_pending,
            MAX_PENDING_SIP_INBOUND_CONTEXTS
        );
        adapter.shutdown().await.expect("adapter shutdown");
    }

    #[test]
    fn sip_adapter_call_capacity_is_validated() {
        let config = |calls| {
            ApiConfig::local("adapter-capacity-validation", 0).with_sip_adapter_call_capacity(calls)
        };
        assert!(config(0).validate().is_err());
        assert!(config(1).validate().is_ok());
        assert!(config(ApiConfig::MAX_SIP_ADAPTER_CALL_CAPACITY)
            .validate()
            .is_ok());
        assert!(config(ApiConfig::MAX_SIP_ADAPTER_CALL_CAPACITY + 1)
            .validate()
            .is_err());
        assert_eq!(ApiConfig::default().sip_adapter_call_capacity, None);
    }

    #[tokio::test]
    async fn delayed_inbound_rejection_cannot_retire_reused_session() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("rejection-exact-owner", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let mut events = adapter.try_subscribe_atomic_events().expect("events");
        let session = SessionId::new();
        let old_handle = admit_test_session(&coordinator, &session).await;
        let old_epoch = adapter
            .ensure_mapped_epoch(session.clone())
            .expect("old epoch");
        let gate = InboundRejectionTestGate::install(&adapter);
        adapter
            .schedule_failed_inbound(&session, Some(&old_epoch), 503, "test rejection")
            .await;
        tokio::time::timeout(Duration::from_secs(2), gate.entered.acquire())
            .await
            .expect("rejection entered")
            .expect("test gate open")
            .forget();
        // A duplicate stays owned by the first retained rejection.
        adapter
            .schedule_failed_inbound(&session, Some(&old_epoch), 503, "duplicate")
            .await;
        assert_eq!(adapter.inbound_rejections.len(), 1);
        assert_eq!(
            adapter.inbound_rejection_slots.available_permits(),
            SIP_INBOUND_REJECTION_CONCURRENCY - 1
        );
        retire_test_session(&coordinator, &old_handle).await;
        adapter.forget_epoch(&old_epoch);
        elapse_test_reuse_horizon(&coordinator, &session);
        let new_handle = admit_test_session(&coordinator, &session).await;
        let new_epoch = adapter
            .ensure_mapped_epoch(session.clone())
            .expect("new epoch");
        adapter
            .translate_api_event(ApiEvent::CallAnswered {
                call_id: session.clone(),
                sdp: None,
            })
            .await;
        gate.release.add_permits(1);
        tokio::time::timeout(Duration::from_secs(3), async {
            while !adapter.inbound_rejections.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("retained rejection completed");
        assert_eq!(
            adapter.current_session_handle(&session),
            Some(new_handle.clone())
        );
        assert!(adapter.is_connection_live(&new_epoch.connection_id));
        assert_eq!(
            adapter.inbound_rejection_slots.available_permits(),
            SIP_INBOUND_REJECTION_CONCURRENCY
        );
        assert!(matches!(
            events.try_recv(),
            Ok(OrchestratorAdapterEvent::Public(AdapterEvent::Connected { connection_id }))
                if connection_id == new_epoch.connection_id
        ));
        retire_test_session(&coordinator, &new_handle).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn saturated_inbound_rejections_backpressure_the_caller() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("rejection-saturated", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let session = SessionId::new();
        let handle = admit_test_session(&coordinator, &session).await;
        let epoch = adapter.ensure_mapped_epoch(session.clone()).expect("epoch");
        let occupied = Arc::clone(&adapter.inbound_rejection_slots)
            .try_acquire_many_owned(SIP_INBOUND_REJECTION_CONCURRENCY as u32)
            .expect("occupy every rejection slot");
        let gate = InboundRejectionTestGate::install(&adapter);
        let rejecting = {
            let adapter = Arc::clone(&adapter);
            tokio::spawn(async move {
                adapter
                    .schedule_failed_inbound(&session, Some(&epoch), 503, "saturated")
                    .await;
            })
        };
        tokio::time::timeout(Duration::from_secs(2), gate.entered.acquire())
            .await
            .expect("inline rejection entered")
            .expect("test gate open")
            .forget();
        // With no free slot the caller runs the rejection itself and keeps
        // exact ownership until it finishes.
        assert!(!rejecting.is_finished());
        assert!(adapter.inbound_rejections.contains_key(&handle));
        gate.release.add_permits(1);
        tokio::time::timeout(Duration::from_secs(10), rejecting)
            .await
            .expect("inline rejection completed")
            .expect("rejecting task");
        assert!(adapter.inbound_rejections.is_empty());
        drop(occupied);
        assert_eq!(
            adapter.inbound_rejection_slots.available_permits(),
            SIP_INBOUND_REJECTION_CONCURRENCY
        );
        retire_test_session_if_current(&coordinator, &handle).await;
    }

    /// One inbound INVITE with an SDP offer, sent over raw UDP to a
    /// signaling-only coordinator and published for generic acceptance.
    struct InboundTestCall {
        coordinator: Arc<UnifiedCoordinator>,
        adapter: Arc<SipAdapter>,
        events: mpsc::Receiver<OrchestratorAdapterEvent>,
        uac: tokio::net::UdpSocket,
        uac_addr: std::net::SocketAddr,
        destination: String,
        connection_id: ConnectionId,
    }

    const INBOUND_TEST_CALL_ID: &str = "inbound-handoff@localhost";

    impl InboundTestCall {
        async fn start(name: &str) -> Self {
            Self::start_with(name, |config| config).await
        }

        async fn start_with(name: &str, configure: impl Fn(ApiConfig) -> ApiConfig) -> Self {
            let (coordinator, port) = crate::test_ports::coordinator_on_free_udp_port(|port| {
                let mut config = configure(ApiConfig::local(name, port));
                config.media_mode =
                    crate::api::unified::MediaMode::SignalingOnly { sdp_rtp_port: 9 };
                config
            })
            .await;
            let adapter = SipAdapter::new(Arc::clone(&coordinator))
                .await
                .expect("adapter");
            let mut events = adapter
                .try_subscribe_atomic_events()
                .expect("adapter events");
            let uac = tokio::net::UdpSocket::bind("127.0.0.1:0")
                .await
                .expect("UAC socket");
            let uac_addr = uac.local_addr().expect("UAC address");
            let destination = format!("127.0.0.1:{port}");
            let body = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=handoff\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 9 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n";
            let invite = format!(
                "INVITE sip:bridge@{destination} SIP/2.0\r\n\
                 Via: SIP/2.0/UDP {uac_addr};branch=z9hG4bK-handoff-invite;rport\r\n\
                 From: <sip:caller@{uac_addr}>;tag=handoff-caller\r\n\
                 To: <sip:bridge@{destination}>\r\n\
                 Call-ID: {INBOUND_TEST_CALL_ID}\r\n\
                 CSeq: 1 INVITE\r\n\
                 Max-Forwards: 70\r\n\
                 Contact: <sip:caller@{uac_addr}>\r\n\
                 Content-Type: application/sdp\r\n\
                 Content-Length: {}\r\n\r\n\
                 {body}",
                body.len()
            );
            uac.send_to(invite.as_bytes(), &destination)
                .await
                .expect("send INVITE");
            let connection_id = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let OrchestratorAdapterEvent::Public(AdapterEvent::InboundConnection {
                        connection,
                    }) = events.recv().await.expect("adapter event stream closed")
                    {
                        break connection.id.clone();
                    }
                }
            })
            .await
            .expect("INVITE was not published for generic acceptance");
            Self {
                coordinator,
                adapter,
                events,
                uac,
                uac_addr,
                destination,
                connection_id,
            }
        }

        /// Occupy every adapter event slot that is not already reserved.
        fn fill_adapter_events(&self) {
            while self.adapter.out_tx.capacity() > 0 {
                self.adapter
                    .out_tx
                    .try_send(OrchestratorAdapterEvent::Public(AdapterEvent::Native {
                        kind: "backpressure-test-filler",
                        detail: String::new(),
                    }))
                    .expect("fill adapter event queue");
            }
        }

        /// The next final response the UAC receives, with its wire text.
        async fn final_response(&self) -> (u16, String) {
            use rvoip_sip_core::{parse_message, Message as SipMessage};

            tokio::time::timeout(Duration::from_secs(5), async {
                let mut packet = [0_u8; 8_192];
                loop {
                    let (bytes, _) = self.uac.recv_from(&mut packet).await.expect("SIP response");
                    let Ok(SipMessage::Response(response)) = parse_message(&packet[..bytes]) else {
                        continue;
                    };
                    let status = response.status.as_u16();
                    if status >= 200 {
                        break (
                            status,
                            String::from_utf8_lossy(&packet[..bytes]).into_owned(),
                        );
                    }
                }
            })
            .await
            .expect("UAC received only provisional responses or timed out")
        }

        async fn send_request(&self, method: &str, sequence: u32, to: &str) {
            let (destination, uac_addr) = (&self.destination, self.uac_addr);
            let request = format!(
                "{method} sip:bridge@{destination} SIP/2.0\r\n\
                 Via: SIP/2.0/UDP {uac_addr};branch=z9hG4bK-handoff-{method}-{sequence};rport\r\n\
                 From: <sip:caller@{uac_addr}>;tag=handoff-caller\r\n\
                 {to}\r\n\
                 Call-ID: {INBOUND_TEST_CALL_ID}\r\n\
                 CSeq: {sequence} {method}\r\n\
                 Max-Forwards: 70\r\n\
                 Content-Length: 0\r\n\r\n"
            );
            self.uac
                .send_to(request.as_bytes(), destination)
                .await
                .expect("send in-dialog request");
        }

        async fn wait_released(&mut self) {
            let released = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    while self.events.try_recv().is_ok() {}
                    if self.adapter.by_connection.is_empty()
                        && self.adapter.by_session.is_empty()
                        && self.adapter.streams_cache.is_empty()
                        && self.coordinator.list_sessions().await.is_empty()
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            if released.is_err() {
                panic!(
                    "inbound call retained exact ownership: by_connection={}, by_session={}, streams={}, sessions={:?}",
                    self.adapter.by_connection.len(),
                    self.adapter.by_session.len(),
                    self.adapter.streams_cache.len(),
                    self.coordinator.list_sessions().await,
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn backpressured_inbound_accept_sends_503_before_answer_and_releases_resources() {
        let mut call = InboundTestCall::start("adapter-backpressured-accept").await;
        // A full handoff queue must reject the call before it is answered,
        // not answer it and then lose its Connected event.
        call.fill_adapter_events();
        let adapter = Arc::clone(&call.adapter);
        let connection_id = call.connection_id.clone();
        let accepting = tokio::spawn(async move {
            ConnectionAdapter::accept(adapter.as_ref(), connection_id).await
        });
        let (status, _) = call.final_response().await;
        assert_eq!(
            status, 503,
            "a backpressured accept must not answer the call"
        );
        let accept = tokio::time::timeout(Duration::from_secs(5), accepting)
            .await
            .expect("backpressured accept exceeded its bounded failure path")
            .expect("accept task");
        assert!(
            matches!(accept, Err(RvoipError::AdmissionRejected(_))),
            "unexpected accept result: {accept:?}"
        );
        call.wait_released().await;
        call.adapter.shutdown().await.expect("adapter shutdown");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn inbound_accept_reserved_connected_survives_queue_fill_before_ack() {
        reserved_inbound_handoff_then_hangup("adapter-reserved-handoff", ReservedHangup::Remote)
            .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn inbound_accept_reserved_connected_crossed_bye_reclaims_exact_call() {
        reserved_inbound_handoff_then_hangup(
            "adapter-reserved-crossed-bye",
            ReservedHangup::CrossedLocal,
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn inbound_end_succeeds_when_crossed_peer_bye_releases_first() {
        reserved_inbound_handoff_then_hangup(
            "adapter-crossed-bye-peer-first",
            ReservedHangup::CrossedLocalPeerReleasesFirst,
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn inbound_end_cancellation_preserves_terminal_handoff() {
        reserved_inbound_handoff_then_hangup(
            "adapter-end-waiter-cancelled",
            ReservedHangup::CancelledLocal,
        )
        .await;
    }

    #[tokio::test]
    async fn inbound_end_closed_owner_keeps_exact_route_for_drain() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("end-owner-closed", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let session_id = SessionId::new();
        let handle = admit_test_session(&coordinator, &session_id).await;
        let epoch = adapter
            .ensure_mapped_epoch(session_id)
            .expect("exact inbound route");
        adapter.retained_tasks.close();
        assert!(
            ConnectionAdapter::end(
                adapter.as_ref(),
                epoch.connection_id.clone(),
                EndReason::Normal
            )
            .await
            .is_err(),
            "a closed retained owner must refuse the end before retiring the route"
        );
        assert!(adapter.by_connection.contains_key(&epoch.connection_id));
        assert!(coordinator.get_state_exact(&handle).await.is_ok());
        retire_test_session(&coordinator, &handle).await;
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    /// How the reserved-handoff test ends its established call.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ReservedHangup {
        /// The peer sends BYE.
        Remote,
        /// A local `end` whose BYE the peer's own BYE crosses.
        CrossedLocal,
        /// As `CrossedLocal`, but the peer's BYE releases the call before
        /// the local BYE is answered, so that release removes the local
        /// BYE's receipt while its confirmation is still outstanding.
        CrossedLocalPeerReleasesFirst,
        /// A local `end` whose caller is cancelled once its BYE is sent.
        CancelledLocal,
    }

    async fn reserved_inbound_handoff_then_hangup(name: &str, hangup: ReservedHangup) {
        let mut call = InboundTestCall::start(name).await;
        let adapter = Arc::clone(&call.adapter);
        let connection_id = call.connection_id.clone();
        let mut accepting = tokio::spawn(async move {
            ConnectionAdapter::accept(adapter.as_ref(), connection_id).await
        });
        let (status, answer) = call.final_response().await;
        assert_eq!(status, 200);
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut accepting)
                .await
                .is_err(),
            "200 OK alone must not complete inbound establishment"
        );
        let to = answer
            .lines()
            .find(|line| line.to_ascii_lowercase().starts_with("to:"))
            .expect("answer To header")
            .trim_end_matches('\r')
            .to_owned();
        // The answer proves accept already holds its Connected slot. Fill the
        // rest of the queue while the ACK is withheld, then establish.
        call.fill_adapter_events();
        call.send_request("ACK", 1, &to).await;
        tokio::time::timeout(Duration::from_secs(5), accepting)
            .await
            .expect("accept must not wait for consumer capacity")
            .expect("accept task")
            .expect("accept succeeds");
        let mut connected = 0;
        while let Ok(event) = call.events.try_recv() {
            if let OrchestratorAdapterEvent::Public(AdapterEvent::Connected { connection_id }) =
                event
            {
                assert_eq!(connection_id, call.connection_id);
                connected += 1;
            }
        }
        assert_eq!(connected, 1, "exactly one establishment handoff");

        let ending = if hangup != ReservedHangup::Remote {
            let session_id = call
                .adapter
                .lookup_session(&call.connection_id)
                .expect("exact session before hangup");
            let lifetime = call
                .coordinator
                .helpers
                .state_machine
                .store
                .lifecycle_handle(&session_id)
                .expect("exact lifetime before hangup");
            let adapter = Arc::clone(&call.adapter);
            let connection_id = call.connection_id.clone();
            let ending = tokio::spawn(async move {
                ConnectionAdapter::end(adapter.as_ref(), connection_id, EndReason::Normal).await
            });
            let local_bye = tokio::time::timeout(Duration::from_secs(5), async {
                let mut packet = [0_u8; 8_192];
                loop {
                    let (bytes, _) = call.uac.recv_from(&mut packet).await.expect("local BYE");
                    let wire = String::from_utf8_lossy(&packet[..bytes]).into_owned();
                    if wire.starts_with("BYE ") {
                        break wire;
                    }
                }
            })
            .await
            .expect("server dispatched BYE");
            tokio::time::timeout(Duration::from_secs(5), async {
                while call
                    .coordinator
                    .get_state(&session_id)
                    .await
                    .expect("state before peer BYE")
                    != CallState::Terminating
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("local hangup committed Terminating");
            let ending = if hangup == ReservedHangup::CancelledLocal {
                // The end caller goes away while its BYE is on the wire; the
                // retained driver still owns the confirmation and terminal.
                assert!(
                    !ending.is_finished(),
                    "end must await the exact BYE confirmation"
                );
                ending.abort();
                assert!(ending.await.expect_err("aborted end caller").is_cancelled());
                None
            } else {
                // Cross the in-flight local BYE with the peer's own BYE, then
                // confirm the local one.
                call.send_request("BYE", 2, &to).await;
                if hangup == ReservedHangup::CrossedLocalPeerReleasesFirst {
                    let store = &call.coordinator.helpers.state_machine.store;
                    tokio::time::timeout(Duration::from_secs(5), async {
                        while store.get_session_retained_snapshot_exact(&lifetime).is_ok() {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    })
                    .await
                    .expect("the peer BYE released the call");
                }
                Some(ending)
            };
            let headers = local_bye
                .lines()
                .filter(|line| {
                    let name = line.split(':').next().unwrap_or("").to_ascii_lowercase();
                    matches!(name.as_str(), "via" | "from" | "to" | "call-id" | "cseq")
                })
                .map(|line| line.trim_end_matches('\r'))
                .collect::<Vec<_>>()
                .join("\r\n");
            let ok = format!("SIP/2.0 200 OK\r\n{headers}\r\nContent-Length: 0\r\n\r\n");
            call.uac
                .send_to(ok.as_bytes(), &call.destination)
                .await
                .expect("confirm local BYE");
            ending
        } else {
            call.send_request("BYE", 2, &to).await;
            None
        };
        if hangup == ReservedHangup::CancelledLocal {
            let handoff = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    match call.events.recv().await {
                        Some(OrchestratorAdapterEvent::Public(AdapterEvent::Ended {
                            connection_id,
                            ..
                        })) if connection_id == call.connection_id => break,
                        Some(_) => {}
                        None => panic!("adapter event stream closed"),
                    }
                }
            })
            .await;
            assert!(
                handoff.is_ok(),
                "the terminal handoff must survive cancellation of the end caller"
            );
        }
        call.wait_released().await;
        if let Some(ending) = ending {
            tokio::time::timeout(Duration::from_secs(5), ending)
                .await
                .expect("crossed hangup completion")
                .expect("hangup task")
                .expect("confirmed hangup succeeds");
        }
        call.adapter.shutdown().await.expect("adapter shutdown");
    }

    #[async_trait::async_trait]
    impl AdapterLifecycleSink for RecordingLifecycleSink {
        async fn deliver_terminal(&self, _event: AdapterEvent) {
            self.deliveries.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct BlockingTerminalAppHandler {
        entered: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl rvoip_infra_common::events::coordinator::CrossCrateEventHandler
        for BlockingTerminalAppHandler
    {
        async fn handle(
            &self,
            event: Arc<dyn rvoip_infra_common::events::cross_crate::CrossCrateEvent>,
        ) -> anyhow::Result<()> {
            let terminal = event
                .as_any()
                .downcast_ref::<crate::adapters::SessionApiCrossCrateEvent>()
                .is_some_and(|event| {
                    matches!(&event.event, crate::api::events::Event::CallEnded { .. })
                });
            if terminal {
                self.entered.store(true, Ordering::Release);
                std::future::pending::<()>().await;
            }
            Ok(())
        }
    }

    fn principal(tenant: &str) -> AuthenticatedPrincipal {
        AuthenticatedPrincipal {
            subject: "sip-peer".to_string(),
            tenant: Some(tenant.to_string()),
            scopes: vec!["call:attach".to_string()],
            issuer: Some("sip-listener-test".to_string()),
            expires_at: None,
            method: AuthenticationMethod::Bearer,
            assurance: IdentityAssurance::Anonymous,
            trusted_network: None,
        }
    }

    fn request(route: &str, correlation_values: &[&str]) -> Arc<rvoip_sip_core::Request> {
        let mut headers = String::from(
            "Via: SIP/2.0/UDP 127.0.0.1:5060;branch=z9hG4bK-test\r\n\
             From: <sip:caller@example.test>;tag=from-tag\r\n\
             To: <sip:bridge@example.test>\r\n\
             Call-ID: inbound-context@example.test\r\n\
             CSeq: 1 INVITE\r\n\
             Max-Forwards: 70\r\n",
        );
        for value in correlation_values {
            headers.push_str(&format!("X-Correlation-Id: {value}\r\n"));
        }
        headers.push_str("X-Unlisted: must-not-escape\r\nContent-Length: 0\r\n\r\n");
        let wire = format!("INVITE sip:{route}@example.test SIP/2.0\r\n{headers}");
        match rvoip_sip_core::parse_message(wire.as_bytes()).expect("parse INVITE") {
            rvoip_sip_core::Message::Request(request) => Arc::new(request),
            _ => panic!("expected request"),
        }
    }

    /// An INVITE carrying a carrier-asserted identity.
    fn request_with_private_identity(route: &str, asserted: &str) -> Arc<rvoip_sip_core::Request> {
        let wire = format!(
            "INVITE sip:{route}@example.test SIP/2.0\r\n\
             Via: SIP/2.0/UDP 127.0.0.1:5060;branch=z9hG4bK-test\r\n\
             From: <sip:spoofed@example.test>;tag=from-tag\r\n\
             To: <sip:bridge@example.test>\r\n\
             Call-ID: pai-context@example.test\r\n\
             CSeq: 1 INVITE\r\n\
             Max-Forwards: 70\r\n\
             P-Asserted-Identity: {asserted}\r\n\
             P-Charging-Vector: icid-value=carrier-secret;orig-ioi=carrier.example\r\n\
             P-Unlisted-Private: must-not-escape\r\n\
             Content-Length: 0\r\n\r\n"
        );
        match rvoip_sip_core::parse_message(wire.as_bytes()).expect("parse INVITE") {
            rvoip_sip_core::Message::Request(request) => Arc::new(request),
            _ => panic!("expected request"),
        }
    }

    fn principal_from(issuer: &str) -> AuthenticatedPrincipal {
        AuthenticatedPrincipal {
            subject: "trunk-a".into(),
            tenant: Some("tenant".into()),
            scopes: vec!["call:attach".into()],
            issuer: Some(issuer.to_owned()),
            expires_at: None,
            method: rvoip_core_traits::identity::AuthenticationMethod::ApiKey,
            assurance: rvoip_core_traits::identity::IdentityAssurance::Anonymous,
            trusted_network: None,
        }
    }

    /// A carrier's assertion of who is calling is only meaningful inside a
    /// trust domain (RFC 3325). From an untrusted peer it is an unverified
    /// header that *looks* authoritative, which is worse than not having it.
    #[test]
    fn asserted_identity_and_allowlisted_private_headers_require_a_trusted_trunk() {
        let policy = SipInboundContextPolicy::new(Vec::<String>::new())
            .expect("policy")
            .with_trusted_private_headers(["P-Charging-Vector"])
            .expect("trusted private policy");
        let asserted = "<sip:+14085551212@carrier.example>";

        let trusted = policy
            .capture(&InboundInviteObservation {
                session_id: SessionId::new(),
                observed_peer_address: None,
                request: Some(request_with_private_identity("bridge", asserted)),
                principal: Some(principal_from(TRUSTED_TRUNK_ISSUER)),
            })
            .expect("capture")
            .expect("context");
        // The parser re-serializes the URI canonically, percent-encoding
        // `+` in the userinfo per RFC 3261. Assert on the identity it
        // carries rather than on one particular spelling of it.
        let identity = trusted
            .asserted_identity
            .as_ref()
            .expect("a trusted trunk's assertion is surfaced");
        assert_eq!(
            identity.provenance(),
            TrustedSignalingProvenance::SipTrustedTrunk
        );
        let surfaced = identity.expose_value();
        assert!(
            surfaced.contains("14085551212") && surfaced.contains("carrier.example"),
            "trusted asserted identity did not match the expected test fixture"
        );
        assert!(
            trusted
                .metadata
                .iter()
                .all(|(name, _)| name != "rvoip.asserted-identity"),
            "asserted identity must not masquerade as generic metadata"
        );
        let trusted_headers = trusted
            .trusted_signaling
            .as_ref()
            .expect("allowlisted trusted header");
        assert_eq!(
            trusted_headers.provenance(),
            TrustedSignalingProvenance::SipTrustedTrunk
        );
        assert_eq!(
            trusted_headers.fields().values("p-charging-vector").count(),
            1
        );
        assert_eq!(
            trusted_headers
                .fields()
                .values("p-unlisted-private")
                .count(),
            0,
            "unlisted private headers stay hidden"
        );

        let untrusted = policy
            .capture(&InboundInviteObservation {
                session_id: SessionId::new(),
                observed_peer_address: None,
                request: Some(request_with_private_identity("bridge", asserted)),
                principal: Some(principal_from("some-other-issuer")),
            })
            .expect("capture")
            .expect("context");
        assert_eq!(
            untrusted.asserted_identity, None,
            "an unverified peer's assertion must not be presented as identity"
        );
        assert!(untrusted.trusted_signaling.is_none());
    }

    #[test]
    fn observed_caller_number_requires_a_trusted_trunk_and_an_e164_user() {
        let policy = SipInboundContextPolicy::new(Vec::<String>::new()).expect("policy");
        let capture = |issuer: &str, asserted: &str| {
            policy
                .capture(&InboundInviteObservation {
                    session_id: SessionId::new(),
                    observed_peer_address: Some("192.0.2.7".parse().unwrap()),
                    request: Some(request_with_private_identity("bridge", asserted)),
                    principal: Some(principal_from(issuer)),
                })
                .expect("capture")
                .expect("context")
        };

        let trusted = capture(TRUSTED_TRUNK_ISSUER, "<sip:+14085551212@carrier.example>");
        let caller = trusted.observed_caller_number.expect("asserted caller");
        assert_eq!(caller.number(), "+14085551212");
        assert_eq!(
            caller.source(),
            ObservedCallerSource::TrustedAssertedIdentity
        );
        assert_eq!(
            trusted.observed_peer_address,
            Some("192.0.2.7".parse().unwrap())
        );

        // The fixture's From user (`spoofed`) is not E.164, and a non-E.164
        // assertion is not normalized, so nothing is observed.
        let national = capture(TRUSTED_TRUNK_ISSUER, "<sip:4085551212@carrier.example>");
        assert!(national.observed_caller_number.is_none());

        let untrusted = capture("some-other-issuer", "<sip:+14085551212@carrier.example>");
        assert!(untrusted.observed_caller_number.is_none());
        assert_eq!(
            untrusted.observed_peer_address,
            Some("192.0.2.7".parse().unwrap()),
            "the transport-observed address is a fact for every principal"
        );
    }

    #[test]
    fn observed_e164_user_rejects_non_e164_forms() {
        for (user, expected) in [
            (Some("+14085551212"), Some("+14085551212")),
            (Some("%2B14085551212"), Some("+14085551212")),
            (Some("%2b14085551212"), Some("+14085551212")),
            (Some("14085551212"), None),
            (Some("+04085551212"), None),
            (Some("+140855"), None),
            (Some("+1408555121212345"), None),
            (Some("+1408555;cpc=x"), None),
            (None, None),
        ] {
            assert_eq!(observed_e164_user(user).as_deref(), expected, "{user:?}");
        }
    }

    fn observation(
        session_id: SessionId,
        route: &str,
        correlation_values: &[&str],
        principal: Option<AuthenticatedPrincipal>,
    ) -> InboundInviteObservation {
        InboundInviteObservation {
            session_id,
            observed_peer_address: None,
            request: Some(request(route, correlation_values)),
            principal,
        }
    }

    fn inbound_connection(connection_id: ConnectionId) -> Connection {
        Connection {
            id: connection_id,
            session_id: CoreSessionId::new(),
            participant_id: ParticipantId::new(),
            transport: Transport::Sip,
            direction: Direction::Inbound,
            state: ConnectionState::Connecting,
            capabilities: CapabilityDescriptor::default(),
            negotiated_codecs: NegotiatedCodecs::default(),
            streams: Vec::new(),
            messaging_enabled: false,
            transport_handle: TransportHandle(Arc::new(())),
            opened_at: Utc::now(),
            closed_at: None,
        }
    }

    async fn admit_test_session(
        coordinator: &UnifiedCoordinator,
        session_id: &SessionId,
    ) -> SessionRegistryHandle {
        let session = coordinator
            .helpers
            .state_machine
            .store
            .create_session(session_id.clone(), Role::UAS, true)
            .await
            .unwrap_or_else(|error| panic!("test session admission failed: {error}"));
        session.lifecycle_handle.expect("exact test session handle")
    }

    #[tokio::test]
    async fn inbound_trunk_policy_is_pinned_to_one_session_lifetime() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("codec-policy", 0))
            .await
            .unwrap();
        let adapter = SipAdapter::new(Arc::clone(&coordinator)).await.unwrap();
        let first = SessionId::new();
        let second = SessionId::new();
        let first_handle = admit_test_session(&coordinator, &first).await;
        admit_test_session(&coordinator, &second).await;
        let first_epoch = adapter.ensure_mapped_epoch(first.clone()).unwrap();
        let second_epoch = adapter.ensure_mapped_epoch(second.clone()).unwrap();
        adapter
            .set_inbound_audio_codecs(first_epoch.connection_id.clone(), vec!["PCMA".into()])
            .await
            .unwrap();
        adapter
            .set_inbound_audio_codecs(second_epoch.connection_id.clone(), vec!["PCMU".into()])
            .await
            .unwrap();
        assert_eq!(
            coordinator
                .session_state(&first)
                .await
                .unwrap()
                .inbound_audio_codecs,
            Some(vec!["PCMA".into()])
        );
        assert_eq!(
            coordinator
                .session_state(&second)
                .await
                .unwrap()
                .inbound_audio_codecs,
            Some(vec!["PCMU".into()])
        );
        assert!(adapter
            .set_inbound_audio_codecs(first_epoch.connection_id.clone(), vec!["PCMU".into()])
            .await
            .is_err());
        assert!(adapter
            .set_inbound_audio_codecs(first_epoch.connection_id.clone(), vec![])
            .await
            .is_err());
        let mut answered = coordinator.session_state(&second).await.unwrap();
        answered.sdp_negotiated = true;
        coordinator
            .update_session_state_for_test(answered)
            .await
            .unwrap();
        assert!(
            adapter
                .set_inbound_audio_codecs(second_epoch.connection_id.clone(), vec!["PCMU".into()])
                .await
                .is_err(),
            "an answered call cannot receive another policy"
        );
        retire_test_session(&coordinator, &first_handle).await;
        elapse_test_reuse_horizon(&coordinator, &first);
        admit_test_session(&coordinator, &first).await;
        assert!(adapter
            .set_inbound_audio_codecs(first_epoch.connection_id, vec!["PCMU".into()])
            .await
            .is_err());
        assert_eq!(
            coordinator
                .session_state(&first)
                .await
                .unwrap()
                .inbound_audio_codecs,
            None
        );
        adapter.drain().await.unwrap();
        coordinator
            .shutdown_gracefully(Some(Duration::ZERO))
            .await
            .unwrap();
    }

    async fn retire_test_session(coordinator: &UnifiedCoordinator, handle: &SessionRegistryHandle) {
        let store = &coordinator.helpers.state_machine.store;
        let outcome = store
            .quiesce_session_exact(handle)
            .await
            .expect("exact test session quiesce");
        assert!(matches!(
            outcome,
            crate::session_lifecycle::TeardownOutcome::Retired { .. }
        ));
        coordinator
            .helpers
            .cleanup_session(handle.session_id())
            .await;
        store
            .remove_quiesced_session_exact(handle)
            .expect("exact test session removal");
    }

    async fn retire_test_session_if_current(
        coordinator: &UnifiedCoordinator,
        handle: &SessionRegistryHandle,
    ) {
        let current = coordinator
            .helpers
            .state_machine
            .store
            .lifecycle_handle(handle.session_id());
        if current.as_ref() == Some(handle) {
            retire_test_session(coordinator, handle).await;
        }
    }

    fn elapse_test_reuse_horizon(coordinator: &UnifiedCoordinator, session_id: &SessionId) {
        assert!(
            coordinator
                .helpers
                .state_machine
                .store
                .authority()
                .elapse_reuse_horizon_for_test(session_id),
            "exact retired identifier must own a reusable authority slot"
        );
    }

    async fn set_test_call_state(
        coordinator: &UnifiedCoordinator,
        session_id: &SessionId,
        call_state: CallState,
    ) {
        let mut state = coordinator
            .session_state(session_id)
            .await
            .expect("exact test session state");
        state.call_state = call_state;
        coordinator
            .update_session_state_for_test(state)
            .await
            .expect("exact test state update");
    }

    async fn assert_invalid_context_is_zero_wire(
        context: SipOriginateContext,
        expected: crate::SipOriginateContextError,
        adapter: &SipAdapter,
        coordinator: &UnifiedCoordinator,
        capture: &tokio::net::UdpSocket,
        case: &str,
    ) {
        assert_eq!(context.validate(), Err(expected), "{case}: validation");
        let target = capture.local_addr().expect("capture address");
        let request = OriginateRequest::new(
            CoreSessionId::new(),
            ParticipantId::new(),
            format!("sip:target@{target}"),
            Direction::Outbound,
            CapabilityDescriptor::default(),
        )
        .with_transport(Transport::Sip)
        .with_context(context);
        assert!(matches!(
            ConnectionAdapter::originate(adapter, request).await,
            Err(RvoipError::AdmissionRejected(
                "outbound SIP originate context failed validation"
            ))
        ));
        assert!(adapter.by_connection.is_empty(), "{case}: connection map");
        assert!(adapter.by_session.is_empty(), "{case}: session map");
        assert!(adapter.outbound_routes.is_empty(), "{case}: route map");
        assert!(adapter.streams_cache.is_empty(), "{case}: stream cache");
        assert!(
            coordinator.list_sessions().await.is_empty(),
            "{case}: coordinator session"
        );
        let mut packet = [0u8; 2_048];
        assert!(
            tokio::time::timeout(Duration::from_millis(25), capture.recv_from(&mut packet))
                .await
                .is_err(),
            "{case}: validation failure emitted a SIP packet"
        );
    }

    #[test]
    fn empty_originate_context_uses_redacted_sip_defaults() {
        let request = OriginateRequest::new(
            CoreSessionId::new(),
            ParticipantId::new(),
            "sip:target@example.test",
            Direction::Outbound,
            CapabilityDescriptor::default(),
        )
        .with_transport(Transport::Sip);
        let context = SipAdapter::outbound_originate_context(&request).expect("SIP defaults");
        assert!(context.profile_revision().is_none());
        assert!(context.from_uri().is_none());
        assert!(context.outbound_proxy_uri().is_none());
        assert!(context.auth().is_none());
        assert!(context.initial_headers().is_empty());
        assert_eq!(
            format!("{context:?}"),
            "SipOriginateContext { has_profile_revision: false, has_outbound_peer: false, has_from_uri: false, has_outbound_proxy: false, has_auth: false, initial_header_count: 0, registered_flow_route_count: 0 }"
        );
    }

    #[test]
    fn forced_reclaim_follows_observed_release_not_only_finalizer_result() {
        assert!(!outbound_force_reclaim_required(true, true));
        assert!(outbound_force_reclaim_required(false, false));
        assert!(outbound_force_reclaim_required(false, true));
        assert!(
            outbound_force_reclaim_required(true, false),
            "a successful finalizer that retains authoritative state still requires reclaim"
        );
    }

    #[test]
    fn typed_originate_context_survives_the_admission_downcast_exactly() {
        let typed = SipOriginateContext::new()
            .with_from_uri("sips:private-caller@example.test")
            .expect("valid From URI")
            .with_auth(crate::auth::SipClientAuth::digest(
                "private-user",
                "private-password",
            ))
            .expect("bounded auth")
            .with_outbound_proxy("sips:private-proxy@example.test;lr")
            .expect("bounded outbound proxy")
            .with_initial_headers(
                crate::SipInitialHeaders::new([
                    ("X-App-Context", "first-secret"),
                    ("x-app-context", "second-secret"),
                ])
                .expect("validated headers"),
            );
        let opaque = rvoip_core::adapter::OriginateContext::new(typed);
        let expected = opaque
            .downcast_arc::<SipOriginateContext>()
            .expect("typed context before request construction");
        let request = OriginateRequest::new(
            CoreSessionId::new(),
            ParticipantId::new(),
            "sip:target@example.test",
            Direction::Outbound,
            CapabilityDescriptor::default(),
        )
        .with_transport(Transport::Sip)
        .with_originate_context(opaque);

        let admitted = SipAdapter::outbound_originate_context(&request).expect("typed admission");
        assert!(Arc::ptr_eq(&expected, &admitted));
        assert_eq!(
            admitted.from_uri(),
            Some("sips:private-caller@example.test")
        );
        assert_eq!(
            admitted.outbound_proxy_uri(),
            Some("sips:private-proxy@example.test;lr")
        );
        let Some(crate::auth::SipClientAuth::Digest(credentials)) = admitted.auth() else {
            panic!("expected retained Digest auth")
        };
        assert_eq!(credentials.username, "private-user");
        assert_eq!(credentials.password, "private-password");
        assert_eq!(
            admitted
                .initial_headers()
                .iter()
                .map(|(name, value)| (name.as_str(), value))
                .collect::<Vec<_>>(),
            vec![
                ("X-App-Context", "first-secret"),
                ("x-app-context", "second-secret"),
            ]
        );
        let debug = format!("{admitted:?}");
        for secret in [
            "private-caller",
            "private-user",
            "private-password",
            "private-proxy",
            "first-secret",
            "second-secret",
        ] {
            assert!(!debug.contains(secret));
        }
    }

    #[tokio::test]
    async fn every_originate_validation_failure_is_zero_wire_before_reservation() {
        use crate::originate::{
            MAX_SIP_INITIAL_HEADERS, MAX_SIP_INITIAL_HEADER_BYTES,
            MAX_SIP_INITIAL_HEADER_NAME_BYTES, MAX_SIP_INITIAL_HEADER_VALUE_BYTES,
            MAX_SIP_ORIGINATE_AUTH_OPTIONS, MAX_SIP_ORIGINATE_AUTH_PASSWORD_BYTES,
            MAX_SIP_ORIGINATE_AUTH_REALM_BYTES, MAX_SIP_ORIGINATE_AUTH_USERNAME_BYTES,
            MAX_SIP_ORIGINATE_BEARER_TOKEN_BYTES, MAX_SIP_ORIGINATE_FROM_URI_BYTES,
        };
        use crate::SipOriginateContextError;

        let capture = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("capture socket");
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("validation-zero-wire", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");

        macro_rules! rejected {
            ($context:expr, $expected:expr, $case:literal) => {{
                assert_invalid_context_is_zero_wire(
                    $context,
                    $expected,
                    adapter.as_ref(),
                    coordinator.as_ref(),
                    &capture,
                    $case,
                )
                .await;
            }};
        }

        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                None,
                (0..=MAX_SIP_INITIAL_HEADERS)
                    .map(|index| (format!("X-{index}"), "v".to_string()))
                    .collect()
            ),
            SipOriginateContextError::InvalidInitialHeaders,
            "header count"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                None,
                vec![(String::new(), "v".to_string())]
            ),
            SipOriginateContextError::InvalidInitialHeaders,
            "empty header name"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                None,
                vec![(
                    format!("X{}", "n".repeat(MAX_SIP_INITIAL_HEADER_NAME_BYTES)),
                    "v".to_string()
                )]
            ),
            SipOriginateContextError::InvalidInitialHeaders,
            "header name bound"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                None,
                vec![("Bad Header".to_string(), "v".to_string())]
            ),
            SipOriginateContextError::InvalidInitialHeaders,
            "invalid header token"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                None,
                vec![("Via".to_string(), "secret".to_string())]
            ),
            SipOriginateContextError::InvalidInitialHeaders,
            "stack-owned header"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                None,
                vec![(
                    "X-Large".to_string(),
                    "v".repeat(MAX_SIP_INITIAL_HEADER_VALUE_BYTES + 1)
                )]
            ),
            SipOriginateContextError::InvalidInitialHeaders,
            "header value bound"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                None,
                vec![(
                    "X-Control".to_string(),
                    "value\r\nX-Injected: yes".to_string()
                )]
            ),
            SipOriginateContextError::InvalidInitialHeaders,
            "header control"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                None,
                (0..5)
                    .map(|index| (
                        format!("X-Aggregate-{index}"),
                        "v".repeat(MAX_SIP_INITIAL_HEADER_BYTES / 4)
                    ))
                    .collect()
            ),
            SipOriginateContextError::InvalidInitialHeaders,
            "header aggregate"
        );

        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                Some("https://private.invalid/call".to_string()),
                None,
                Vec::new()
            ),
            SipOriginateContextError::InvalidFromUri,
            "invalid From URI"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                Some("sip:caller@example.test\r\n".to_string()),
                None,
                Vec::new()
            ),
            SipOriginateContextError::InvalidFromUri,
            "From URI control"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                Some(format!(
                    "sip:{}@example.test",
                    "u".repeat(MAX_SIP_ORIGINATE_FROM_URI_BYTES)
                )),
                None,
                Vec::new()
            ),
            SipOriginateContextError::FromUriTooLarge,
            "From URI bound"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                Some(crate::auth::SipClientAuth::bearer_token(
                    "token\r\nX-Injected: yes"
                )),
                Vec::new()
            ),
            SipOriginateContextError::InvalidAuthMaterial,
            "auth control"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                Some(crate::auth::SipClientAuth::digest("", "password")),
                Vec::new()
            ),
            SipOriginateContextError::InvalidAuthMaterial,
            "empty Digest username"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                Some(crate::auth::SipClientAuth::digest("username", "")),
                Vec::new()
            ),
            SipOriginateContextError::InvalidAuthMaterial,
            "empty Digest password"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                Some(crate::auth::SipClientAuth::Digest(
                    crate::types::Credentials::new("username", "password").with_realm("")
                )),
                Vec::new()
            ),
            SipOriginateContextError::InvalidAuthMaterial,
            "empty Digest realm"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                Some(crate::auth::SipClientAuth::Digest(
                    crate::types::Credentials::new("username", "password")
                        .with_realm("realm\ncontrol")
                )),
                Vec::new()
            ),
            SipOriginateContextError::InvalidAuthMaterial,
            "Digest realm control"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                Some(crate::auth::SipClientAuth::basic("user:name", "password")),
                Vec::new()
            ),
            SipOriginateContextError::InvalidAuthMaterial,
            "Basic username colon"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                Some(crate::auth::SipClientAuth::basic(
                    "username",
                    "password\0control"
                )),
                Vec::new()
            ),
            SipOriginateContextError::InvalidAuthMaterial,
            "Basic password control"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                Some(crate::auth::SipClientAuth::bearer_token("")),
                Vec::new()
            ),
            SipOriginateContextError::InvalidAuthMaterial,
            "empty Bearer token"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                Some(crate::auth::SipClientAuth::any(Vec::<
                    crate::auth::SipClientAuth,
                >::new())),
                Vec::new()
            ),
            SipOriginateContextError::InvalidAuthMaterial,
            "empty auth alternatives"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                Some(crate::auth::SipClientAuth::digest(
                    "u".repeat(MAX_SIP_ORIGINATE_AUTH_USERNAME_BYTES + 1),
                    "password"
                )),
                Vec::new()
            ),
            SipOriginateContextError::AuthUsernameTooLarge,
            "auth username bound"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                Some(crate::auth::SipClientAuth::basic(
                    "u".repeat(MAX_SIP_ORIGINATE_AUTH_USERNAME_BYTES + 1),
                    "password"
                )),
                Vec::new()
            ),
            SipOriginateContextError::AuthUsernameTooLarge,
            "Basic username bound"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                Some(crate::auth::SipClientAuth::basic(
                    "username",
                    "p".repeat(MAX_SIP_ORIGINATE_AUTH_PASSWORD_BYTES + 1)
                )),
                Vec::new()
            ),
            SipOriginateContextError::AuthPasswordTooLarge,
            "auth password bound"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                Some(crate::auth::SipClientAuth::digest(
                    "username",
                    "p".repeat(MAX_SIP_ORIGINATE_AUTH_PASSWORD_BYTES + 1)
                )),
                Vec::new()
            ),
            SipOriginateContextError::AuthPasswordTooLarge,
            "Digest password bound"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                Some(crate::auth::SipClientAuth::Digest(
                    crate::types::Credentials::new("username", "password")
                        .with_realm("r".repeat(MAX_SIP_ORIGINATE_AUTH_REALM_BYTES + 1))
                )),
                Vec::new()
            ),
            SipOriginateContextError::AuthRealmTooLarge,
            "auth realm bound"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                Some(crate::auth::SipClientAuth::bearer_token(
                    "t".repeat(MAX_SIP_ORIGINATE_BEARER_TOKEN_BYTES + 1)
                )),
                Vec::new()
            ),
            SipOriginateContextError::BearerTokenTooLarge,
            "bearer bound"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                Some(crate::auth::SipClientAuth::BearerTokenCleartextAllowed(
                    "t".repeat(MAX_SIP_ORIGINATE_BEARER_TOKEN_BYTES + 1),
                )),
                Vec::new()
            ),
            SipOriginateContextError::BearerTokenTooLarge,
            "cleartext Bearer bound"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                Some(crate::auth::SipClientAuth::any(
                    (0..=MAX_SIP_ORIGINATE_AUTH_OPTIONS).map(|index| {
                        crate::auth::SipClientAuth::bearer_token(format!("token-{index}"))
                    })
                )),
                Vec::new()
            ),
            SipOriginateContextError::TooManyAuthOptions,
            "auth option count"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                Some(crate::auth::SipClientAuth::any([
                    crate::auth::SipClientAuth::any([crate::auth::SipClientAuth::bearer_token(
                        "nested"
                    )])
                ])),
                Vec::new()
            ),
            SipOriginateContextError::NestedAuthOptions,
            "nested auth"
        );
        rejected!(
            SipOriginateContext::unvalidated_for_adapter_test(
                None,
                Some(crate::auth::SipClientAuth::any((0..5).map(|index| {
                    crate::auth::SipClientAuth::bearer_token(format!(
                        "{index}{}",
                        "t".repeat(MAX_SIP_ORIGINATE_BEARER_TOKEN_BYTES - 1)
                    ))
                }))),
                Vec::new()
            ),
            SipOriginateContextError::AuthAggregateTooLarge,
            "auth aggregate"
        );

        drop(adapter);
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    #[tokio::test]
    async fn wrong_nonempty_originate_context_fails_before_any_sip_side_effect() {
        let capture = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("capture socket");
        let target = capture.local_addr().expect("capture address");
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("wrong-context", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let retained_tasks_before_prepare = adapter.retained_task_count();
        let request = OriginateRequest::new(
            CoreSessionId::new(),
            ParticipantId::new(),
            format!("sip:target@{target}"),
            Direction::Outbound,
            CapabilityDescriptor::default(),
        )
        .with_transport(Transport::Sip)
        .with_context(String::from("wrong-context-secret"));

        assert!(matches!(
            ConnectionAdapter::originate(adapter.as_ref(), request).await,
            Err(RvoipError::AdmissionRejected(
                "outbound SIP originate context type mismatch"
            ))
        ));
        assert!(adapter.by_connection.is_empty());
        assert!(adapter.by_session.is_empty());
        assert!(adapter.outbound_routes.is_empty());
        assert!(adapter.streams_cache.is_empty());
        assert!(coordinator.list_sessions().await.is_empty());
        assert_eq!(
            adapter.retained_task_count(),
            retained_tasks_before_prepare,
            "rejected context must not spawn a per-route task or timer"
        );

        let mut packet = [0u8; 2_048];
        assert!(
            tokio::time::timeout(Duration::from_millis(100), capture.recv_from(&mut packet))
                .await
                .is_err(),
            "wrong context must not emit a SIP packet"
        );

        drop(adapter);
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    #[tokio::test]
    async fn prepared_outbound_route_and_pre_send_end_are_zero_wire() {
        let capture = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("capture socket");
        let target = capture.local_addr().expect("capture address");
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("zero-wire-prepare", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let retained_tasks_before_prepare = adapter.retained_task_count();
        let request = OriginateRequest::new(
            CoreSessionId::new(),
            ParticipantId::new(),
            format!("sip:target@{target}"),
            Direction::Outbound,
            CapabilityDescriptor::default(),
        )
        .with_transport(Transport::Sip);

        let prepared = ConnectionAdapter::originate(adapter.as_ref(), request)
            .await
            .expect("local preparation");
        let connection_id = prepared.connection.id.clone();
        let route = adapter
            .outbound_routes
            .get(&connection_id)
            .map(|entry| Arc::clone(entry.value()))
            .expect("retained route");
        assert_eq!(
            route.stream.subscribe_lifecycle().borrow().to_owned(),
            crate::media_stream::SipMediaLifecycle::Dormant
        );
        assert!(coordinator.list_sessions().await.is_empty());
        assert_eq!(
            adapter.retained_task_count(),
            retained_tasks_before_prepare,
            "preparation must not spawn a per-route task or timer"
        );

        let mut packet = [0u8; 2_048];
        assert!(
            tokio::time::timeout(Duration::from_millis(100), capture.recv_from(&mut packet))
                .await
                .is_err(),
            "preparation must not emit a SIP packet"
        );

        ConnectionAdapter::end(adapter.as_ref(), connection_id, EndReason::Cancelled)
            .await
            .expect("pre-send local cleanup");
        assert!(adapter.outbound_routes.is_empty());
        assert!(adapter.streams_cache.is_empty());
        assert!(coordinator.list_sessions().await.is_empty());
        assert_eq!(
            adapter.retained_task_count(),
            retained_tasks_before_prepare,
            "zero-wire cleanup must not leave a retained route task"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), capture.recv_from(&mut packet))
                .await
                .is_err(),
            "pre-send cleanup must not emit CANCEL, BYE, or INVITE"
        );

        drop(adapter);
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    #[tokio::test]
    async fn prepared_outbound_non_terminal_controls_and_media_are_typed_zero_wire_failures() {
        let capture = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("capture socket");
        let target = capture.local_addr().expect("capture address");
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("prepared-controls", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let prepared = ConnectionAdapter::originate(
            adapter.as_ref(),
            OriginateRequest::new(
                CoreSessionId::new(),
                ParticipantId::new(),
                format!("sip:target@{target}"),
                Direction::Outbound,
                CapabilityDescriptor::default(),
            )
            .with_transport(Transport::Sip),
        )
        .await
        .expect("prepared route");
        let connection_id = prepared.connection.id.clone();
        let stream = adapter
            .streams_cache
            .get(&connection_id)
            .map(|entry| Arc::clone(entry.value()))
            .expect("dormant media stream");

        for result in [
            ConnectionAdapter::hold(adapter.as_ref(), connection_id.clone()).await,
            ConnectionAdapter::resume(adapter.as_ref(), connection_id.clone()).await,
            ConnectionAdapter::transfer(
                adapter.as_ref(),
                connection_id.clone(),
                TransferTarget::Uri("sip:other@example.test".to_string()),
            )
            .await,
            ConnectionAdapter::send_dtmf(adapter.as_ref(), connection_id.clone(), "5", 100).await,
        ] {
            assert!(matches!(
                result,
                Err(RvoipError::InvalidState(
                    "SIP outbound route is not activated"
                ))
            ));
        }
        for (digits, duration_ms) in [("5X", 100), ("5", 39), ("5", 6_001), ("", 100)] {
            assert!(matches!(
                ConnectionAdapter::send_dtmf(
                    adapter.as_ref(),
                    connection_id.clone(),
                    digits,
                    duration_ms,
                )
                .await,
                Err(RvoipError::AdmissionRejected(_))
            ));
        }
        assert!(matches!(
            stream.try_frames_out(),
            Err(RvoipError::InvalidState(
                "SIP media stream is not activated"
            ))
        ));
        assert!(stream.frames_out().is_closed());
        assert!(coordinator.list_sessions().await.is_empty());

        let mut packet = [0u8; 2_048];
        assert!(
            tokio::time::timeout(Duration::from_millis(100), capture.recv_from(&mut packet))
                .await
                .is_err(),
            "pre-activation controls and media must not emit SIP/RTP"
        );

        ConnectionAdapter::end(adapter.as_ref(), connection_id, EndReason::Cancelled)
            .await
            .expect("end remains allowed before activation");
        assert!(adapter.outbound_routes.is_empty());
        assert!(adapter.streams_cache.is_empty());
        assert!(coordinator.list_sessions().await.is_empty());
        assert!(
            tokio::time::timeout(Duration::from_millis(100), capture.recv_from(&mut packet))
                .await
                .is_err(),
            "pre-send end remains zero wire"
        );

        drop(adapter);
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    #[tokio::test]
    async fn explicit_drain_is_phase_aware_and_joins_every_retained_task() {
        let capture = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("capture socket");
        let target = capture.local_addr().expect("capture address");
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("adapter-drain", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        assert_eq!(coordinator.inbound_invite_observer_count(), 1);

        let request = OriginateRequest::new(
            CoreSessionId::new(),
            ParticipantId::new(),
            format!("sip:target@{target}"),
            Direction::Outbound,
            CapabilityDescriptor::default(),
        )
        .with_transport(Transport::Sip);
        ConnectionAdapter::originate(adapter.as_ref(), request)
            .await
            .expect("prepared outbound route");

        let inbound_session = SessionId::new();
        coordinator
            .helpers
            .create_session(
                inbound_session.clone(),
                "sip:bridge@example.test".into(),
                "sip:caller@example.test".into(),
                Role::UAS,
            )
            .await
            .expect("inbound session");
        let mut inbound_state = coordinator
            .session_state(&inbound_session)
            .await
            .expect("inbound state");
        inbound_state.call_state = CallState::Active;
        coordinator
            .update_session_state_for_test(inbound_state)
            .await
            .expect("active inbound state");
        adapter
            .ensure_mapped_epoch(inbound_session)
            .expect("inbound mapping");

        adapter.drain().await.expect("explicit adapter drain");
        assert!(adapter.is_draining());
        assert_eq!(adapter.retained_task_count(), 0);
        assert_eq!(coordinator.inbound_invite_observer_count(), 0);
        assert!(adapter.by_connection.is_empty());
        assert!(adapter.by_session.is_empty());
        assert!(adapter.outbound_routes.is_empty());
        assert!(adapter.streams_cache.is_empty());
        assert!(coordinator.list_sessions().await.is_empty());
        assert!(adapter.drain().await.is_ok(), "drain is idempotent");

        let mut packet = [0u8; 2_048];
        assert!(
            tokio::time::timeout(Duration::from_millis(100), capture.recv_from(&mut packet))
                .await
                .is_err(),
            "a prepared outbound route remains zero-wire during drain"
        );
        assert!(matches!(
            ConnectionAdapter::originate(
                adapter.as_ref(),
                OriginateRequest::new(
                    CoreSessionId::new(),
                    ParticipantId::new(),
                    format!("sip:target@{target}"),
                    Direction::Outbound,
                    CapabilityDescriptor::default(),
                )
                .with_transport(Transport::Sip),
            )
            .await,
            Err(RvoipError::AdmissionRejected(_))
        ));
        adapter.shutdown().await.expect("coordinator shutdown");
    }

    #[tokio::test]
    async fn aborting_drain_waiter_does_not_cancel_destructive_cleanup() {
        let coordinator =
            UnifiedCoordinator::new(ApiConfig::local("adapter-drain-cancelled-waiter", 0))
                .await
                .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let (blocker_started_tx, blocker_started_rx) = tokio::sync::oneshot::channel();
        let (release_blocker_tx, release_blocker_rx) = tokio::sync::oneshot::channel();
        assert!(adapter.retained_tasks.spawn(async move {
            let _ = blocker_started_tx.send(());
            let _ = release_blocker_rx.await;
        }));
        blocker_started_rx.await.expect("retained blocker started");

        let drain_adapter = Arc::clone(&adapter);
        let waiter = tokio::spawn(async move { drain_adapter.drain().await });
        tokio::time::timeout(Duration::from_secs(1), async {
            while !adapter.is_draining() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("destructive drain started");
        assert!(!adapter.drained.load(Ordering::Acquire));
        waiter.abort();
        assert!(waiter.await.is_err(), "public drain waiter was cancelled");

        let _ = release_blocker_tx.send(());
        tokio::time::timeout(Duration::from_secs(2), async {
            while !adapter.drained.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("detached drain driver completed cleanup");
        assert_eq!(adapter.retained_task_count(), 0);
        assert_eq!(coordinator.inbound_invite_observer_count(), 0);
        assert!(adapter.drain().await.is_ok(), "later drain joins success");
        adapter.shutdown().await.expect("coordinator shutdown");
    }

    #[tokio::test]
    async fn failed_destructive_drain_remains_sticky_on_retry() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("adapter-drain-sticky", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");

        let request = OriginateRequest::new(
            CoreSessionId::new(),
            ParticipantId::new(),
            "sip:target@example.test",
            Direction::Outbound,
            CapabilityDescriptor::default(),
        )
        .with_transport(Transport::Sip);
        ConnectionAdapter::originate(adapter.as_ref(), request)
            .await
            .expect("prepared route");
        // Force the result boundary after real zero-wire cleanup has retired
        // every route. A later call must not reinterpret those empty maps as
        // proof that the failed compensation succeeded.
        adapter
            .force_drain_compensation_failure
            .store(true, Ordering::Release);
        let first = adapter.drain().await.expect_err("first drain must fail");
        let second = adapter
            .drain()
            .await
            .expect_err("destructive drain failure must remain sticky");
        assert_eq!(first.to_string(), second.to_string());
        assert!(!adapter.drained.load(Ordering::Acquire));
        assert!(adapter.by_connection.is_empty());
        assert!(adapter.by_session.is_empty());
        assert!(adapter.outbound_routes.is_empty());
        assert!(adapter.streams_cache.is_empty());
        assert_eq!(adapter.retained_task_count(), 0);

        drop(adapter);
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("coordinator shutdown");
    }

    #[tokio::test]
    async fn shutdown_releases_listener_even_when_adapter_drain_fails() {
        let (coordinator, port) = crate::test_ports::coordinator_on_free_udp_port(|port| {
            ApiConfig::local("shutdown-release", port)
        })
        .await;
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        adapter
            .force_drain_compensation_failure
            .store(true, Ordering::Release);

        adapter
            .shutdown()
            .await
            .expect_err("forced drain failure remains observable");

        let replacement = UnifiedCoordinator::new(ApiConfig::local("shutdown-rebind", port))
            .await
            .expect("coordinator shutdown must release its UDP listener");
        replacement
            .shutdown_gracefully(Some(Duration::ZERO))
            .await
            .expect("replacement shutdown");
    }

    #[tokio::test]
    async fn concurrent_activation_sends_one_invite_and_receipt_matches_wire_call_id() {
        use rvoip_sip_core::{parse_message, Message as SipMessage, Method, StatusCode};
        use rvoip_sip_dialog::transaction::utils::response_builders::create_response;

        let capture = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("capture socket");
        let target = capture.local_addr().expect("capture address");
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("activation-singleflight", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let request = OriginateRequest::new(
            CoreSessionId::new(),
            ParticipantId::new(),
            format!("sip:target@{target}"),
            Direction::Outbound,
            CapabilityDescriptor::default(),
        )
        .with_transport(Transport::Sip);
        let prepared = ConnectionAdapter::originate(adapter.as_ref(), request)
            .await
            .expect("prepare route");
        let connection_id = prepared.connection.id.clone();

        let mut callers = Vec::new();
        for _ in 0..100 {
            let caller_adapter = Arc::clone(&adapter);
            let caller_connection = connection_id.clone();
            callers.push(tokio::spawn(async move {
                ConnectionAdapter::activate_outbound_with_receipt(
                    caller_adapter.as_ref(),
                    caller_connection,
                )
                .await
            }));
        }

        let mut packet = [0u8; 8_192];
        let (bytes, uac) =
            tokio::time::timeout(Duration::from_secs(5), capture.recv_from(&mut packet))
                .await
                .expect("INVITE deadline")
                .expect("INVITE packet");
        let SipMessage::Request(invite) = parse_message(&packet[..bytes]).expect("parse INVITE")
        else {
            panic!("expected INVITE request")
        };
        assert_eq!(invite.method(), Method::Invite);
        let wire_call_id = invite.call_id().expect("wire Call-ID").value();

        let mut accepted = create_response(&invite, StatusCode::Ok);
        if let Some(TypedHeader::To(to)) = accepted
            .headers
            .iter_mut()
            .find(|header| matches!(header, TypedHeader::To(_)))
        {
            to.set_tag("activation-singleflight-uas");
        }
        accepted.headers.push(TypedHeader::Other(
            HeaderName::Contact,
            HeaderValue::Raw(format!("<sip:target@{target}>").into_bytes()),
        ));
        accepted.headers.push(TypedHeader::ContentType(
            rvoip_sip_core::types::ContentType::sdp(),
        ));
        accepted.body = bytes::Bytes::from(format!(
            "v=0\r\no=capture 1 1 IN IP4 127.0.0.1\r\ns=activation\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio {} RTP/AVP 8 101\r\na=rtpmap:8 PCMA/8000\r\na=rtpmap:101 telephone-event/8000\r\na=fmtp:101 0-15\r\na=sendrecv\r\n",
            target.port()
        ));
        accepted
            .headers
            .retain(|header| !matches!(header, TypedHeader::ContentLength(_)));
        accepted.headers.push(TypedHeader::ContentLength(
            rvoip_sip_core::types::ContentLength::new(accepted.body.len() as u32),
        ));
        capture
            .send_to(&SipMessage::Response(accepted).to_bytes(), uac)
            .await
            .expect("accept INVITE");

        let mut expected_receipt = None;
        for caller in callers {
            let receipt = tokio::time::timeout(Duration::from_secs(5), caller)
                .await
                .expect("activation deadline")
                .expect("activation task")
                .expect("activation receipt");
            let external = receipt
                .external_references()
                .iter()
                .find(|reference| reference.kind() == "sip.call-id")
                .expect("SIP Call-ID receipt")
                .expose_secret()
                .to_string();
            assert_eq!(external, wire_call_id);
            if let Some(expected) = expected_receipt.as_ref() {
                assert_eq!(expected, &external);
            } else {
                expected_receipt = Some(external);
            }
        }
        let no_second_invite_deadline = tokio::time::Instant::now() + Duration::from_millis(150);
        loop {
            match tokio::time::timeout_at(no_second_invite_deadline, capture.recv_from(&mut packet))
                .await
            {
                Err(_) => break,
                Ok(Ok((bytes, _))) => {
                    if let Ok(SipMessage::Request(request)) = parse_message(&packet[..bytes]) {
                        assert_ne!(
                            request.method(),
                            Method::Invite,
                            "concurrent activation must not emit a second INVITE"
                        );
                    }
                }
                Ok(Err(error)) => panic!("capture failed: {error}"),
            }
        }

        let end_adapter = Arc::clone(&adapter);
        let end_connection = connection_id;
        let end = tokio::spawn(async move {
            ConnectionAdapter::end(end_adapter.as_ref(), end_connection, EndReason::Cancelled).await
        });
        loop {
            let (bytes, peer) =
                tokio::time::timeout(Duration::from_secs(5), capture.recv_from(&mut packet))
                    .await
                    .expect("BYE deadline")
                    .expect("dialog datagram");
            let Ok(SipMessage::Request(request)) = parse_message(&packet[..bytes]) else {
                continue;
            };
            match request.method() {
                Method::Ack => {}
                Method::Bye => {
                    let ok = create_response(&request, StatusCode::Ok);
                    capture
                        .send_to(&SipMessage::Response(ok).to_bytes(), peer)
                        .await
                        .expect("acknowledge BYE");
                    break;
                }
                Method::Invite => panic!("concurrent activation emitted a second INVITE"),
                method => panic!("unexpected dialog request: {method}"),
            }
        }
        tokio::time::timeout(Duration::from_secs(5), end)
            .await
            .expect("bounded cleanup deadline")
            .expect("end task")
            .expect("retained cleanup");
        drop(adapter);
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn activation_receipt_follows_answer_then_media_binds_and_cleans_up() {
        use rvoip_sip_core::{parse_message, Message as SipMessage, Method, StatusCode};
        use rvoip_sip_dialog::transaction::utils::response_builders::create_response;

        let capture = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("capture UAS");
        let target = capture.local_addr().expect("capture address");
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("deferred-media-bind", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let prepared = ConnectionAdapter::originate(
            adapter.as_ref(),
            OriginateRequest::new(
                CoreSessionId::new(),
                ParticipantId::new(),
                format!("sip:target@{target}"),
                Direction::Outbound,
                CapabilityDescriptor::default(),
            )
            .with_transport(Transport::Sip),
        )
        .await
        .expect("prepared route");
        let connection_id = prepared.connection.id.clone();
        let route = adapter
            .outbound_routes
            .get(&connection_id)
            .map(|entry| Arc::clone(entry.value()))
            .expect("retained route");

        let activation_adapter = Arc::clone(&adapter);
        let activation_connection = connection_id.clone();
        let activation = tokio::spawn(async move {
            ConnectionAdapter::activate_outbound_with_receipt(
                activation_adapter.as_ref(),
                activation_connection,
            )
            .await
        });

        let mut packet = [0u8; 16_384];
        let (invite_bytes, uac) =
            tokio::time::timeout(Duration::from_secs(5), capture.recv_from(&mut packet))
                .await
                .expect("INVITE deadline")
                .expect("INVITE datagram");
        let SipMessage::Request(invite) =
            parse_message(&packet[..invite_bytes]).expect("parse INVITE")
        else {
            panic!("expected INVITE request")
        };
        assert_eq!(invite.method(), Method::Invite);
        let invite_call_id = invite.call_id().expect("INVITE Call-ID").value();

        let mut media = route.stream.subscribe_lifecycle();
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if *media.borrow_and_update() == crate::media_stream::SipMediaLifecycle::Binding {
                    break;
                }
                media.changed().await.expect("media lifecycle remains live");
            }
        })
        .await
        .expect("media binding begins before the answer");
        assert!(
            !activation.is_finished(),
            "activation receipt must wait for a final answer"
        );
        assert!(matches!(
            route.stream.try_frames_out(),
            Err(RvoipError::InvalidState(
                "SIP media stream is not activated"
            ))
        ));

        let mut accepted = create_response(&invite, StatusCode::Ok);
        if let Some(TypedHeader::To(to)) = accepted
            .headers
            .iter_mut()
            .find(|header| matches!(header, TypedHeader::To(_)))
        {
            to.set_tag("deferred-media-capture-uas");
        }
        accepted.headers.push(TypedHeader::Other(
            HeaderName::Contact,
            HeaderValue::Raw(format!("<sip:target@{target}>").into_bytes()),
        ));
        accepted.headers.push(TypedHeader::ContentType(
            rvoip_sip_core::types::ContentType::sdp(),
        ));
        accepted.body = bytes::Bytes::from(format!(
            "v=0\r\no=capture 1 1 IN IP4 127.0.0.1\r\ns=deferred-media\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio {} RTP/AVP 8 101\r\na=rtpmap:8 PCMA/8000\r\na=rtpmap:101 telephone-event/8000\r\na=fmtp:101 0-15\r\na=sendrecv\r\n",
            target.port()
        ));
        accepted
            .headers
            .retain(|header| !matches!(header, TypedHeader::ContentLength(_)));
        accepted.headers.push(TypedHeader::ContentLength(
            rvoip_sip_core::types::ContentLength::new(accepted.body.len() as u32),
        ));
        capture
            .send_to(&SipMessage::Response(accepted).to_bytes(), uac)
            .await
            .expect("accept INVITE");

        let receipt = tokio::time::timeout(Duration::from_secs(5), activation)
            .await
            .expect("activation deadline")
            .expect("activation task")
            .expect("activation receipt");
        assert_eq!(
            receipt
                .external_references()
                .iter()
                .find(|reference| reference.kind() == "sip.call-id")
                .expect("SIP Call-ID receipt")
                .expose_secret(),
            invite_call_id
        );
        assert_eq!(
            *media.borrow_and_update(),
            crate::media_stream::SipMediaLifecycle::Bound,
            "a successful activation receipt must expose an already-bound media stream"
        );
        assert_eq!(route.stream.codec().name, "g.711-a");
        assert!(route.stream.try_frames_out().is_ok());

        // Exercise the actual stream pump and RTP writer. A nonzero initial
        // duration is valid; continuation/end packets must not synthesize
        // duplicate tones, and queued audio must follow the completed tone.
        for fenced in [false, true] {
            let output = route.stream.try_frames_out().unwrap();
            let peer_output = route.stream.try_peer_frames_out().unwrap();
            let ticket = rvoip_core_traits::peer_switch::PeerRouteTicket::initial();
            if fenced {
                let retired = rvoip_core_traits::peer_switch::PeerRouteTicket::initial();
                retired.retire_if_current();
                peer_output
                    .send(rvoip_core_traits::peer_media::PeerMediaFrame::new(
                        rvoip_core::stream::MediaFrame {
                            stream_id: rvoip_core::ids::StreamId::new(),
                            kind: rvoip_core::stream::StreamKind::Audio,
                            payload: bytes::Bytes::from_static(&[9, 10, 0, 160]),
                            timestamp_rtp: 0,
                            captured_at: chrono::Utc::now(),
                            payload_type: Some(101),
                        },
                        retired,
                    ))
                    .await
                    .unwrap();
            }
            let send = |frame| {
                let output = output.clone();
                let peer_output = peer_output.clone();
                let ticket = ticket.clone();
                async move {
                    if fenced {
                        peer_output
                            .send(rvoip_core_traits::peer_media::PeerMediaFrame::new(
                                frame, ticket,
                            ))
                            .await
                            .unwrap();
                    } else {
                        output.send(frame).await.unwrap();
                    }
                }
            };
            let source = rvoip_core::ids::StreamId::new();
            for payload in [[5, 10, 0, 160], [5, 10, 1, 64], [5, 0x8a, 3, 32]] {
                send(rvoip_core::stream::MediaFrame {
                    stream_id: source.clone(),
                    kind: rvoip_core::stream::StreamKind::Audio,
                    payload: bytes::Bytes::copy_from_slice(&payload),
                    timestamp_rtp: 1_000,
                    captured_at: chrono::Utc::now(),
                    payload_type: Some(101),
                })
                .await;
            }
            send(rvoip_core::stream::MediaFrame {
                stream_id: source,
                kind: rvoip_core::stream::StreamKind::Audio,
                payload: bytes::Bytes::from(vec![0x00; 160]),
                timestamp_rtp: 2_000,
                captured_at: chrono::Utc::now(),
                payload_type: Some(8),
            })
            .await;
            let mut tone_timestamp = None;
            let mut tone_ends = 0;
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let (length, _) = capture.recv_from(&mut packet).await.unwrap();
                    if length < 12 || packet[0] >> 6 != 2 {
                        continue;
                    }
                    let payload_type = packet[1] & 0x7f;
                    if payload_type == 8 {
                        assert_eq!(tone_ends, 3, "audio follows one completed tone schedule");
                        break;
                    }
                    if payload_type != 101 {
                        continue;
                    }
                    assert_eq!(packet[0] & 0x1f, 0, "fixture RTP has no extension or CSRC");
                    assert!(length >= 16);
                    assert_eq!(packet[12], 5);
                    let stamp = u32::from_be_bytes(packet[4..8].try_into().unwrap());
                    if let Some(expected) = tone_timestamp {
                        assert_eq!(stamp, expected);
                    } else {
                        tone_timestamp = Some(stamp);
                    }
                    if packet[13] & 0x80 != 0 {
                        tone_ends += 1;
                    }
                }
            })
            .await
            .expect("DTMF schedule and subsequent audio reached local RTP socket");
        }

        let end_adapter = Arc::clone(&adapter);
        let end_connection = connection_id.clone();
        let end = tokio::spawn(async move {
            ConnectionAdapter::end(end_adapter.as_ref(), end_connection, EndReason::Normal).await
        });
        loop {
            let (bytes, peer) =
                tokio::time::timeout(Duration::from_secs(5), capture.recv_from(&mut packet))
                    .await
                    .expect("dialog teardown deadline")
                    .expect("dialog datagram");
            let SipMessage::Request(request) =
                parse_message(&packet[..bytes]).expect("parse dialog request")
            else {
                continue;
            };
            match request.method() {
                Method::Ack => {}
                Method::Bye => {
                    let ok = create_response(&request, StatusCode::Ok);
                    capture
                        .send_to(&SipMessage::Response(ok).to_bytes(), peer)
                        .await
                        .expect("acknowledge BYE");
                    break;
                }
                method => panic!("unexpected dialog request: {method}"),
            }
        }
        tokio::time::timeout(Duration::from_secs(5), end)
            .await
            .expect("bounded cleanup deadline")
            .expect("end task")
            .expect("cleanup");
        assert!(adapter.outbound_routes.is_empty());
        assert!(adapter.streams_cache.is_empty());
        assert!(adapter.by_connection.is_empty());
        assert!(adapter.by_session.is_empty());
        assert!(coordinator.list_sessions().await.is_empty());
        adapter.drain().await.expect("adapter drain");
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn post_send_activation_cancel_emits_one_legal_cancel_then_forces_local_reclaim() {
        use rvoip_sip_core::types::headers::HeaderAccess;
        use rvoip_sip_core::{parse_message, Message as SipMessage, Method, StatusCode};
        use rvoip_sip_dialog::transaction::utils::response_builders::create_response;

        let capture = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("capture UAS");
        let target = capture.local_addr().expect("capture address");
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("cancel-compensation", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let mut events = adapter
            .try_subscribe_atomic_events()
            .expect("atomic event receiver");
        for _ in 0..SIP_ADAPTER_EVENT_CAPACITY {
            adapter
                .out_tx
                .try_send(OrchestratorAdapterEvent::Public(AdapterEvent::Native {
                    kind: "cancel-test-filler",
                    detail: String::new(),
                }))
                .expect("fill operational event queue");
        }

        let prepared = ConnectionAdapter::originate(
            adapter.as_ref(),
            OriginateRequest::new(
                CoreSessionId::new(),
                ParticipantId::new(),
                format!("sip:target@{target}"),
                Direction::Outbound,
                CapabilityDescriptor::default(),
            )
            .with_transport(Transport::Sip),
        )
        .await
        .expect("prepared route");
        let connection_id = prepared.connection.id.clone();
        let route = adapter
            .outbound_routes
            .get(&connection_id)
            .map(|entry| Arc::clone(entry.value()))
            .expect("retained route");
        assert_eq!(
            route.stage_event(AdapterEvent::Connected {
                connection_id: connection_id.clone(),
            }),
            SipRouteStageDisposition::Retained
        );

        let activation_adapter = Arc::clone(&adapter);
        let activation_connection = connection_id.clone();
        let activation = tokio::spawn(async move {
            ConnectionAdapter::activate_outbound_with_receipt(
                activation_adapter.as_ref(),
                activation_connection,
            )
            .await
        });

        let mut packet = [0u8; 16_384];
        let (invite_bytes, uac) =
            tokio::time::timeout(Duration::from_secs(5), capture.recv_from(&mut packet))
                .await
                .expect("INVITE deadline")
                .expect("INVITE datagram");
        let SipMessage::Request(invite) =
            parse_message(&packet[..invite_bytes]).expect("parse INVITE")
        else {
            panic!("expected INVITE request")
        };
        assert_eq!(invite.method(), Method::Invite);
        let invite_call_id = invite.call_id().expect("INVITE Call-ID").value();
        let invite_cseq = invite.cseq().expect("INVITE CSeq").sequence();
        let invite_uri = invite.uri().to_string();
        let invite_from = invite
            .raw_header_value(&HeaderName::From)
            .expect("INVITE From");
        let invite_to = invite.raw_header_value(&HeaderName::To).expect("INVITE To");
        let invite_via = invite
            .raw_header_value(&HeaderName::Via)
            .expect("INVITE Via");

        let ringing = create_response(&invite, StatusCode::Ringing);
        capture
            .send_to(&SipMessage::Response(ringing).to_bytes(), uac)
            .await
            .expect("send provisional response");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let (phase, wire) = {
                    let state = route
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    (state.phase, state.wire)
                };
                let ringing = matches!(
                    coordinator.get_state(&route.session_id).await,
                    Ok(CallState::Ringing | CallState::EarlyMedia)
                );
                if phase == SipOutboundRoutePhase::Flushing
                    && wire == SipOutboundWireState::Sent
                    && ringing
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("activation reached post-send flushing phase");

        let blocked_terminal_publish = Arc::new(AtomicBool::new(false));
        coordinator
            .global_coordinator
            .register_handler(
                crate::adapters::SESSION_TO_APP_CHANNEL,
                BlockingTerminalAppHandler {
                    entered: Arc::clone(&blocked_terminal_publish),
                },
            )
            .await
            .expect("install blocked terminal app publisher");

        let end_adapter = Arc::clone(&adapter);
        let end_connection = connection_id.clone();
        let end = tokio::spawn(async move {
            ConnectionAdapter::end(end_adapter.as_ref(), end_connection, EndReason::Cancelled).await
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            while !*route.cancel.borrow() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("route cancellation became visible");
        for _ in 0..SIP_ADAPTER_EVENT_CAPACITY {
            assert!(matches!(
                events.recv().await,
                Some(OrchestratorAdapterEvent::Public(AdapterEvent::Native {
                    kind: "cancel-test-filler",
                    ..
                }))
            ));
        }

        let cancel = loop {
            let (bytes, peer) =
                tokio::time::timeout(Duration::from_secs(5), capture.recv_from(&mut packet))
                    .await
                    .expect("compensation deadline")
                    .expect("compensation datagram");
            let SipMessage::Request(request) =
                parse_message(&packet[..bytes]).expect("parse compensation request")
            else {
                continue;
            };
            if request.method() == Method::Cancel {
                let ok = create_response(&request, StatusCode::Ok);
                capture
                    .send_to(&SipMessage::Response(ok).to_bytes(), peer)
                    .await
                    .expect("acknowledge CANCEL transaction");
                break request;
            }
            assert_ne!(
                request.method(),
                Method::Bye,
                "a provisional INVITE must be compensated with CANCEL, not BYE"
            );
        };
        assert_eq!(
            cancel.call_id().expect("CANCEL Call-ID").value(),
            invite_call_id
        );
        assert_eq!(cancel.cseq().expect("CANCEL CSeq").sequence(), invite_cseq);
        assert_eq!(
            *cancel.cseq().expect("CANCEL CSeq").method(),
            Method::Cancel
        );
        assert_eq!(cancel.uri().to_string(), invite_uri);
        assert_eq!(
            cancel.raw_header_value(&HeaderName::From).as_deref(),
            Some(invite_from.as_str())
        );
        assert_eq!(
            cancel.raw_header_value(&HeaderName::To).as_deref(),
            Some(invite_to.as_str())
        );
        assert_eq!(
            cancel.raw_header_value(&HeaderName::Via).as_deref(),
            Some(invite_via.as_str()),
            "CANCEL must reuse the INVITE client transaction branch"
        );

        assert!(
            activation.await.expect("activation task").is_err(),
            "post-send cancellation withholds the activation receipt"
        );
        tokio::time::timeout(Duration::from_secs(8), end)
            .await
            .expect("bounded forced cleanup deadline")
            .expect("end task")
            .expect("forced local cleanup");
        assert!(adapter.outbound_routes.is_empty());
        assert!(adapter.streams_cache.is_empty());
        assert!(adapter.by_connection.is_empty());
        assert!(adapter.by_session.is_empty());
        assert!(coordinator.list_sessions().await.is_empty());
        assert!(
            blocked_terminal_publish.load(Ordering::Acquire),
            "forced reclaim must be exercised after terminal publication blocks"
        );

        let duplicate_teardown = tokio::time::timeout(Duration::from_millis(1_100), async {
            loop {
                let (bytes, _) = capture.recv_from(&mut packet).await.expect("capture");
                if let Ok(SipMessage::Request(request)) = parse_message(&packet[..bytes]) {
                    if matches!(request.method(), Method::Cancel | Method::Bye) {
                        return request.method().clone();
                    }
                }
            }
        })
        .await;
        assert!(
            duplicate_teardown.is_err(),
            "compensation emitted a duplicate CANCEL/BYE beyond SIP T1"
        );

        adapter.drain().await.expect("adapter drain");
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn active_outbound_end_emits_one_legal_bye_and_reclaims_route() {
        use rvoip_sip_core::types::headers::HeaderAccess;
        use rvoip_sip_core::{parse_message, Message as SipMessage, Method, StatusCode};
        use rvoip_sip_dialog::transaction::utils::response_builders::create_response;

        let capture = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("capture UAS");
        let target = capture.local_addr().expect("capture address");
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("bye-compensation", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let prepared = ConnectionAdapter::originate(
            adapter.as_ref(),
            OriginateRequest::new(
                CoreSessionId::new(),
                ParticipantId::new(),
                format!("sip:target@{target}"),
                Direction::Outbound,
                CapabilityDescriptor::default(),
            )
            .with_transport(Transport::Sip),
        )
        .await
        .expect("prepared route");
        let connection_id = prepared.connection.id.clone();
        let outbound_session_id = adapter
            .outbound_routes
            .get(&connection_id)
            .expect("prepared outbound route")
            .session_id
            .clone();
        let activation_adapter = Arc::clone(&adapter);
        let activation_connection = connection_id.clone();
        let activation = tokio::spawn(async move {
            ConnectionAdapter::activate_outbound_with_receipt(
                activation_adapter.as_ref(),
                activation_connection,
            )
            .await
        });

        let mut packet = [0u8; 16_384];
        let (invite_bytes, uac) =
            tokio::time::timeout(Duration::from_secs(5), capture.recv_from(&mut packet))
                .await
                .expect("INVITE deadline")
                .expect("INVITE datagram");
        let SipMessage::Request(invite) =
            parse_message(&packet[..invite_bytes]).expect("parse INVITE")
        else {
            panic!("expected INVITE request")
        };
        assert_eq!(invite.method(), Method::Invite);
        let invite_call_id = invite.call_id().expect("INVITE Call-ID").value();
        let invite_cseq = invite.cseq().expect("INVITE CSeq").sequence();
        let invite_from = invite
            .raw_header_value(&HeaderName::From)
            .expect("INVITE From");
        let contact_uri = format!("sip:target@{target}");

        let mut accepted = create_response(&invite, StatusCode::Ok);
        if let Some(TypedHeader::To(to)) = accepted
            .headers
            .iter_mut()
            .find(|header| matches!(header, TypedHeader::To(_)))
        {
            to.set_tag("adapter-bye-capture-uas");
        }
        accepted.headers.push(TypedHeader::Other(
            HeaderName::Contact,
            HeaderValue::Raw(format!("<{contact_uri}>").into_bytes()),
        ));
        accepted.headers.push(TypedHeader::ContentType(
            rvoip_sip_core::types::ContentType::sdp(),
        ));
        accepted.body = bytes::Bytes::from(format!(
            "v=0\r\no=capture 1 1 IN IP4 127.0.0.1\r\ns=bye-compensation\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio {} RTP/AVP 8 101\r\na=rtpmap:8 PCMA/8000\r\na=rtpmap:101 telephone-event/8000\r\na=fmtp:101 0-15\r\na=sendrecv\r\n",
            target.port()
        ));
        accepted
            .headers
            .retain(|header| !matches!(header, TypedHeader::ContentLength(_)));
        accepted.headers.push(TypedHeader::ContentLength(
            rvoip_sip_core::types::ContentLength::new(accepted.body.len() as u32),
        ));
        let accepted_to = accepted
            .raw_header_value(&HeaderName::To)
            .expect("accepted To");
        capture
            .send_to(&SipMessage::Response(accepted).to_bytes(), uac)
            .await
            .expect("accept INVITE");
        tokio::time::timeout(Duration::from_secs(5), activation)
            .await
            .expect("activation deadline")
            .expect("activation task")
            .expect("activation receipt");
        assert_eq!(
            coordinator
                .get_state(&outbound_session_id)
                .await
                .expect("activated SIP session state"),
            CallState::Active,
            "a successful SIP activation receipt must linearize after the exact session is Active"
        );

        let end_adapter = Arc::clone(&adapter);
        let end_connection = connection_id.clone();
        let end = tokio::spawn(async move {
            ConnectionAdapter::end(end_adapter.as_ref(), end_connection, EndReason::Normal).await
        });
        let (bye, bye_peer) = loop {
            let (bytes, peer) =
                tokio::time::timeout(Duration::from_secs(5), capture.recv_from(&mut packet))
                    .await
                    .expect("BYE deadline")
                    .expect("dialog datagram");
            let SipMessage::Request(request) =
                parse_message(&packet[..bytes]).expect("parse dialog request")
            else {
                continue;
            };
            match request.method() {
                Method::Ack => continue,
                Method::Bye => break (request, peer),
                Method::Cancel => panic!("an established dialog must use BYE, not CANCEL"),
                method => panic!("unexpected dialog request: {method}"),
            }
        };

        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            !end.is_finished(),
            "adapter end acknowledged established SIP teardown before the peer's final BYE response"
        );
        let ok = create_response(&bye, StatusCode::Ok);
        capture
            .send_to(&SipMessage::Response(ok).to_bytes(), bye_peer)
            .await
            .expect("acknowledge BYE transaction");

        assert_eq!(bye.call_id().expect("BYE Call-ID").value(), invite_call_id);
        assert_eq!(*bye.cseq().expect("BYE CSeq").method(), Method::Bye);
        assert!(
            bye.cseq().expect("BYE CSeq").sequence() > invite_cseq,
            "BYE must advance the dialog CSeq"
        );
        assert_eq!(bye.uri().to_string(), contact_uri);
        assert_eq!(
            bye.raw_header_value(&HeaderName::From).as_deref(),
            Some(invite_from.as_str())
        );
        assert_eq!(
            bye.raw_header_value(&HeaderName::To).as_deref(),
            Some(accepted_to.as_str())
        );

        tokio::time::timeout(Duration::from_secs(5), end)
            .await
            .expect("bounded BYE cleanup deadline")
            .expect("end task")
            .expect("BYE cleanup");
        assert!(adapter.outbound_routes.is_empty());
        assert!(adapter.streams_cache.is_empty());
        assert!(adapter.by_connection.is_empty());
        assert!(adapter.by_session.is_empty());
        assert!(coordinator.list_sessions().await.is_empty());

        let duplicate_teardown = tokio::time::timeout(Duration::from_millis(1_100), async {
            loop {
                let (bytes, _) = capture.recv_from(&mut packet).await.expect("capture");
                if let Ok(SipMessage::Request(request)) = parse_message(&packet[..bytes]) {
                    if matches!(request.method(), Method::Cancel | Method::Bye) {
                        return request.method().clone();
                    }
                }
            }
        })
        .await;
        assert!(
            duplicate_teardown.is_err(),
            "established teardown emitted a duplicate CANCEL/BYE beyond SIP T1"
        );

        adapter.drain().await.expect("adapter drain");
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn active_outbound_end_reclaims_locally_but_fails_when_bye_is_unanswered() {
        use rvoip_sip_core::{parse_message, Message as SipMessage, Method, StatusCode};
        use rvoip_sip_dialog::transaction::utils::response_builders::create_response;

        let capture = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("capture UAS");
        let target = capture.local_addr().expect("capture address");
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("bye-timeout", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let prepared = ConnectionAdapter::originate(
            adapter.as_ref(),
            OriginateRequest::new(
                CoreSessionId::new(),
                ParticipantId::new(),
                format!("sip:target@{target}"),
                Direction::Outbound,
                CapabilityDescriptor::default(),
            )
            .with_transport(Transport::Sip),
        )
        .await
        .expect("prepared route");
        let connection_id = prepared.connection.id.clone();
        let activation_adapter = Arc::clone(&adapter);
        let activation_connection = connection_id.clone();
        let activation = tokio::spawn(async move {
            ConnectionAdapter::activate_outbound_with_receipt(
                activation_adapter.as_ref(),
                activation_connection,
            )
            .await
        });

        let mut packet = [0u8; 16_384];
        let (invite_bytes, uac) =
            tokio::time::timeout(Duration::from_secs(5), capture.recv_from(&mut packet))
                .await
                .expect("INVITE deadline")
                .expect("INVITE datagram");
        let SipMessage::Request(invite) =
            parse_message(&packet[..invite_bytes]).expect("parse INVITE")
        else {
            panic!("expected INVITE request")
        };
        let mut accepted = create_response(&invite, StatusCode::Ok);
        if let Some(TypedHeader::To(to)) = accepted
            .headers
            .iter_mut()
            .find(|header| matches!(header, TypedHeader::To(_)))
        {
            to.set_tag("adapter-bye-timeout-uas");
        }
        accepted.headers.push(TypedHeader::Other(
            HeaderName::Contact,
            HeaderValue::Raw(format!("<sip:target@{target}>").into_bytes()),
        ));
        accepted.headers.push(TypedHeader::ContentType(
            rvoip_sip_core::types::ContentType::sdp(),
        ));
        accepted.body = bytes::Bytes::from(format!(
            "v=0\r\no=capture 1 1 IN IP4 127.0.0.1\r\ns=bye-timeout\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio {} RTP/AVP 8 101\r\na=rtpmap:8 PCMA/8000\r\na=rtpmap:101 telephone-event/8000\r\na=fmtp:101 0-15\r\na=sendrecv\r\n",
            target.port()
        ));
        accepted
            .headers
            .retain(|header| !matches!(header, TypedHeader::ContentLength(_)));
        accepted.headers.push(TypedHeader::ContentLength(
            rvoip_sip_core::types::ContentLength::new(accepted.body.len() as u32),
        ));
        capture
            .send_to(&SipMessage::Response(accepted).to_bytes(), uac)
            .await
            .expect("accept INVITE");
        tokio::time::timeout(Duration::from_secs(5), activation)
            .await
            .expect("activation deadline")
            .expect("activation task")
            .expect("activation receipt");

        let end_adapter = Arc::clone(&adapter);
        let end_connection = connection_id.clone();
        let end = tokio::spawn(async move {
            ConnectionAdapter::end(end_adapter.as_ref(), end_connection, EndReason::Normal).await
        });
        let first_bye = loop {
            let (bytes, _) =
                tokio::time::timeout(Duration::from_secs(5), capture.recv_from(&mut packet))
                    .await
                    .expect("BYE deadline")
                    .expect("dialog datagram");
            let SipMessage::Request(request) =
                parse_message(&packet[..bytes]).expect("parse dialog request")
            else {
                continue;
            };
            match request.method() {
                Method::Ack => continue,
                Method::Bye => break request,
                method => panic!("unexpected dialog request: {method}"),
            }
        };
        let bye_call_id = first_bye.call_id().expect("BYE Call-ID").value();
        let bye_cseq = first_bye.cseq().expect("BYE CSeq").sequence();

        let error = tokio::time::timeout(Duration::from_secs(5), end)
            .await
            .expect("bounded BYE timeout cleanup")
            .expect("end task")
            .expect_err("unanswered BYE must not acknowledge transport teardown");
        assert!(matches!(error, RvoipError::Adapter(_)));
        assert!(!adapter.is_connection_live(&connection_id));
        assert!(adapter.outbound_routes.is_empty());
        assert!(adapter.streams_cache.is_empty());
        assert!(adapter.by_connection.is_empty());
        assert!(adapter.by_session.is_empty());
        assert!(coordinator.list_sessions().await.is_empty());

        // UDP retransmissions are legal, but timeout cleanup must not author a
        // second BYE transaction with a different dialog CSeq or Call-ID.
        while let Ok(Ok((bytes, _))) =
            tokio::time::timeout(Duration::from_millis(150), capture.recv_from(&mut packet)).await
        {
            let Ok(SipMessage::Request(request)) = parse_message(&packet[..bytes]) else {
                continue;
            };
            if request.method() == Method::Bye {
                assert_eq!(
                    request.call_id().expect("retry BYE Call-ID").value(),
                    bye_call_id
                );
                assert_eq!(request.cseq().expect("retry BYE CSeq").sequence(), bye_cseq);
            }
        }

        adapter.drain().await.expect("adapter drain");
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn active_outbound_end_reclaims_locally_but_fails_when_bye_is_rejected() {
        use rvoip_sip_core::{parse_message, Message as SipMessage, Method, StatusCode};
        use rvoip_sip_dialog::transaction::utils::response_builders::create_response;

        let capture = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("capture UAS");
        let target = capture.local_addr().expect("capture address");
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("bye-rejected", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let prepared = ConnectionAdapter::originate(
            adapter.as_ref(),
            OriginateRequest::new(
                CoreSessionId::new(),
                ParticipantId::new(),
                format!("sip:target@{target}"),
                Direction::Outbound,
                CapabilityDescriptor::default(),
            )
            .with_transport(Transport::Sip),
        )
        .await
        .expect("prepared route");
        let connection_id = prepared.connection.id.clone();
        let activation_adapter = Arc::clone(&adapter);
        let activation_connection = connection_id.clone();
        let activation = tokio::spawn(async move {
            ConnectionAdapter::activate_outbound_with_receipt(
                activation_adapter.as_ref(),
                activation_connection,
            )
            .await
        });

        let mut packet = [0u8; 16_384];
        let (invite_bytes, uac) =
            tokio::time::timeout(Duration::from_secs(5), capture.recv_from(&mut packet))
                .await
                .expect("INVITE deadline")
                .expect("INVITE datagram");
        let SipMessage::Request(invite) =
            parse_message(&packet[..invite_bytes]).expect("parse INVITE")
        else {
            panic!("expected INVITE request")
        };
        let mut accepted = create_response(&invite, StatusCode::Ok);
        if let Some(TypedHeader::To(to)) = accepted
            .headers
            .iter_mut()
            .find(|header| matches!(header, TypedHeader::To(_)))
        {
            to.set_tag("adapter-bye-rejected-uas");
        }
        accepted.headers.push(TypedHeader::Other(
            HeaderName::Contact,
            HeaderValue::Raw(format!("<sip:target@{target}>").into_bytes()),
        ));
        accepted.headers.push(TypedHeader::ContentType(
            rvoip_sip_core::types::ContentType::sdp(),
        ));
        accepted.body = bytes::Bytes::from(format!(
            "v=0\r\no=capture 1 1 IN IP4 127.0.0.1\r\ns=bye-rejected\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio {} RTP/AVP 8 101\r\na=rtpmap:8 PCMA/8000\r\na=rtpmap:101 telephone-event/8000\r\na=fmtp:101 0-15\r\na=sendrecv\r\n",
            target.port()
        ));
        accepted
            .headers
            .retain(|header| !matches!(header, TypedHeader::ContentLength(_)));
        accepted.headers.push(TypedHeader::ContentLength(
            rvoip_sip_core::types::ContentLength::new(accepted.body.len() as u32),
        ));
        capture
            .send_to(&SipMessage::Response(accepted).to_bytes(), uac)
            .await
            .expect("accept INVITE");
        tokio::time::timeout(Duration::from_secs(5), activation)
            .await
            .expect("activation deadline")
            .expect("activation task")
            .expect("activation receipt");

        let end_adapter = Arc::clone(&adapter);
        let end_connection = connection_id.clone();
        let end = tokio::spawn(async move {
            ConnectionAdapter::end(end_adapter.as_ref(), end_connection, EndReason::Normal).await
        });
        let (first_bye, bye_peer) = loop {
            let (bytes, peer) =
                tokio::time::timeout(Duration::from_secs(5), capture.recv_from(&mut packet))
                    .await
                    .expect("BYE deadline")
                    .expect("dialog datagram");
            let SipMessage::Request(request) =
                parse_message(&packet[..bytes]).expect("parse dialog request")
            else {
                continue;
            };
            match request.method() {
                Method::Ack => continue,
                Method::Bye => break (request, peer),
                method => panic!("unexpected dialog request: {method}"),
            }
        };
        let bye_call_id = first_bye.call_id().expect("BYE Call-ID").value();
        let bye_cseq = first_bye.cseq().expect("BYE CSeq").sequence();
        let rejected = create_response(&first_bye, StatusCode::ServerInternalError);
        capture
            .send_to(&SipMessage::Response(rejected).to_bytes(), bye_peer)
            .await
            .expect("reject BYE transaction");

        let error = tokio::time::timeout(Duration::from_secs(5), end)
            .await
            .expect("bounded rejected-BYE cleanup")
            .expect("end task")
            .expect_err("non-success BYE response must not acknowledge transport teardown");
        assert!(matches!(error, RvoipError::Adapter(_)));
        assert!(!adapter.is_connection_live(&connection_id));
        assert!(adapter.outbound_routes.is_empty());
        assert!(adapter.streams_cache.is_empty());
        assert!(adapter.by_connection.is_empty());
        assert!(adapter.by_session.is_empty());
        assert!(coordinator.list_sessions().await.is_empty());

        // A rejected transaction is terminal. Cleanup may observe a queued
        // retransmission, but it must never author a second BYE transaction.
        while let Ok(Ok((bytes, _))) =
            tokio::time::timeout(Duration::from_millis(150), capture.recv_from(&mut packet)).await
        {
            let Ok(SipMessage::Request(request)) = parse_message(&packet[..bytes]) else {
                continue;
            };
            if request.method() == Method::Bye {
                assert_eq!(
                    request.call_id().expect("retry BYE Call-ID").value(),
                    bye_call_id
                );
                assert_eq!(request.cseq().expect("retry BYE CSeq").sequence(), bye_cseq);
            }
        }

        adapter.drain().await.expect("adapter drain");
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    #[tokio::test]
    async fn stream_cache_insert_and_retirement_are_atomic_under_race() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("cache-race", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");

        for _ in 0..100 {
            let session_id = SessionId::new();
            let handle = admit_test_session(&coordinator, &session_id).await;
            let epoch = adapter
                .ensure_mapped_epoch(session_id.clone())
                .expect("admit mapping");
            let connection_id = epoch.connection_id.clone();
            let gate = Arc::new(tokio::sync::Barrier::new(3));
            let insert_adapter = Arc::clone(&adapter);
            let insert_connection = connection_id.clone();
            let insert_gate = Arc::clone(&gate);
            let insert = tokio::spawn(async move {
                insert_gate.wait().await;
                insert_adapter.get_or_insert_dormant_stream(&insert_connection, Direction::Inbound)
            });
            let retire_adapter = Arc::clone(&adapter);
            let retire_epoch = epoch.clone();
            let retire_gate = Arc::clone(&gate);
            let retire = tokio::spawn(async move {
                retire_gate.wait().await;
                retire_adapter.forget_epoch(&retire_epoch)
            });
            gate.wait().await;
            let _ = insert.await.expect("insert task");
            assert!(retire.await.expect("retire task"));

            assert!(!adapter.by_session.contains_key(&session_id));
            assert!(!adapter.by_connection.contains_key(&connection_id));
            assert!(!adapter.streams_cache.contains_key(&connection_id));
            retire_test_session(&coordinator, &handle).await;
        }

        drop(adapter);
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    #[tokio::test]
    async fn cached_stream_direction_is_immutable() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("cache-direction", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let session_id = SessionId::new();
        let handle = admit_test_session(&coordinator, &session_id).await;
        let epoch = adapter
            .ensure_mapped_epoch(session_id.clone())
            .expect("admit mapping");
        let connection_id = epoch.connection_id.clone();
        let inbound = adapter
            .get_or_insert_dormant_stream(&connection_id, Direction::Inbound)
            .expect("inbound stream");
        assert!(adapter
            .get_or_insert_dormant_stream(&connection_id, Direction::Outbound)
            .is_none());
        let cached = adapter
            .streams_cache
            .get(&connection_id)
            .map(|entry| Arc::clone(entry.value()))
            .expect("stable cache");
        assert!(Arc::ptr_eq(&inbound, &cached));

        assert!(adapter.forget_epoch(&epoch));
        retire_test_session(&coordinator, &handle).await;
        drop(adapter);
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    #[tokio::test]
    async fn inbound_media_bind_failure_retires_route_and_delivers_terminal() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("media-bind-failure", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let mut events = adapter
            .try_subscribe_atomic_events()
            .expect("atomic events");
        let session_id = SessionId::new();
        let handle = admit_test_session(&coordinator, &session_id).await;
        let connection_id = adapter
            .ensure_mapped(session_id.clone())
            .expect("admit mapping");
        // Reproduce the real race this supervisor protects: signaling admitted
        // an exact route, then the authoritative session retired before the
        // independently retained media bind started. Keeping the adapter epoch
        // mapped here lets the failed bind prove exact retirement and terminal
        // delivery without relying on an invalid, never-admitted fixture.
        retire_test_session(&coordinator, &handle).await;
        let _connection = adapter
            .build_connection(connection_id.clone(), Direction::Inbound)
            .await;

        let terminal = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("bounded media cleanup")
            .expect("terminal event");
        assert!(matches!(
            terminal,
            OrchestratorAdapterEvent::Public(AdapterEvent::Failed { connection_id: id, .. })
                if id == connection_id
        ));
        assert!(!adapter.by_session.contains_key(&session_id));
        assert!(!adapter.by_connection.contains_key(&connection_id));
        assert!(!adapter.streams_cache.contains_key(&connection_id));

        drop(adapter);
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    /// `Connected` tells the orchestrator the connection's media can be
    /// written. An inbound ACK establishes SIP signaling independently of the
    /// stream's media bind, so a slow bind must hold `Connected` back rather
    /// than let the first frame written on it be refused.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn inbound_connected_waits_for_writable_media_after_ack() {
        let (coordinator, port) = crate::test_ports::coordinator_on_free_udp_port(|port| {
            ApiConfig::local("connected-after-media-bind", port)
        })
        .await;
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        // Hold the bind of the stream the next inbound connection caches, so
        // the ACK reliably establishes signaling before media is bound.
        let delayed = crate::media_stream::SipMediaStream::dormant_deferred(Direction::Inbound);
        let bind_gate = delayed.pause_bind_for_test().await;
        *adapter.next_test_stream.lock().unwrap() = Some(Arc::clone(&delayed));
        let mut events = adapter
            .try_subscribe_atomic_events()
            .expect("atomic events");
        let caller = UnifiedCoordinator::new(ApiConfig::local("connected-after-media-caller", 0))
            .await
            .expect("caller");
        let caller_session = caller
            .invite(None, format!("sip:callee@127.0.0.1:{port}"))
            .send()
            .await
            .expect("INVITE");
        let connection_id = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(OrchestratorAdapterEvent::Public(AdapterEvent::InboundConnection {
                    connection,
                })) = events.recv().await
                {
                    break connection.id.clone();
                }
            }
        })
        .await
        .expect("inbound INVITE published");
        assert!(Arc::ptr_eq(
            adapter.streams_cache.get(&connection_id).unwrap().value(),
            &delayed
        ));
        let session_id = adapter.lookup_session(&connection_id).expect("session");
        let accepting_adapter = Arc::clone(&adapter);
        let accepting_connection = connection_id.clone();
        let mut accept = tokio::spawn(async move {
            ConnectionAdapter::accept(accepting_adapter.as_ref(), accepting_connection).await
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while coordinator.get_state(&session_id).await.ok() != Some(CallState::Active) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the ACK establishes signaling while media is still unbound");

        // A consumer writes its first frame as soon as it sees Connected.
        let first_frame = || rvoip_core::stream::MediaFrame {
            stream_id: rvoip_core::ids::StreamId::new(),
            kind: rvoip_core::stream::StreamKind::Audio,
            payload: bytes::Bytes::from(vec![0xd5; 160]),
            timestamp_rtp: 0,
            captured_at: chrono::Utc::now(),
            payload_type: Some(8),
        };
        let write_on_connected = |event: Option<OrchestratorAdapterEvent>| match event {
            Some(OrchestratorAdapterEvent::Public(AdapterEvent::Connected {
                connection_id: connected,
            })) if connected == connection_id => Some(
                delayed
                    .try_frames_out()
                    .map_err(|error| error.to_string())
                    .and_then(|frames| {
                        frames
                            .try_send(first_frame())
                            .map_err(|error| error.to_string())
                    }),
            ),
            _ => None,
        };
        let early = tokio::time::timeout(Duration::from_millis(200), async {
            loop {
                if let Some(write) = write_on_connected(events.recv().await) {
                    break write;
                }
            }
        })
        .await
        .ok();
        let accepted_before_bind = tokio::time::timeout(Duration::from_millis(1), &mut accept)
            .await
            .is_ok();

        drop(bind_gate);
        let first_write = match early {
            Some(write) => write,
            None => tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(write) = write_on_connected(events.recv().await) {
                        break write;
                    }
                }
            })
            .await
            .expect("Connected after media bind"),
        };
        if !accepted_before_bind {
            tokio::time::timeout(Duration::from_secs(5), accept)
                .await
                .expect("accept completes once media is bound")
                .expect("accept task")
                .expect("accept");
        }

        caller.hangup(&caller_session).await.expect("caller hangup");
        adapter.drain().await.expect("adapter drain");
        caller
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("caller shutdown");
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");

        assert!(
            !accepted_before_bind,
            "accept completed after the ACK while its media stream was still unbound"
        );
        assert_eq!(
            first_write,
            Ok(()),
            "the first frame written on Connected must be accepted"
        );
    }

    #[test]
    fn policy_is_explicit_and_hard_denies_routing_auth_and_identity_headers() {
        let policy = SipInboundContextPolicy::new(["X-Correlation-Id", "X-App-Context"])
            .expect("safe application-extension allowlist");
        assert_eq!(policy.allowed_header_count(), 2);

        for forbidden in [
            "Via",
            "Route",
            "Call-ID",
            "Authorization",
            "Identity",
            "P-Asserted-Identity",
            "Proxy-Require",
            "Refer-To",
            "RAck",
            "RSeq",
            "In-Reply-To",
            "Session-Expires",
            "Min-SE",
            "Event",
            "Subscription-State",
            "SIP-ETag",
            "SIP-If-Match",
            "Replaces",
            "Join",
            "Target-Dialog",
            "X-Bridgefu-Tenant-Id",
            "X-Bridgefu-Call-Id",
            "X-Bridgefu-Correlation-Id",
            "X-Bridgefu",
            "X-Rvoip-Route",
            "X-Rvoip",
            "X-",
        ] {
            assert!(
                matches!(
                    SipInboundContextPolicy::new([forbidden]),
                    Err(SipInboundContextPolicyError::ForbiddenHeaderName)
                ),
                "{forbidden} must remain impossible to expose"
            );
        }
        assert!(matches!(
            SipInboundContextPolicy::new(["bad\r\nname"]),
            Err(SipInboundContextPolicyError::InvalidHeaderName)
        ));
        assert!(matches!(
            SipInboundContextPolicy::new(["bad header"]),
            Err(SipInboundContextPolicyError::InvalidHeaderName)
        ));
        let base = SipInboundContextPolicy::default();
        for forbidden in [
            "P-Asserted-Identity",
            "P-Preferred-Identity",
            "Via",
            "X-Private",
        ] {
            assert!(matches!(
                base.clone().with_trusted_private_headers([forbidden]),
                Err(SipInboundContextPolicyError::ForbiddenHeaderName)
            ));
        }
        let trusted = base
            .with_trusted_private_headers(["P-Charging-Vector"])
            .expect("explicit private-header allowlist");
        assert_eq!(trusted.trusted_private_header_count(), 1);
    }

    #[test]
    fn request_uri_user_and_allowlisted_duplicate_headers_are_captured_once() {
        let policy = SipInboundContextPolicy::new(["x-correlation-id"]).unwrap();
        let session_id = SessionId::new();
        let connection_id = ConnectionId::new();
        let principal = principal("tenant-a");
        let initial_observation = observation(
            session_id.clone(),
            "attach-secret-a",
            &["first", "second"],
            Some(principal.clone()),
        );
        let pending = policy
            .capture(&initial_observation)
            .unwrap()
            .expect("authenticated context");

        let store = SipInboundContextStore::default();
        assert!(store.observe(session_id.clone(), Some(principal.clone()), Some(pending)));
        assert!(matches!(
            store.bind(&session_id, &connection_id),
            SipInboundBinding::Observed(Some(bound))
                if bound.tenant.as_deref() == Some("tenant-a")
        ));

        let context = store.take(&connection_id).expect("first take");
        assert!(context.is_bound_to(&connection_id, Transport::Sip, &principal));
        assert_eq!(
            context.routing_hint().unwrap().expose_secret(),
            "attach-secret-a"
        );
        assert_eq!(
            context
                .metadata()
                .values("X-Correlation-Id")
                .collect::<Vec<_>>(),
            vec!["first", "second"]
        );
        assert!(context.metadata().values("X-Unlisted").next().is_none());
        assert!(
            store.take(&connection_id).is_none(),
            "context is single-take"
        );

        // A retransmitted observation plus replayed IncomingCall cannot
        // overwrite the consumed per-live-route tombstone.
        let replay_observation = observation(
            session_id.clone(),
            "attacker-replay",
            &["replacement"],
            Some(principal.clone()),
        );
        let replay = policy.capture(&replay_observation).unwrap().unwrap();
        assert!(store.observe(session_id.clone(), Some(principal), Some(replay)));
        store.bind(&session_id, &connection_id);
        assert!(store.take(&connection_id).is_none());

        store.forget(&session_id, &connection_id);
        assert!(store.take(&connection_id).is_none());
        assert_eq!(store.pending_len(), 0);
    }

    #[test]
    fn interleaved_sessions_bind_only_their_own_request_and_principal() {
        let policy = SipInboundContextPolicy::default();
        let session_a = SessionId::new();
        let session_b = SessionId::new();
        let connection_a = ConnectionId::new();
        let connection_b = ConnectionId::new();
        let principal_a = principal("tenant-a");
        let principal_b = principal("tenant-b");
        let store = SipInboundContextStore::default();

        let observation_b =
            observation(session_b.clone(), "token-b", &[], Some(principal_b.clone()));
        let pending_b = policy.capture(&observation_b).unwrap().unwrap();
        let observation_a =
            observation(session_a.clone(), "token-a", &[], Some(principal_a.clone()));
        let pending_a = policy.capture(&observation_a).unwrap().unwrap();
        assert!(store.observe(
            session_b.clone(),
            Some(principal_b.clone()),
            Some(pending_b)
        ));
        assert!(store.observe(
            session_a.clone(),
            Some(principal_a.clone()),
            Some(pending_a)
        ));

        // Bind in the opposite order from observation.
        store.bind(&session_a, &connection_a);
        store.bind(&session_b, &connection_b);
        let context_b = store.take(&connection_b).unwrap();
        let context_a = store.take(&connection_a).unwrap();
        assert_eq!(context_a.routing_hint().unwrap().expose_secret(), "token-a");
        assert_eq!(context_b.routing_hint().unwrap().expose_secret(), "token-b");
        assert!(context_a.is_bound_to(&connection_a, Transport::Sip, &principal_a));
        assert!(context_b.is_bound_to(&connection_b, Transport::Sip, &principal_b));
        assert!(!context_a.is_bound_to(&connection_a, Transport::Sip, &principal_b));
    }

    #[test]
    fn unauthenticated_invite_and_terminal_cleanup_expose_no_context() {
        let policy = SipInboundContextPolicy::default();
        let session_id = SessionId::new();
        let connection_id = ConnectionId::new();
        let anonymous = observation(session_id.clone(), "anonymous-token", &[], None);
        assert!(policy.capture(&anonymous).unwrap().is_none());

        let store = SipInboundContextStore::default();
        assert!(store.observe(session_id.clone(), None, None));
        store.bind(&session_id, &connection_id);
        assert!(store.take(&connection_id).is_none());
        store.forget(&session_id, &connection_id);
        assert!(store.take(&connection_id).is_none());
    }

    #[test]
    fn bind_rejects_tenantless_expired_and_malformed_authenticated_contexts() {
        let policy = SipInboundContextPolicy::default();

        let tenantless_session = SessionId::new();
        let tenantless_connection = ConnectionId::new();
        let tenantless = principal("");
        let tenantless_observation = observation(
            tenantless_session.clone(),
            "tenantless",
            &[],
            Some(tenantless.clone()),
        );
        let tenantless_context = policy
            .capture(&tenantless_observation)
            .expect("capture")
            .expect("authenticated context");
        let store = SipInboundContextStore::default();
        assert!(store.observe(
            tenantless_session.clone(),
            Some(tenantless),
            Some(tenantless_context)
        ));
        assert!(matches!(
            store.bind(&tenantless_session, &tenantless_connection),
            SipInboundBinding::Rejected(InboundContextError::MissingTenant)
        ));
        assert!(store.take(&tenantless_connection).is_none());

        let expired_session = SessionId::new();
        let expired_connection = ConnectionId::new();
        let mut expired = principal("tenant-a");
        expired.expires_at = Some(Utc::now() - chrono::Duration::seconds(1));
        let expired_observation = observation(
            expired_session.clone(),
            "expired",
            &[],
            Some(expired.clone()),
        );
        let expired_context = policy
            .capture(&expired_observation)
            .expect("capture")
            .expect("authenticated context");
        assert!(store.observe(
            expired_session.clone(),
            Some(expired),
            Some(expired_context)
        ));
        assert!(matches!(
            store.bind(&expired_session, &expired_connection),
            SipInboundBinding::Rejected(InboundContextError::ExpiredPrincipal)
        ));

        let malformed_session = SessionId::new();
        assert!(store.observe_rejected(
            malformed_session.clone(),
            Some(principal("tenant-a")),
            InboundContextError::RoutingHintTooLarge,
        ));
        assert!(matches!(
            store.bind(&malformed_session, &ConnectionId::new()),
            SipInboundBinding::Rejected(InboundContextError::RoutingHintTooLarge)
        ));
    }

    #[test]
    fn publication_boundary_deterministically_rechecks_expiry_after_binding() {
        let expires_at = Utc::now() + chrono::Duration::hours(1);
        let mut expiring = principal("tenant-a");
        expiring.expires_at = Some(expires_at);
        assert!(validate_sip_principal_at(
            &expiring,
            expires_at - chrono::Duration::nanoseconds(1)
        )
        .is_ok());
        assert_eq!(
            validate_sip_principal_at(&expiring, expires_at),
            Err(InboundContextError::ExpiredPrincipal)
        );
    }

    #[test]
    fn pending_observations_are_strictly_bounded_and_expire() {
        let store = SipInboundContextStore::with_pending_limits(2, Duration::from_secs(1));
        let first = SessionId::new();
        let second = SessionId::new();
        let third = SessionId::new();
        assert!(store.observe(first, Some(principal("tenant-a")), None));
        assert!(store.observe(second, Some(principal("tenant-a")), None));
        assert!(!store.observe(third.clone(), Some(principal("tenant-a")), None));
        assert_eq!(store.pending_len(), 2);
        assert!(matches!(
            store.bind(&third, &ConnectionId::new()),
            SipInboundBinding::Missing
        ));

        let expiring = SipInboundContextStore::with_pending_limits(2, Duration::from_millis(2));
        assert!(expiring.observe(SessionId::new(), Some(principal("tenant-a")), None));
        std::thread::sleep(Duration::from_millis(5));
        assert!(expiring.observe(third, Some(principal("tenant-a")), None));
        assert_eq!(expiring.pending_len(), 1);
    }

    /// Inserting while nothing can have expired never scans the pending
    /// map; once the oldest entry expires, one scan removes exactly the
    /// expired entries, as the per-insert retain did.
    #[test]
    fn pending_observations_scan_only_when_an_entry_can_have_expired() {
        let ttl = Duration::from_secs(10);
        let start = Instant::now();
        let observation = |observed_at| PendingSipInboundObservation {
            observed_at,
            principal: None,
            context: None,
            context_error: None,
        };
        let mut pending = PendingSipInboundObservations::default();
        let mut sessions = Vec::new();
        for offset in 0..100_u64 {
            let session = SessionId::new();
            assert_eq!(
                pending.purge_expired(start + Duration::from_millis(offset), ttl),
                0
            );
            pending.insert(
                session.clone(),
                observation(start + Duration::from_millis(offset)),
            );
            sessions.push(session);
        }
        assert_eq!(pending.expiry_scans, 0, "no insert scanned the map");

        // Removing the oldest keeps a conservative watermark: one extra scan
        // may run, and it finds nothing to remove.
        pending.remove(&sessions[0]);
        assert_eq!(
            pending.purge_expired(start + ttl + Duration::from_millis(1), ttl),
            0
        );
        assert_eq!(pending.len(), 99);

        // Exactly the entries older than the TTL go, matching `retain`.
        let now = start + ttl + Duration::from_millis(50);
        let expected: usize = (1..100_u64).filter(|offset| *offset < 50).count();
        assert_eq!(pending.purge_expired(now, ttl), expected);
        assert_eq!(pending.len(), 99 - expected);
        for (offset, session) in sessions.iter().enumerate().skip(1) {
            assert_eq!(pending.contains_key(session), offset >= 50);
        }
        let scans = pending.expiry_scans;
        assert_eq!(pending.purge_expired(now, ttl), 0);
        assert_eq!(
            pending.expiry_scans, scans,
            "the watermark is exact after a scan"
        );

        for session in &sessions {
            pending.remove(session);
        }
        assert_eq!(pending.oldest_observed_at, None);
    }

    #[tokio::test]
    async fn periodic_reaper_physically_removes_idle_expired_contexts() {
        let store = Arc::new(SipInboundContextStore::with_pending_limits(
            2,
            Duration::from_millis(2),
        ));
        assert!(store.observe(SessionId::new(), Some(principal("tenant-a")), None));
        let (cancel, cancel_rx) = watch::channel(false);
        let reaper = tokio::spawn(SipAdapter::run_pending_context_reaper(
            Arc::downgrade(&store),
            cancel_rx,
            Duration::from_millis(1),
        ));
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if store.pending_len() == 0 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("periodic reaper removes expired state without another signaling event");
        cancel.send(true).unwrap();
        reaper.await.unwrap();
    }

    #[tokio::test]
    async fn authenticated_inbound_event_is_one_bounded_queue_item() {
        let (events_tx, mut events_rx) = mpsc::channel(1);
        events_tx
            .send(OrchestratorAdapterEvent::Public(AdapterEvent::Native {
                kind: "queue-filler",
                detail: String::new(),
            }))
            .await
            .unwrap();
        let connection_id = ConnectionId::new();
        let event = OrchestratorAdapterEvent::AuthenticatedInboundConnection {
            connection: inbound_connection(connection_id.clone()),
            participant_id: "sip-peer".into(),
            principal: principal("tenant-a"),
        };
        let sender = events_tx.clone();
        let send =
            tokio::spawn(async move { SipAdapter::send_inbound_event_to(&sender, event).await });
        tokio::task::yield_now().await;
        assert!(
            !send.is_finished(),
            "full queue applies bounded backpressure"
        );
        assert!(matches!(
            events_rx.recv().await,
            Some(OrchestratorAdapterEvent::Public(
                AdapterEvent::Native { .. }
            ))
        ));
        assert!(matches!(
            events_rx.recv().await,
            Some(OrchestratorAdapterEvent::AuthenticatedInboundConnection { connection, principal, .. })
                if connection.id == connection_id && principal.tenant.as_deref() == Some("tenant-a")
        ));
        assert!(send.await.unwrap());
        assert!(matches!(
            events_rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn saturated_and_closed_terminal_queues_fallback_exactly_once() {
        let lifecycle = AdapterLifecycleSinkSlot::default();
        let sink = Arc::new(RecordingLifecycleSink {
            deliveries: AtomicUsize::new(0),
        });
        assert!(lifecycle.install(sink.clone()).is_ok());

        let (events_tx, mut events_rx) = mpsc::channel(1);
        events_tx
            .send(OrchestratorAdapterEvent::Public(AdapterEvent::Native {
                kind: "queue-filler",
                detail: String::new(),
            }))
            .await
            .unwrap();
        SipAdapter::deliver_terminal_event_to(
            &lifecycle,
            &events_tx,
            AdapterEvent::Ended {
                connection_id: ConnectionId::new(),
                reason: EndReason::Normal,
            },
            "test-full",
        )
        .await;
        assert_eq!(sink.deliveries.load(Ordering::SeqCst), 1);
        assert!(matches!(
            events_rx.recv().await,
            Some(OrchestratorAdapterEvent::Public(
                AdapterEvent::Native { .. }
            ))
        ));
        assert!(matches!(
            events_rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        drop(events_rx);
        SipAdapter::deliver_terminal_event_to(
            &lifecycle,
            &events_tx,
            AdapterEvent::Failed {
                connection_id: ConnectionId::new(),
                detail: "closed".into(),
            },
            "test-closed",
        )
        .await;
        assert_eq!(sink.deliveries.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn adapter_drop_cancels_translator_and_unregisters_weak_observer() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("adapter-drop", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        assert_eq!(coordinator.inbound_invite_observer_count(), 1);
        let weak = Arc::downgrade(&adapter);
        drop(adapter);
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if weak.upgrade().is_none() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("translator releases its weak adapter handle");
        assert_eq!(coordinator.inbound_invite_observer_count(), 0);
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    #[tokio::test]
    async fn failed_atomic_delivery_exact_retirement_suppresses_late_principal_event() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("atomic-failure", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let mut events = ConnectionAdapter::subscribe_events(adapter.as_ref());
        let session_id = SessionId::new();
        let handle = admit_test_session(&coordinator, &session_id).await;
        let epoch = adapter
            .ensure_mapped_epoch(session_id.clone())
            .expect("exact inbound route");
        adapter
            .authenticated_inbound_sessions
            .insert(session_id.clone(), ());

        adapter
            .translate_api_event(ApiEvent::IncomingCallAuthenticated {
                call_id: session_id.clone(),
                principal: principal("tenant-a"),
            })
            .await;
        assert!(
            tokio::time::timeout(Duration::from_millis(25), events.recv())
                .await
                .is_err()
        );
        assert!(adapter
            .authenticated_inbound_sessions
            .contains_key(&session_id));
        assert!(adapter.forget_epoch(&epoch));
        assert!(!adapter
            .authenticated_inbound_sessions
            .contains_key(&session_id));
        retire_test_session(&coordinator, &handle).await;

        drop(adapter);
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    /// Place an admitted UAS session in Active, map its adapter route, and
    /// take the session lane as a peer BYE transition would. The failed media
    /// owner is then started; it returns once its local hangup is queued
    /// behind that lane (observed via the lane's Arc count, no sleep).
    async fn start_failed_media_behind_peer_bye_lane(
        coordinator: &Arc<UnifiedCoordinator>,
        adapter: &Arc<SipAdapter>,
        session_id: &SessionId,
        transfer: bool,
    ) -> (
        SessionRegistryHandle,
        ConnectionId,
        tokio::sync::OwnedMutexGuard<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let handle = admit_test_session(coordinator, session_id).await;
        let store = Arc::clone(&coordinator.helpers.state_machine.store);
        store
            .update_session_exact_with(&handle, None, |session| {
                session.call_state = CallState::Active;
            })
            .expect("place failed-media session in Active");
        let epoch = adapter
            .ensure_mapped_epoch(session_id.clone())
            .expect("failed-media route");
        let connection_id = epoch.connection_id.clone();
        if transfer {
            adapter
                .reserve_transfer_attempt(&connection_id, None)
                .expect("transfer reservation");
        }
        let lane = store
            .state_machine_lane_exact(&handle)
            .expect("failed-media exact state-machine lane");
        let peer_bye = Arc::clone(&lane).lock_owned().await;
        let idle_lane_refs = Arc::strong_count(&lane);
        let media_owner = tokio::spawn({
            let adapter = Arc::clone(adapter);
            let coordinator = Arc::clone(coordinator);
            async move { adapter.terminate_failed_media(&epoch, coordinator).await }
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while Arc::strong_count(&lane) == idle_lane_refs {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("failed-media hangup queued behind the peer BYE lane");
        (handle, connection_id, peer_bye, media_owner)
    }

    /// A peer BYE's CleanupMedia fails the media pump while the BYE still
    /// holds the session lane. The failed-media owner claims the route (so the
    /// session layer's `CallEnded` is handed to it) and its local hangup meets
    /// Terminated with no transition. That is a normal remote hangup and must
    /// reach the runtime as `Ended { Normal }`, not as a media `Failed`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_media_after_peer_bye_won_the_lane_reports_a_normal_end() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("failed-media-peer-bye", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let mut events = adapter
            .try_subscribe_atomic_events()
            .expect("atomic events");
        let session_id = SessionId::from("failed-media-peer-bye-session".to_string());
        let (handle, connection_id, peer_bye, media_owner) =
            start_failed_media_behind_peer_bye_lane(&coordinator, &adapter, &session_id, false)
                .await;

        // The peer BYE commits Terminated, then releases the lane.
        coordinator
            .helpers
            .state_machine
            .store
            .update_session_exact_with(&handle, None, |session| {
                session.call_state = CallState::Terminated;
            })
            .expect("commit the peer BYE terminal state");
        drop(peer_bye);
        adapter
            .translate_api_event(ApiEvent::CallEnded {
                call_id: session_id.clone(),
                reason: "peer BYE".into(),
            })
            .await;

        let terminal = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .expect("signaling terminal is not held behind a hangup join")
            .expect("terminal event");
        assert!(
            matches!(
                &terminal,
                OrchestratorAdapterEvent::Public(AdapterEvent::Ended {
                    connection_id: id,
                    reason: EndReason::Normal,
                }) if *id == connection_id
            ),
            "a peer hangup that stopped media was reported as {terminal:?}"
        );
        tokio::time::timeout(Duration::from_secs(1), media_owner)
            .await
            .expect("failed-media owner finishes without a confirmation wait")
            .expect("failed-media owner");
        assert!(!adapter.by_session.contains_key(&session_id));
        assert!(!adapter.by_connection.contains_key(&connection_id));
        assert!(
            !coordinator
                .dialog_adapter()
                .has_outgoing_bye_after_exact(&handle, 0),
            "the failed-media hangup must not have dispatched a BYE"
        );

        drop(adapter);
        coordinator
            .shutdown_gracefully(Some(Duration::ZERO))
            .await
            .expect("no retained hangup task is left to drain");
    }

    /// The peer BYE's terminal release finished before the failed-media owner
    /// ran, so its hangup has no exact session to queue on and reports no
    /// lane outcome. The terminal fact the session layer recorded before that
    /// release still proves a normal end.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_media_after_peer_bye_released_the_session_reports_a_normal_end() {
        let coordinator =
            UnifiedCoordinator::new(ApiConfig::local("failed-media-peer-bye-released", 0))
                .await
                .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let mut events = adapter
            .try_subscribe_atomic_events()
            .expect("atomic events");
        let session_id = SessionId::from("failed-media-peer-bye-released-session".to_string());
        let handle = admit_test_session(&coordinator, &session_id).await;
        let epoch = adapter
            .ensure_mapped_epoch(session_id.clone())
            .expect("failed-media route");
        let connection_id = epoch.connection_id.clone();
        // The session layer's terminal release order: record the exact
        // terminal fact, then release the session. Recording only the fact
        // (not publishing it) also covers the owner's bounded wait for a
        // `CallEnded` that never reaches the translator.
        coordinator.lifecycle_index().record_event_exact(
            &handle,
            &ApiEvent::CallEnded {
                call_id: session_id.clone(),
                reason: "peer BYE".into(),
            },
        );
        retire_test_session(&coordinator, &handle).await;

        tokio::time::timeout(
            Duration::from_secs(5),
            adapter.terminate_failed_media(&epoch, Arc::clone(&coordinator)),
        )
        .await
        .expect("failed-media owner is bounded");
        let terminal = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .expect("terminal event delivered")
            .expect("terminal event");
        assert!(
            matches!(
                &terminal,
                OrchestratorAdapterEvent::Public(AdapterEvent::Ended {
                    connection_id: id,
                    reason: EndReason::Normal,
                }) if *id == connection_id
            ),
            "a peer hangup released before media failed was reported as {terminal:?}"
        );
        assert!(!adapter.by_session.contains_key(&session_id));
        assert!(!adapter.by_connection.contains_key(&connection_id));

        drop(adapter);
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    /// Publish one transfer result and then the peer's hangup, in the order
    /// the session layer queued them for the event translator.
    async fn translate_transfer_result_then_hangup(adapter: &SipAdapter, session_id: &SessionId) {
        adapter
            .translate_api_event(ApiEvent::ReferCompleted {
                call_id: session_id.clone(),
                target: "sip:target@example.test".into(),
                status_code: 200,
                reason: "OK".into(),
            })
            .await;
        adapter
            .translate_api_event(ApiEvent::CallEnded {
                call_id: session_id.clone(),
                reason: "peer BYE".into(),
            })
            .await;
    }

    /// The route reports the transfer result first and its normal end second.
    async fn expect_transfer_result_then_normal_end(
        events: &mut mpsc::Receiver<OrchestratorAdapterEvent>,
        connection_id: &ConnectionId,
    ) {
        let mut next = Vec::new();
        for _ in 0..2 {
            next.push(
                tokio::time::timeout(Duration::from_secs(5), events.recv())
                    .await
                    .unwrap_or_else(|_| panic!("missing event after {next:?}"))
                    .expect("adapter events"),
            );
        }
        assert!(
            matches!(
                next.as_slice(),
                [
                    OrchestratorAdapterEvent::Public(AdapterEvent::TransferStatus {
                        connection_id: transferred,
                        status: TransferStatus::Completed { status_code: 200, .. },
                        ..
                    }),
                    OrchestratorAdapterEvent::Public(AdapterEvent::Ended {
                        connection_id: ended,
                        reason: EndReason::Normal,
                    }),
                ] if transferred == connection_id && ended == connection_id
            ),
            "{next:?}"
        );
    }

    /// The session may be released before the translator reaches what the
    /// peer sent just before its BYE.
    #[tokio::test]
    async fn transfer_result_queued_before_the_hangup_survives_the_session_release() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("late-result-release", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let mut events = adapter
            .try_subscribe_atomic_events()
            .expect("atomic events");
        let session_id = SessionId::new();
        let handle = admit_test_session(&coordinator, &session_id).await;
        let connection_id = adapter
            .ensure_mapped_epoch(session_id.clone())
            .expect("route")
            .connection_id;
        adapter
            .reserve_transfer_attempt(&connection_id, None)
            .expect("transfer reservation");
        retire_test_session(&coordinator, &handle).await;

        translate_transfer_result_then_hangup(&adapter, &session_id).await;
        expect_transfer_result_then_normal_end(&mut events, &connection_id).await;
        assert!(!adapter.by_connection.contains_key(&connection_id));
        adapter.shutdown().await.expect("adapter shutdown");
    }

    /// Inbound call: the BYE stops media, and the failed-media owner runs
    /// before the translator reaches what the peer sent before the BYE.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn inbound_transfer_result_queued_before_the_hangup_survives_the_media_stop() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("late-result-inbound", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let mut events = adapter
            .try_subscribe_atomic_events()
            .expect("atomic events");
        let session_id = SessionId::from("late-result-inbound-session".to_string());
        let (handle, connection_id, peer_bye, media_owner) =
            start_failed_media_behind_peer_bye_lane(&coordinator, &adapter, &session_id, true)
                .await;
        assert!(!adapter.is_connection_live(&connection_id));
        coordinator
            .helpers
            .state_machine
            .store
            .update_session_exact_with(&handle, None, |session| {
                session.call_state = CallState::Terminated;
            })
            .expect("commit the peer BYE terminal state");
        drop(peer_bye);
        // The translator is behind: the owner learns first that signaling
        // ended.
        tokio::time::sleep(Duration::from_millis(50)).await;

        translate_transfer_result_then_hangup(&adapter, &session_id).await;
        expect_transfer_result_then_normal_end(&mut events, &connection_id).await;
        tokio::time::timeout(Duration::from_secs(5), media_owner)
            .await
            .expect("failed-media owner is bounded")
            .expect("failed-media owner");
        assert!(!adapter.by_connection.contains_key(&connection_id));
        assert!(!adapter.by_session.contains_key(&session_id));

        drop(adapter);
        let _ = coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await;
    }

    /// Outbound call: the same race against the route's retained cleanup.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn outbound_transfer_result_queued_before_the_hangup_survives_the_media_stop() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("late-result-outbound", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let mut events = adapter
            .try_subscribe_atomic_events()
            .expect("atomic events");
        let session_id = SessionId::from("late-result-outbound-session".to_string());
        let handle = admit_test_session(&coordinator, &session_id).await;
        let connection_id = ConnectionId::new();
        let route = SipOutboundRoute::new(
            connection_id.clone(),
            session_id.clone(),
            "sip:target@example.test".to_string(),
            Arc::new(SipOriginateContext::default()),
            crate::media_stream::SipMediaStream::dormant_deferred(Direction::Outbound),
        );
        adapter
            .reserve_outbound_route(Arc::clone(&route))
            .expect("route reservation");
        assert!(adapter.existing_mapped_epoch(&session_id).is_some());
        assert!(route.claim_activation().expect("activation claim"));
        route.begin_wire_send().expect("wire boundary");
        route.state.lock().unwrap().phase = SipOutboundRoutePhase::Active;
        assert!(
            route.complete_activation_success(OutboundActivation::with_external_reference(
                ExternalConnectionReference::new("sip.call-id", "late@example.test")
                    .expect("reference"),
            ))
        );
        adapter
            .reserve_transfer_attempt(&connection_id, None)
            .expect("transfer reservation");

        // The peer's BYE ended the call and released its session.
        coordinator.lifecycle_index().record_event_exact(
            &handle,
            &ApiEvent::CallEnded {
                call_id: session_id.clone(),
                reason: "peer BYE".into(),
            },
        );
        retire_test_session(&coordinator, &handle).await;
        begin_outbound_cleanup(
            Arc::downgrade(&adapter),
            Arc::clone(&coordinator),
            Arc::clone(&route),
            adapter.lifecycle.clone(),
            adapter.out_tx.clone(),
            Some(AdapterEvent::Failed {
                connection_id: connection_id.clone(),
                detail: "SIP media driver failed".to_string(),
            }),
            SIP_OUTBOUND_MEDIA_FAILED_SOURCE,
        );
        // The translator is behind the cleanup.
        tokio::time::sleep(Duration::from_millis(50)).await;

        translate_transfer_result_then_hangup(&adapter, &session_id).await;
        expect_transfer_result_then_normal_end(&mut events, &connection_id).await;
        assert!(!adapter.by_connection.contains_key(&connection_id));

        drop(adapter);
        let _ = coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await;
    }

    /// Only what the peer sent on a call core knows is forwarded during
    /// cleanup, and nothing after the end of signaling.
    #[test]
    fn cleanup_forwards_only_late_peer_data_of_an_active_route() {
        let stage = |active: bool| {
            let connection_id = ConnectionId::new();
            let route = SipOutboundRoute::new(
                connection_id.clone(),
                SessionId::new(),
                "sip:target@example.test".to_string(),
                Arc::new(SipOriginateContext::default()),
                crate::media_stream::SipMediaStream::dormant_deferred(Direction::Outbound),
            );
            if active {
                route.state.lock().unwrap().phase = SipOutboundRoutePhase::Active;
            }
            assert!(route.request_cleanup(None));
            let digit = || AdapterEvent::Dtmf {
                connection_id: connection_id.clone(),
                digits: "1".to_string(),
                duration_ms: 100,
            };
            [
                route.stage_event(digit()),
                route.stage_event(AdapterEvent::Connected {
                    connection_id: connection_id.clone(),
                }),
                route.stage_event(AdapterEvent::Ended {
                    connection_id: connection_id.clone(),
                    reason: EndReason::Normal,
                }),
                route.stage_event(digit()),
            ]
        };
        use SipRouteStageDisposition::{Discard, Forward, Retained};
        assert_eq!(stage(true), [Forward, Discard, Retained, Discard]);
        assert_eq!(stage(false), [Discard, Discard, Retained, Discard]);
    }

    /// Control for the tests above: when the lane is released with the call
    /// still Active, the failed-media hangup takes its own transition, so
    /// the media failure is genuine and stays `Failed`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_media_that_owns_the_hangup_transition_still_reports_failed() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("failed-media-own-hangup", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let mut events = adapter
            .try_subscribe_atomic_events()
            .expect("atomic events");
        let session_id = SessionId::from("failed-media-own-hangup-session".to_string());
        let (_handle, connection_id, lane, media_owner) =
            start_failed_media_behind_peer_bye_lane(&coordinator, &adapter, &session_id, false)
                .await;
        drop(lane);

        let terminal = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("bounded failed-media terminal")
            .expect("terminal event");
        assert!(
            matches!(
                &terminal,
                OrchestratorAdapterEvent::Public(AdapterEvent::Failed { connection_id: id, .. })
                    if *id == connection_id
            ),
            "a genuine media failure was reported as {terminal:?}"
        );
        tokio::time::timeout(Duration::from_secs(10), media_owner)
            .await
            .expect("failed-media owner is bounded")
            .expect("failed-media owner");
        assert!(!adapter.by_session.contains_key(&session_id));

        drop(adapter);
        let _ = coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await;
    }

    /// A session whose HangupCall cannot run (here its lane is held, as an
    /// overflowing dispatch queue would hold it) must not hold the
    /// orchestrator's end forever: the end is bounded by its backstop, hands
    /// over `Ended`, and the retained reclaim releases the ended session once
    /// it can.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stalled_inbound_hangup_is_bounded_and_its_session_reclaimed() {
        let coordinator = UnifiedCoordinator::new(
            ApiConfig::local("stalled-inbound-end", 0).with_session_cleanup(
                crate::api::unified::SessionCleanupConfig::default()
                    .with_inbound_end_backstop(Some(Duration::from_secs(1))),
            ),
        )
        .await
        .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let mut events = adapter
            .try_subscribe_atomic_events()
            .expect("atomic events");
        let session_id = SessionId::from("stalled-inbound-end-session".to_string());
        let handle = admit_test_session(&coordinator, &session_id).await;
        let store = Arc::clone(&coordinator.helpers.state_machine.store);
        store
            .update_session_exact_with(&handle, None, |session| {
                session.call_state = CallState::Active;
            })
            .expect("place the inbound session in Active");
        let epoch = adapter
            .ensure_mapped_epoch(session_id.clone())
            .expect("exact inbound route");
        let connection_id = epoch.connection_id.clone();
        let lane = store
            .state_machine_lane_exact(&handle)
            .expect("exact state-machine lane");
        let stall = Arc::clone(&lane).lock_owned().await;
        let before = crate::cleanup_diag::session_cleanup_counters();

        let ended = tokio::time::timeout(
            Duration::from_secs(5),
            ConnectionAdapter::end(adapter.as_ref(), connection_id.clone(), EndReason::Normal),
        )
        .await
        .expect("an inbound end with a stalled hangup is bounded");
        assert!(
            ended.is_err(),
            "a stalled hangup surfaces as an end failure"
        );
        let terminal = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .expect("terminal delivered")
            .expect("terminal event");
        assert!(
            matches!(
                &terminal,
                OrchestratorAdapterEvent::Public(AdapterEvent::Ended {
                    connection_id: id,
                    reason: EndReason::Normal,
                }) if *id == connection_id
            ),
            "the bounded end reported {terminal:?}"
        );
        let after = crate::cleanup_diag::session_cleanup_counters();
        assert!(after.inbound_end_backstop_expiries > before.inbound_end_backstop_expiries);
        assert!(after.inbound_end_reclaims > before.inbound_end_reclaims);
        assert!(!adapter.by_connection.contains_key(&connection_id));

        // The stall clears; the retained reclaim releases the ended session.
        drop(stall);
        tokio::time::timeout(Duration::from_secs(45), async {
            while store.get_session_retained_snapshot_exact(&handle).is_ok() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the reclaim released the ended session");
        adapter.shutdown().await.expect("adapter shutdown");
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    #[test]
    fn failed_media_reports_the_terminal_signaling_reached_first() {
        use crate::api::lifecycle::{CallLifecycleSnapshot, CallTerminalInfo};
        let snapshot =
            |state: Option<CallState>, terminal: Option<CallTerminalInfo>| CallLifecycleSnapshot {
                call_id: SessionId::from("failed-media-terminal".to_string()),
                state,
                progress: Vec::new(),
                answered: None,
                media_security: None,
                media: None,
                terminal,
                latest_transfer_outcome: None,
            };
        let ended = || CallTerminalInfo::Ended {
            reason: "Remote hangup".to_string(),
        };
        let failed = || CallTerminalInfo::Failed {
            status_code: 500,
            reason: "dialog failed".to_string(),
        };
        // `EndReason` has no `PartialEq`; its Debug form names the variant.
        // Columns: snapshot, lane no-op, no lane outcome.
        let cases = [
            (
                snapshot(Some(CallState::Terminated), None),
                "Some(Normal)",
                "None",
            ),
            (
                snapshot(None, Some(ended())),
                "Some(Normal)",
                "Some(Normal)",
            ),
            (
                snapshot(Some(CallState::Terminated), Some(ended())),
                "Some(Normal)",
                "Some(Normal)",
            ),
            (
                snapshot(Some(CallState::Cancelled), None),
                "Some(Cancelled)",
                "None",
            ),
            (
                snapshot(None, Some(CallTerminalInfo::Cancelled)),
                "Some(Cancelled)",
                "Some(Cancelled)",
            ),
            (snapshot(None, Some(failed())), "None", "None"),
            (
                snapshot(Some(CallState::Terminated), Some(failed())),
                "None",
                "None",
            ),
            (snapshot(Some(CallState::Active), None), "None", "None"),
            (snapshot(Some(CallState::OnHold), None), "None", "None"),
            (snapshot(Some(CallState::Terminating), None), "None", "None"),
            (snapshot(None, None), "None", "None"),
        ];
        for (snapshot, lane_noop, no_outcome) in cases {
            assert_eq!(
                format!("{:?}", signaling_end_before_media_failure(&snapshot, true)),
                lane_noop,
                "lane no-op {snapshot:?}"
            );
            assert_eq!(
                format!("{:?}", signaling_end_before_media_failure(&snapshot, false)),
                no_outcome,
                "no lane outcome {snapshot:?}"
            );
        }
    }

    /// An explicit service-unavailable rejection carries its own backoff;
    /// any other 503 falls back to the coordinator's overload backoff; every
    /// other reason keeps its status and sends no `Retry-After`.
    #[test]
    fn service_unavailable_rejections_carry_retry_after() {
        let unavailable = |retry_after_secs| RejectReason::ServiceUnavailable { retry_after_secs };
        let custom_503 = RejectReason::Custom {
            code: 503,
            phrase: "Draining".into(),
        };
        assert_eq!(
            reject_response(&unavailable(Some(17)), Some(3)),
            (503, "Service Unavailable", Some(17))
        );
        assert_eq!(
            reject_response(&unavailable(None), Some(3)),
            (503, "Service Unavailable", Some(3))
        );
        assert_eq!(
            reject_response(&unavailable(None), None),
            (503, "Service Unavailable", None)
        );
        assert_eq!(
            reject_response(&custom_503, Some(3)),
            (503, "Draining", Some(3))
        );
        assert_eq!(reject_response(&custom_503, None), (503, "Draining", None));
        assert_eq!(
            reject_response(&RejectReason::Busy, Some(3)),
            (486, "Busy Here", None)
        );
        assert_eq!(
            reject_response(&RejectReason::ServerError, Some(3)),
            (500, "Server Internal Error", None)
        );
    }

    /// Wire check: a rejected inbound INVITE's 503 carries `Retry-After`,
    /// either the rejection's own or the configured overload backoff.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rejected_inbound_503_carries_retry_after_on_the_wire() {
        for (name, reason, expected) in [
            (
                "adapter-reject-503-explicit",
                RejectReason::ServiceUnavailable {
                    retry_after_secs: Some(17),
                },
                "Retry-After: 17",
            ),
            (
                "adapter-reject-503-custom",
                RejectReason::Custom {
                    code: 503,
                    phrase: "Service Unavailable".into(),
                },
                "Retry-After: 4",
            ),
        ] {
            let call = InboundTestCall::start_with(name, |config| {
                config.with_server_overload_retry_after_secs(4)
            })
            .await;
            let adapter = Arc::clone(&call.adapter);
            let connection_id = call.connection_id.clone();
            let rejecting = tokio::spawn(async move {
                ConnectionAdapter::reject(adapter.as_ref(), connection_id, reason).await
            });
            let (status, wire) = call.final_response().await;
            assert_eq!(status, 503, "{name}");
            assert!(
                wire.lines().any(|line| line.trim_end() == expected),
                "{name}: expected `{expected}` on the 503, got:\n{wire}"
            );
            tokio::time::timeout(Duration::from_secs(5), rejecting)
                .await
                .expect("bounded reject")
                .expect("reject task")
                .expect("reject succeeds");
            call.adapter.shutdown().await.expect("adapter shutdown");
        }
    }

    #[test]
    fn failed_inbound_termination_is_state_aware() {
        assert_eq!(
            failed_inbound_termination(Some(CallState::Ringing), false),
            FailedInboundTermination::Reject
        );
        assert_eq!(
            failed_inbound_termination(Some(CallState::Active), false),
            FailedInboundTermination::Hangup
        );
        assert_eq!(
            failed_inbound_termination(Some(CallState::Ringing), true),
            FailedInboundTermination::Hangup
        );
        assert_eq!(
            failed_inbound_termination(Some(CallState::Terminated), true),
            FailedInboundTermination::CleanupOnly
        );
    }

    #[tokio::test]
    async fn saturated_delivery_fast_auto_accept_hangs_up_and_releases_local_capacity() {
        let config =
            ApiConfig::local("atomic-fast-cleanup", 0).with_fast_auto_accept_incoming_calls(true);
        let coordinator = UnifiedCoordinator::new(config).await.expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let session_id = SessionId::new();
        coordinator
            .helpers
            .create_session(
                session_id.clone(),
                "sip:bridge@example.test".into(),
                "sip:caller@example.test".into(),
                Role::UAS,
            )
            .await
            .expect("session");
        let mut session = coordinator
            .session_state(&session_id)
            .await
            .expect("session state");
        session.call_state = CallState::Active;
        coordinator
            .update_session_state_for_test(session)
            .await
            .expect("active state");

        let epoch = adapter
            .ensure_mapped_epoch(session_id.clone())
            .expect("test route mapping");
        let connection_id = epoch.connection_id.clone();
        adapter
            .authenticated_inbound_sessions
            .insert(session_id.clone(), ());
        adapter
            .inbound_contexts
            .by_connection
            .insert(connection_id.clone(), SipInboundContextState::Consumed);
        for _ in 0..256 {
            adapter
                .out_tx
                .try_send(OrchestratorAdapterEvent::Public(AdapterEvent::Native {
                    kind: "queue-filler",
                    detail: String::new(),
                }))
                .expect("fill bounded event queue");
        }

        let delivered = adapter
            .send_inbound_event(OrchestratorAdapterEvent::AuthenticatedInboundConnection {
                connection: inbound_connection(connection_id.clone()),
                participant_id: "sip-peer".into(),
                principal: principal("tenant-a"),
            })
            .await;
        assert!(!delivered, "saturated queue must reject atomic handoff");
        adapter
            .terminate_failed_inbound(&session_id, Some(&epoch), 503, "test saturated publication")
            .await;

        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if !adapter.by_session.contains_key(&session_id)
                    && !adapter.by_connection.contains_key(&connection_id)
                    && !adapter
                        .authenticated_inbound_sessions
                        .contains_key(&session_id)
                    && !adapter
                        .inbound_contexts
                        .by_connection
                        .contains_key(&connection_id)
                    && !adapter.streams_cache.contains_key(&connection_id)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("all adapter-owned capacity is released");
        assert!(coordinator.session_state(&session_id).await.is_err());

        drop(adapter);
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    #[tokio::test]
    async fn exact_epochs_isolate_two_calls_raw_id_reuse_and_delayed_cleanup() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("exact-route-reuse", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        adapter
            .configure_lifecycle_limits(2, 2)
            .expect("configure before admission");
        let mut events = adapter
            .try_subscribe_atomic_events()
            .expect("atomic events");

        let reused_session = SessionId::new();
        let first_handle = admit_test_session(&coordinator, &reused_session).await;
        let first_epoch = adapter
            .ensure_mapped_epoch(reused_session.clone())
            .expect("first exact route");
        assert_eq!(first_epoch.admitted_handle(), Some(&first_handle));

        let unrelated_session = SessionId::new();
        let unrelated_handle = admit_test_session(&coordinator, &unrelated_session).await;
        let unrelated_epoch = adapter
            .ensure_mapped_epoch(unrelated_session.clone())
            .expect("interleaved exact route");
        assert_eq!(unrelated_epoch.admitted_handle(), Some(&unrelated_handle));

        // Normal teardown removes the first route. A supervisor that retained
        // the same exact epoch is deliberately delayed until after the raw ID
        // has been admitted under a new authority handle.
        assert!(adapter.forget_epoch(&first_epoch));
        let delayed_gate = Arc::new(tokio::sync::Barrier::new(2));
        let delayed_adapter = Arc::clone(&adapter);
        let delayed_epoch = first_epoch.clone();
        let delayed_release = Arc::clone(&delayed_gate);
        let delayed_cleanup = tokio::spawn(async move {
            delayed_release.wait().await;
            delayed_adapter.forget_epoch(&delayed_epoch)
        });

        retire_test_session(&coordinator, &first_handle).await;
        elapse_test_reuse_horizon(&coordinator, &reused_session);
        let current_handle = admit_test_session(&coordinator, &reused_session).await;
        assert_ne!(first_handle, current_handle);
        let current_epoch = adapter
            .ensure_mapped_epoch(reused_session.clone())
            .expect("same raw SessionId with a new exact handle");
        assert_eq!(current_epoch.admitted_handle(), Some(&current_handle));
        assert_ne!(first_epoch, current_epoch);
        assert_ne!(first_epoch.connection_id, current_epoch.connection_id);

        delayed_gate.wait().await;
        assert!(
            !delayed_cleanup.await.expect("delayed cleanup task"),
            "a delayed exact cleanup must not remove the reused raw ID"
        );
        assert!(adapter.try_send_for_epoch(
            &first_epoch,
            AdapterEvent::Connected {
                connection_id: first_epoch.connection_id.clone(),
            },
        ));
        assert!(!adapter.forget_epoch(&first_epoch));
        assert!(matches!(
            events.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        let retained_epoch = {
            let _mapping = adapter.mapping_lock.lock().unwrap();
            adapter
                .route_epoch_for_connection_locked(&current_epoch.connection_id)
                .expect("delayed cleanup cannot remove current exact route")
        };
        assert_eq!(retained_epoch, current_epoch);

        let overflow_session = SessionId::new();
        let overflow_handle = admit_test_session(&coordinator, &overflow_session).await;
        assert!(
            adapter.ensure_mapped(overflow_session).is_none(),
            "two unrelated exact routes consume the configured active budget"
        );
        retire_test_session(&coordinator, &overflow_handle).await;

        assert!(adapter.try_send_for_epoch(
            &current_epoch,
            AdapterEvent::Connected {
                connection_id: current_epoch.connection_id.clone(),
            },
        ));
        assert!(matches!(
            events.recv().await,
            Some(OrchestratorAdapterEvent::Public(AdapterEvent::Connected { connection_id }))
                if connection_id == current_epoch.connection_id
        ));
        assert!(adapter.try_send_for_epoch(
            &unrelated_epoch,
            AdapterEvent::Connected {
                connection_id: unrelated_epoch.connection_id.clone(),
            },
        ));
        assert!(matches!(
            events.recv().await,
            Some(OrchestratorAdapterEvent::Public(AdapterEvent::Connected { connection_id }))
                if connection_id == unrelated_epoch.connection_id
        ));
        assert!(adapter.forget_epoch(&current_epoch));
        assert!(adapter.forget_epoch(&unrelated_epoch));
        retire_test_session(&coordinator, &current_handle).await;
        retire_test_session(&coordinator, &unrelated_handle).await;

        adapter.shutdown().await.expect("adapter shutdown");
    }

    #[tokio::test]
    async fn delayed_outbound_cleanup_and_force_reclaim_cannot_cross_reused_generation() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("outbound-cleanup-exact", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let session_id = SessionId::from("outbound-cleanup-reused-session".to_string());
        let old_handle = admit_test_session(&coordinator, &session_id).await;
        let route = SipOutboundRoute::new(
            ConnectionId::new(),
            session_id.clone(),
            "sip:target@example.test".to_string(),
            Arc::new(SipOriginateContext::default()),
            crate::media_stream::SipMediaStream::dormant_deferred(Direction::Outbound),
        );
        assert!(route.attach_lifecycle_handle(old_handle.clone()));
        assert!(route.claim_activation().expect("activation claim"));
        route.begin_wire_send().expect("possible wire boundary");
        assert!(route.request_cleanup(None));

        retire_test_session(&coordinator, &old_handle).await;
        elapse_test_reuse_horizon(&coordinator, &session_id);
        let new_handle = admit_test_session(&coordinator, &session_id).await;
        assert_ne!(old_handle, new_handle);

        // The lowest forced-reclamation continuation must retain A's handle;
        // finishing it after B is admitted cannot resolve the raw ID again.
        coordinator
            .begin_force_reclaim_local_session_exact(&old_handle)
            .await
            .finish()
            .await;
        assert_eq!(
            coordinator
                .helpers
                .state_machine
                .store
                .get_session_snapshot_exact(&new_handle)
                .expect("new generation survives exact forced reclaim")
                .call_state,
            CallState::Idle
        );

        run_outbound_cleanup(
            Arc::downgrade(&adapter),
            Arc::clone(&coordinator),
            Arc::clone(&route),
            adapter.lifecycle.clone(),
            adapter.out_tx.clone(),
            "stale-generation-outbound-cleanup",
            Arc::clone(&adapter.retained_tasks),
        )
        .await;
        assert_eq!(route.cleanup_result(), Some(true));
        assert_eq!(
            adapter.current_session_handle(&session_id),
            Some(new_handle.clone())
        );
        assert_eq!(
            coordinator
                .get_state_exact(&new_handle)
                .await
                .expect("new generation remains live"),
            CallState::Idle
        );

        retire_test_session(&coordinator, &new_handle).await;
        drop(adapter);
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    #[test]
    fn staged_remote_terminal_wins_a_later_activation_failure_cause() {
        let connection_id = ConnectionId::new();
        let route = SipOutboundRoute::new(
            connection_id.clone(),
            SessionId::new(),
            "sip:target@example.test".to_string(),
            Arc::new(SipOriginateContext::default()),
            crate::media_stream::SipMediaStream::dormant_deferred(Direction::Outbound),
        );
        assert!(route.claim_activation().unwrap());
        // The peer's final response is staged first; the activation failure it
        // causes then requests cleanup with its generic cause.
        assert_eq!(
            route.stage_event(AdapterEvent::Failed {
                connection_id: connection_id.clone(),
                detail: "486 Busy Here".to_string(),
            }),
            SipRouteStageDisposition::Retained
        );
        assert!(route.request_cleanup(Some(AdapterEvent::Failed {
            connection_id: connection_id.clone(),
            detail: "SIP outbound activation failed".to_string(),
        })));
        assert!(matches!(
            route.seal_cleanup_event(),
            Some(AdapterEvent::Failed { connection_id: observed, detail })
                if observed == connection_id && detail == "486 Busy Here"
        ));
    }

    #[tokio::test]
    async fn final_state_waits_for_its_terminal_fact_before_activation_fails() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("final-before-terminal", 0))
            .await
            .expect("coordinator");
        let session_id = SessionId::new();
        let handle = admit_test_session(&coordinator, &session_id).await;
        // The final state is committed before its terminal event is recorded.
        set_test_call_state(
            &coordinator,
            &session_id,
            CallState::Failed(crate::types::FailureReason::Rejected),
        )
        .await;
        let route = SipOutboundRoute::new(
            ConnectionId::new(),
            session_id.clone(),
            "sip:target@example.test".into(),
            Arc::new(SipOriginateContext::default()),
            crate::media_stream::SipMediaStream::dormant_deferred(Direction::Outbound),
        );
        assert!(route.claim_activation().unwrap());
        assert!(route.attach_lifecycle_handle(handle.clone()));
        let waiting_coordinator = Arc::clone(&coordinator);
        let waiting_route = Arc::clone(&route);
        let waiting = tokio::spawn(async move {
            wait_for_outbound_session_active(&waiting_coordinator, &waiting_route).await
        });
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        let finished_before_terminal = waiting.is_finished();
        coordinator
            .publish_app_event_exact_for_test(
                &handle,
                ApiEvent::CallFailed {
                    call_id: session_id,
                    status_code: 603,
                    reason: "Decline".into(),
                },
            )
            .unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("bounded wait")
            .expect("waiting task");
        let staged = route.seal_cleanup_event();
        retire_test_session_if_current(&coordinator, &handle).await;
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");

        assert!(
            !finished_before_terminal,
            "a final state alone must not fail activation ahead of its cause"
        );
        assert!(matches!(outcome, Err(SipActivationFailure::RouteEnded)));
        assert!(
            matches!(&staged, Some(AdapterEvent::Failed { detail, .. }) if detail == "603 Decline"),
            "the exact terminal must be staged on the route: {staged:?}"
        );
    }

    /// A peer that refuses an outbound INVITE with a final response must be
    /// reported with that response, not with the generic activation failure
    /// its own refusal causes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn outbound_final_response_is_the_reported_failure_cause() {
        use rvoip_sip_core::{parse_message, Message as SipMessage, Method, StatusCode};
        use rvoip_sip_dialog::transaction::utils::response_builders::create_response;

        let capture = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("capture UAS");
        let target = capture.local_addr().expect("capture address");
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("busy-final-response", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let mut events = adapter
            .try_subscribe_atomic_events()
            .expect("atomic events");
        let prepared = ConnectionAdapter::originate(
            adapter.as_ref(),
            OriginateRequest::new(
                CoreSessionId::new(),
                ParticipantId::new(),
                format!("sip:target@{target}"),
                Direction::Outbound,
                CapabilityDescriptor::default(),
            )
            .with_transport(Transport::Sip),
        )
        .await
        .expect("prepared route");
        let connection_id = prepared.connection.id.clone();
        let activation_adapter = Arc::clone(&adapter);
        let activation_connection = connection_id.clone();
        let activation = tokio::spawn(async move {
            ConnectionAdapter::activate_outbound_with_receipt(
                activation_adapter.as_ref(),
                activation_connection,
            )
            .await
        });

        let mut packet = [0u8; 16_384];
        let (invite_bytes, uac) =
            tokio::time::timeout(Duration::from_secs(5), capture.recv_from(&mut packet))
                .await
                .expect("INVITE deadline")
                .expect("INVITE datagram");
        let SipMessage::Request(invite) =
            parse_message(&packet[..invite_bytes]).expect("parse INVITE")
        else {
            panic!("expected INVITE request")
        };
        assert_eq!(invite.method(), Method::Invite);
        let mut busy = create_response(&invite, StatusCode::BusyHere);
        if let Some(TypedHeader::To(to)) = busy
            .headers
            .iter_mut()
            .find(|header| matches!(header, TypedHeader::To(_)))
        {
            to.set_tag("busy-final-response-uas");
        }
        capture
            .send_to(&SipMessage::Response(busy).to_bytes(), uac)
            .await
            .expect("refuse INVITE");

        let activation = tokio::time::timeout(Duration::from_secs(5), activation)
            .await
            .expect("activation deadline")
            .expect("activation task");
        let failure = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match events.recv().await.expect("adapter events") {
                    OrchestratorAdapterEvent::Public(AdapterEvent::Failed {
                        connection_id: failed,
                        detail,
                    }) if failed == connection_id => break detail,
                    _ => {}
                }
            }
        })
        .await
        .expect("terminal failure event");

        adapter.drain().await.expect("adapter drain");
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");

        assert!(activation.is_err(), "a refused INVITE cannot activate");
        assert_eq!(failure, "486 Busy Here");
    }

    #[test]
    fn explicit_outbound_cleanup_cause_wins_resulting_signaling_terminal() {
        let connection_id = ConnectionId::new();
        let route = SipOutboundRoute::new(
            connection_id.clone(),
            SessionId::new(),
            "sip:target@example.test".to_string(),
            Arc::new(SipOriginateContext::default()),
            crate::media_stream::SipMediaStream::dormant_deferred(Direction::Outbound),
        );
        assert!(route.request_cleanup(Some(AdapterEvent::Failed {
            connection_id: connection_id.clone(),
            detail: "media driver failed".to_string(),
        })));
        assert_eq!(
            route.stage_event(AdapterEvent::Ended {
                connection_id: connection_id.clone(),
                reason: EndReason::Normal,
            }),
            SipRouteStageDisposition::Retained
        );
        assert!(matches!(
            route.seal_cleanup_event(),
            Some(AdapterEvent::Failed {
                connection_id: observed,
                ..
            }) if observed == connection_id
        ));
    }

    /// A peer BYE stops the media pump. When its terminal is staged after the
    /// media failure requested cleanup but before that cleanup runs, the call
    /// ended normally. Any other cleanup cause still wins.
    #[tokio::test]
    async fn peer_bye_staged_before_media_failure_cleanup_runs_is_a_normal_end() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("bye-before-cleanup", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let mut events = adapter
            .try_subscribe_atomic_events()
            .expect("atomic events");
        let mut ended_normally = Vec::new();
        for source in [SIP_OUTBOUND_MEDIA_FAILED_SOURCE, "outbound-peer-retired"] {
            let session_id = SessionId::new();
            let handle = admit_test_session(&coordinator, &session_id).await;
            let connection_id = ConnectionId::new();
            let route = SipOutboundRoute::new(
                connection_id.clone(),
                session_id,
                "sip:target@example.test".to_string(),
                Arc::new(SipOriginateContext::default()),
                crate::media_stream::SipMediaStream::dormant_deferred(Direction::Outbound),
            );
            assert!(route.attach_lifecycle_handle(handle.clone()));
            assert!(route.claim_activation().expect("activation claim"));
            route.begin_wire_send().expect("wire boundary");
            assert!(route.request_cleanup(Some(AdapterEvent::Failed {
                connection_id: connection_id.clone(),
                detail: "cleanup cause".to_string(),
            })));
            assert_eq!(
                route.stage_event(AdapterEvent::Ended {
                    connection_id: connection_id.clone(),
                    reason: EndReason::Normal,
                }),
                SipRouteStageDisposition::Retained
            );
            retire_test_session(&coordinator, &handle).await;
            let cleanup = run_outbound_cleanup(
                Arc::downgrade(&adapter),
                Arc::clone(&coordinator),
                Arc::clone(&route),
                adapter.lifecycle.clone(),
                adapter.out_tx.clone(),
                source,
                Arc::clone(&adapter.retained_tasks),
            );
            let terminal = async {
                loop {
                    match events.recv().await.expect("adapter events") {
                        OrchestratorAdapterEvent::Public(AdapterEvent::Ended {
                            connection_id: ended,
                            reason,
                        }) if ended == connection_id => break matches!(reason, EndReason::Normal),
                        OrchestratorAdapterEvent::Public(AdapterEvent::Failed {
                            connection_id: failed,
                            ..
                        }) if failed == connection_id => break false,
                        _ => {}
                    }
                }
            };
            let (_, normal) = tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(cleanup, terminal)
            })
            .await
            .expect("cleanup publishes its terminal");
            ended_normally.push(normal);
        }

        drop(adapter);
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
        assert_eq!(ended_normally, [true, false]);
    }

    #[tokio::test]
    async fn delayed_failed_media_and_inbound_drain_cannot_cross_reused_generation() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("inbound-cleanup-exact", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");

        let media_session = SessionId::from("failed-media-reused-session".to_string());
        let old_media_handle = admit_test_session(&coordinator, &media_session).await;
        let old_media_epoch = adapter
            .ensure_mapped_epoch(media_session.clone())
            .expect("old media epoch");
        // Preserve the delayed adapter epoch while authority A retires and B
        // reuses the raw ID, matching a media-driver notification arriving
        // after signaling teardown.
        retire_test_session(&coordinator, &old_media_handle).await;
        elapse_test_reuse_horizon(&coordinator, &media_session);
        let new_media_handle = admit_test_session(&coordinator, &media_session).await;
        adapter
            .terminate_failed_media(&old_media_epoch, Arc::clone(&coordinator))
            .await;
        assert_eq!(
            adapter.current_session_handle(&media_session),
            Some(new_media_handle.clone())
        );
        assert_eq!(
            coordinator
                .get_state_exact(&new_media_handle)
                .await
                .expect("new generation survives failed-media cleanup"),
            CallState::Idle
        );

        let drain_session = SessionId::from("inbound-drain-reused-session".to_string());
        let old_drain_handle = admit_test_session(&coordinator, &drain_session).await;
        let old_drain_epoch = adapter
            .ensure_mapped_epoch(drain_session.clone())
            .expect("old drain epoch");
        assert!(adapter.forget_epoch(&old_drain_epoch));
        retire_test_session(&coordinator, &old_drain_handle).await;
        elapse_test_reuse_horizon(&coordinator, &drain_session);
        let new_drain_handle = admit_test_session(&coordinator, &drain_session).await;
        let cleanup_result = Arc::new(AtomicBool::new(false));
        run_inbound_drain(
            Arc::clone(&coordinator),
            old_drain_epoch,
            None,
            false,
            adapter.lifecycle.clone(),
            adapter.out_tx.clone(),
            Arc::clone(&cleanup_result),
        )
        .await;
        assert!(cleanup_result.load(Ordering::Acquire));
        assert_eq!(
            adapter.current_session_handle(&drain_session),
            Some(new_drain_handle.clone())
        );
        assert_eq!(
            coordinator
                .get_state_exact(&new_drain_handle)
                .await
                .expect("new generation survives inbound drain"),
            CallState::Idle
        );

        retire_test_session(&coordinator, &new_media_handle).await;
        retire_test_session(&coordinator, &new_drain_handle).await;
        drop(adapter);
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    #[tokio::test]
    async fn terminal_event_retires_route_after_exact_session_release_wins_race() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("terminal-after-release", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let mut events = adapter
            .try_subscribe_atomic_events()
            .expect("atomic events");
        let session_id = SessionId::new();
        let handle = admit_test_session(&coordinator, &session_id).await;
        let epoch = adapter
            .ensure_mapped_epoch(session_id.clone())
            .expect("exact inbound route");
        let connection_id = epoch.connection_id.clone();

        // Reproduce the event-bus race: terminal publication has happened,
        // then coordinator cleanup retires the exact session before the
        // adapter translator consumes that publication.
        retire_test_session(&coordinator, &handle).await;
        assert!(coordinator.session_state(&session_id).await.is_err());
        assert!(adapter.is_connection_live(&connection_id));

        adapter
            .translate_api_event(ApiEvent::CallEnded {
                call_id: session_id.clone(),
                reason: "peer BYE".into(),
            })
            .await;

        assert!(!adapter.is_connection_live(&connection_id));
        assert!(!adapter.by_session.contains_key(&session_id));
        assert!(!adapter.by_connection.contains_key(&connection_id));
        assert!(matches!(
            events.recv().await,
            Some(OrchestratorAdapterEvent::Public(AdapterEvent::Ended {
                connection_id: observed,
                reason: EndReason::Normal,
            })) if observed == connection_id
        ));

        adapter.shutdown().await.expect("adapter shutdown");
    }

    /// The failed-media owner claims the route, so it, not
    /// `translate_api_event`, publishes the terminal. A recorded media
    /// security failure must still decide that terminal and be consumed on
    /// both branches.
    #[tokio::test]
    async fn failed_media_terminal_reports_and_consumes_a_media_security_failure() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("media-security-owner", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let session_id = SessionId::new();
        let _handle = admit_test_session(&coordinator, &session_id).await;
        let epoch = adapter
            .ensure_mapped_epoch(session_id.clone())
            .expect("exact inbound route");
        let record = || async {
            adapter
                .translate_api_event(ApiEvent::MediaSecurityFailed {
                    call_id: session_id.clone(),
                    keying: crate::api::events::MediaSecurityKeying::DtlsSrtp,
                    reason: crate::api::events::MediaSecurityFailure::FingerprintMismatch,
                })
                .await;
            assert_eq!(adapter.media_security_failures.len(), 1);
        };

        // Signaling ended first (rvoip-sip's own BYE): a failed end, not Normal.
        record().await;
        match adapter.failed_media_terminal(&epoch, Some(EndReason::Normal)) {
            (
                AdapterEvent::Ended {
                    reason: EndReason::Failed { detail },
                    ..
                },
                "media-stopped-signaling-ended",
            ) => assert_eq!(detail, "media-security-failed: fingerprint-mismatch"),
            other => panic!("expected a failed end, got {other:?}"),
        }
        assert!(adapter.media_security_failures.is_empty());

        // Media failed first: the driver failure names the security cause.
        record().await;
        match adapter.failed_media_terminal(&epoch, None) {
            (AdapterEvent::Failed { detail, .. }, "media-failed") => assert_eq!(
                detail,
                "SIP media driver failed; media-security-failed: fingerprint-mismatch"
            ),
            other => panic!("expected a media failure, got {other:?}"),
        }
        assert!(adapter.media_security_failures.is_empty());

        // Without a recorded failure the signaling terminal is unchanged.
        match adapter.failed_media_terminal(&epoch, Some(EndReason::Cancelled)) {
            (
                AdapterEvent::Ended {
                    reason: EndReason::Cancelled,
                    ..
                },
                _,
            ) => {}
            other => panic!("expected a cancelled end, got {other:?}"),
        }
        adapter.shutdown().await.expect("adapter shutdown");
    }

    /// A call rvoip-sip ends because its media key agreement failed reaches
    /// the orchestrator as a failed end naming the bounded failure class,
    /// not as a normal hang-up.
    #[tokio::test]
    async fn media_security_failure_turns_the_following_call_end_into_a_failed_end() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("media-security-end", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let mut events = adapter
            .try_subscribe_atomic_events()
            .expect("atomic events");
        let session_id = SessionId::new();
        let handle = admit_test_session(&coordinator, &session_id).await;
        let epoch = adapter
            .ensure_mapped_epoch(session_id.clone())
            .expect("exact inbound route");
        let connection_id = epoch.connection_id.clone();

        adapter
            .translate_api_event(ApiEvent::MediaSecurityFailed {
                call_id: session_id.clone(),
                keying: crate::api::events::MediaSecurityKeying::DtlsSrtp,
                reason: crate::api::events::MediaSecurityFailure::FingerprintMismatch,
            })
            .await;
        retire_test_session(&coordinator, &handle).await;
        adapter
            .translate_api_event(ApiEvent::CallEnded {
                call_id: session_id.clone(),
                reason: "DTLS-SRTP handshake failed".into(),
            })
            .await;

        match events.recv().await {
            Some(OrchestratorAdapterEvent::Public(AdapterEvent::Ended {
                connection_id: observed,
                reason: EndReason::Failed { detail },
            })) => {
                assert_eq!(observed, connection_id);
                assert_eq!(detail, "media-security-failed: fingerprint-mismatch");
            }
            other => panic!("expected a failed end, got {other:?}"),
        }
        assert!(adapter.media_security_failures.is_empty());
        adapter.shutdown().await.expect("adapter shutdown");
    }

    #[tokio::test]
    async fn retired_route_terminal_cannot_cross_same_session_id_generation() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("terminal-generation-fence", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let mut events = adapter
            .try_subscribe_atomic_events()
            .expect("atomic events");
        let session_id = SessionId::from("terminal-generation-fence".to_string());
        let old_handle = admit_test_session(&coordinator, &session_id).await;
        let old_epoch = adapter
            .ensure_mapped_epoch(session_id.clone())
            .expect("old exact route");
        let old_connection = old_epoch.connection_id.clone();

        retire_test_session(&coordinator, &old_handle).await;
        elapse_test_reuse_horizon(&coordinator, &session_id);
        let new_handle = admit_test_session(&coordinator, &session_id).await;
        assert_ne!(old_handle, new_handle);

        // The adapter still retains the old exact route while the authority
        // already owns a newer generation. A late raw terminal publication
        // must not remove that mapping under the newer session's authority.
        adapter
            .translate_api_event(ApiEvent::CallEnded {
                call_id: session_id.clone(),
                reason: "delayed old-generation terminal".into(),
            })
            .await;
        assert!(adapter.is_connection_live(&old_connection));
        assert_eq!(
            adapter.current_session_handle(&session_id),
            Some(new_handle.clone())
        );
        assert!(matches!(
            events.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        // Once the old mapping is explicitly retired, the new exact route can
        // be admitted. A stale exact-epoch continuation remains fenced from it.
        assert!(adapter.forget_epoch(&old_epoch));
        let new_epoch = adapter
            .ensure_mapped_epoch(session_id.clone())
            .expect("new exact route");
        let new_connection = new_epoch.connection_id.clone();
        adapter
            .deliver_terminal_for_epoch(
                &old_epoch,
                AdapterEvent::Ended {
                    connection_id: old_connection,
                    reason: EndReason::Normal,
                },
                "stale-generation-test",
            )
            .await;
        assert!(adapter.is_connection_live(&new_connection));
        assert!(matches!(
            events.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        assert!(adapter.forget_epoch(&new_epoch));
        retire_test_session(&coordinator, &new_handle).await;
        adapter.shutdown().await.expect("adapter shutdown");
    }

    #[tokio::test]
    async fn retained_publication_waits_for_capacity_and_flushes_fifo_once() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("staged-activation", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let mut events = adapter
            .try_subscribe_atomic_events()
            .expect("atomic events");
        let session_id = SessionId::new();
        let connection_id = ConnectionId::new();
        let route = SipOutboundRoute::new(
            connection_id.clone(),
            session_id,
            "sip:target@example.test".to_string(),
            Arc::new(SipOriginateContext::default()),
            crate::media_stream::SipMediaStream::dormant_deferred(Direction::Outbound),
        );
        assert!(route.claim_activation().expect("first activation"));
        assert_eq!(
            route.stage_event(AdapterEvent::Connected {
                connection_id: connection_id.clone(),
            }),
            SipRouteStageDisposition::Retained
        );
        assert_eq!(
            route.stage_event(AdapterEvent::Dtmf {
                connection_id: connection_id.clone(),
                digits: "5".into(),
                duration_ms: 100,
            }),
            SipRouteStageDisposition::Retained
        );

        for _ in 0..(SIP_ADAPTER_EVENT_CAPACITY - 1) {
            adapter
                .out_tx
                .try_send(OrchestratorAdapterEvent::Public(AdapterEvent::Native {
                    kind: "queue-filler",
                    detail: String::new(),
                }))
                .expect("fill all but one queue slot");
        }
        let flush_route = Arc::clone(&route);
        let flush_events = adapter.out_tx.clone();
        let flush =
            tokio::spawn(async move { flush_route.publish_staged_events(&flush_events).await });
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if route
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .phase
                    == SipOutboundRoutePhase::Flushing
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("publisher entered explicit flushing phase");
        assert!(!flush.is_finished(), "second staged event awaits capacity");
        assert_eq!(
            route
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .phase,
            SipOutboundRoutePhase::Flushing
        );
        assert_eq!(
            route.stage_event(AdapterEvent::Dtmf {
                connection_id: connection_id.clone(),
                digits: "6".into(),
                duration_ms: 100,
            }),
            SipRouteStageDisposition::Retained,
            "events arriving during the explicit flushing phase remain FIFO"
        );

        for _ in 0..(SIP_ADAPTER_EVENT_CAPACITY - 1) {
            assert!(matches!(
                events.recv().await,
                Some(OrchestratorAdapterEvent::Public(AdapterEvent::Native {
                    kind: "queue-filler",
                    ..
                }))
            ));
        }
        assert!(!flush.await.expect("retained publisher").expect("flush"));
        assert!(matches!(
            events.recv().await,
            Some(OrchestratorAdapterEvent::Public(AdapterEvent::Connected { connection_id: id }))
                if id == connection_id
        ));
        assert!(matches!(
            events.recv().await,
            Some(OrchestratorAdapterEvent::Public(AdapterEvent::Dtmf { connection_id: id, digits, .. }))
                if id == connection_id && digits == "5"
        ));
        assert!(matches!(
            events.recv().await,
            Some(OrchestratorAdapterEvent::Public(AdapterEvent::Dtmf { connection_id: id, digits, .. }))
                if id == connection_id && digits == "6"
        ));
        assert_eq!(
            route.stage_event(AdapterEvent::Connected {
                connection_id: connection_id.clone(),
            }),
            SipRouteStageDisposition::Forward
        );

        drop(adapter);
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    #[tokio::test]
    async fn retained_publication_does_not_retry_after_terminal_failure() {
        let (events, receiver) = mpsc::channel(1);
        drop(receiver);
        let connection_id = ConnectionId::new();
        let route = SipOutboundRoute::new(
            connection_id.clone(),
            SessionId::new(),
            "sip:target@example.test".to_string(),
            Arc::new(SipOriginateContext::default()),
            crate::media_stream::SipMediaStream::dormant_deferred(Direction::Outbound),
        );
        assert!(route.claim_activation().expect("claim"));
        assert_eq!(
            route.stage_event(AdapterEvent::Connected { connection_id }),
            SipRouteStageDisposition::Retained
        );
        assert!(matches!(
            route.publish_staged_events(&events).await,
            Err(SipActivationFailure::EventPublication)
        ));
        assert!(!route.claim_activation().expect("driver remains claimed"));
    }

    #[tokio::test]
    async fn one_hundred_activation_callers_claim_one_retained_driver() {
        let connection_id = ConnectionId::new();
        let route = SipOutboundRoute::new(
            connection_id,
            SessionId::new(),
            "sip:target@example.test".to_string(),
            Arc::new(SipOriginateContext::default()),
            crate::media_stream::SipMediaStream::dormant_deferred(Direction::Outbound),
        );
        let gate = Arc::new(tokio::sync::Barrier::new(101));
        let mut claims = Vec::new();
        for _ in 0..100 {
            let claim_route = Arc::clone(&route);
            let claim_gate = Arc::clone(&gate);
            claims.push(tokio::spawn(async move {
                claim_gate.wait().await;
                claim_route.claim_activation()
            }));
        }
        gate.wait().await;
        let mut first = 0;
        for claim in claims {
            if claim.await.expect("claim task").expect("live route") {
                first += 1;
            }
        }
        assert_eq!(first, 1);

        let cancelled_route = Arc::clone(&route);
        let cancelled = tokio::spawn(async move { cancelled_route.wait_activation().await });
        cancelled.abort();
        let mut waiters = Vec::new();
        for _ in 0..99 {
            let waiter_route = Arc::clone(&route);
            waiters.push(tokio::spawn(
                async move { waiter_route.wait_activation().await },
            ));
        }
        let reference =
            ExternalConnectionReference::new("sip.call-id", "one@example.test").expect("reference");
        route
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .phase = SipOutboundRoutePhase::Active;
        assert!(route
            .complete_activation_success(OutboundActivation::with_external_reference(reference,)));
        for waiter in waiters {
            assert!(waiter.await.expect("activation waiter").is_ok());
        }
    }

    #[tokio::test]
    async fn fast_terminal_fails_every_waiter_before_any_activation_receipt() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("fast-terminal", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let mut events = adapter
            .try_subscribe_atomic_events()
            .expect("atomic events");
        let connection_id = ConnectionId::new();
        let route = SipOutboundRoute::new(
            connection_id.clone(),
            SessionId::new(),
            "sip:target@example.test".to_string(),
            Arc::new(SipOriginateContext::default()),
            crate::media_stream::SipMediaStream::dormant_deferred(Direction::Outbound),
        );
        adapter
            .reserve_outbound_route(Arc::clone(&route))
            .expect("route reservation");
        let epoch = SipRouteEpoch {
            session_id: route.session_id.clone(),
            connection_id: connection_id.clone(),
            owner: SipRouteEpochOwner::Prepared(Arc::clone(&route)),
        };
        assert!(route.claim_activation().expect("activation claim"));
        let mut waiters = Vec::new();
        for _ in 0..100 {
            let waiter_route = Arc::clone(&route);
            waiters.push(tokio::spawn(
                async move { waiter_route.wait_activation().await },
            ));
        }
        for _ in 0..SIP_OUTBOUND_EVENT_STAGE_CAPACITY {
            assert_eq!(
                route.stage_event(AdapterEvent::Connected {
                    connection_id: connection_id.clone(),
                }),
                SipRouteStageDisposition::Retained
            );
        }
        assert_eq!(
            route.stage_event(AdapterEvent::Dtmf {
                connection_id: connection_id.clone(),
                digits: "8".to_string(),
                duration_ms: 100,
            }),
            SipRouteStageDisposition::Retained
        );
        adapter
            .deliver_terminal_for_epoch(
                &epoch,
                AdapterEvent::Ended {
                    connection_id: connection_id.clone(),
                    reason: EndReason::Normal,
                },
                "test-fast-terminal",
            )
            .await;
        assert!(!route.is_publicly_live());
        let reference = ExternalConnectionReference::new("sip.call-id", "too-late@example.test")
            .expect("reference");
        assert!(!route
            .complete_activation_success(OutboundActivation::with_external_reference(reference)));
        for waiter in waiters {
            assert!(waiter.await.expect("activation waiter").is_err());
        }
        route.wait_cleanup().await.expect("zero-wire cleanup");
        assert!(matches!(
            events.recv().await,
            Some(OrchestratorAdapterEvent::Public(AdapterEvent::Ended { connection_id: id, .. }))
                if id == connection_id
        ));
        adapter.shutdown().await.expect("adapter shutdown");
    }

    #[tokio::test]
    async fn activation_after_terminal_never_replays_cached_success() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("terminal-reactivation", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let connection_id = ConnectionId::new();
        let route = SipOutboundRoute::new(
            connection_id.clone(),
            SessionId::new(),
            "sip:target@example.test".to_string(),
            Arc::new(SipOriginateContext::default()),
            crate::media_stream::SipMediaStream::dormant_deferred(Direction::Outbound),
        );
        adapter
            .reserve_outbound_route(Arc::clone(&route))
            .expect("route reservation");
        assert!(route.claim_activation().expect("initial activation claim"));
        route
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .phase = SipOutboundRoutePhase::Active;
        let reference = ExternalConnectionReference::new(
            "sip.call-id",
            "completed-before-terminal@example.test",
        )
        .expect("reference");
        assert!(route
            .complete_activation_success(OutboundActivation::with_external_reference(reference),));
        assert_eq!(
            route.stage_event(AdapterEvent::Ended {
                connection_id: connection_id.clone(),
                reason: EndReason::Normal,
            }),
            SipRouteStageDisposition::Retained
        );

        let mut callers = Vec::new();
        for _ in 0..100 {
            let caller = Arc::clone(&adapter);
            let caller_connection = connection_id.clone();
            callers.push(tokio::spawn(async move {
                ConnectionAdapter::activate_outbound_with_receipt(
                    caller.as_ref(),
                    caller_connection,
                )
                .await
            }));
        }
        for caller in callers {
            assert!(
                tokio::time::timeout(Duration::from_secs(1), caller)
                    .await
                    .expect("reactivation deadline")
                    .expect("reactivation task")
                    .is_err(),
                "a terminating route must never return its cached receipt"
            );
        }

        adapter.drain().await.expect("zero-wire route drain");
        adapter.shutdown().await.expect("coordinator shutdown");
    }

    #[tokio::test]
    async fn local_terminal_cleanup_survives_io_failure_and_suppresses_late_api_events() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("terminal-cleanup", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let mut events = adapter
            .try_subscribe_atomic_events()
            .expect("atomic events");

        let ended_session = SessionId::new();
        let ended_handle = admit_test_session(&coordinator, &ended_session).await;
        set_test_call_state(&coordinator, &ended_session, CallState::Active).await;
        let ended_connection = adapter
            .ensure_mapped(ended_session.clone())
            .expect("end mapping");
        assert!(adapter
            .end(ended_connection.clone(), EndReason::Normal)
            .await
            .is_err());
        assert!(!adapter.is_connection_live(&ended_connection));
        assert!(matches!(
            events.recv().await,
            Some(OrchestratorAdapterEvent::Public(AdapterEvent::Ended { connection_id, .. }))
                if connection_id == ended_connection
        ));
        adapter
            .translate_api_event(ApiEvent::CallEnded {
                call_id: ended_session,
                reason: "late peer terminal".into(),
            })
            .await;
        assert!(matches!(
            events.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        let rejected_session = SessionId::new();
        let rejected_handle = admit_test_session(&coordinator, &rejected_session).await;
        set_test_call_state(&coordinator, &rejected_session, CallState::Ringing).await;
        let rejected_connection = adapter
            .ensure_mapped(rejected_session.clone())
            .expect("reject mapping");
        assert!(adapter
            .reject(rejected_connection.clone(), RejectReason::Decline)
            .await
            .is_err());
        assert!(!adapter.is_connection_live(&rejected_connection));
        assert!(matches!(
            events.recv().await,
            Some(OrchestratorAdapterEvent::Public(AdapterEvent::Failed { connection_id, .. }))
                if connection_id == rejected_connection
        ));
        adapter
            .translate_api_event(ApiEvent::CallFailed {
                call_id: rejected_session,
                status_code: 603,
                reason: "late reject".into(),
            })
            .await;
        assert!(matches!(
            events.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        retire_test_session_if_current(&coordinator, &ended_handle).await;
        retire_test_session_if_current(&coordinator, &rejected_handle).await;

        drop(adapter);
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    #[tokio::test]
    async fn call_progress_is_connection_scoped_and_marks_only_sdp_183_as_early_media() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("typed-call-progress", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let mut events = adapter
            .try_subscribe_atomic_events()
            .expect("atomic events");
        let session_id = SessionId::new();
        let handle = admit_test_session(&coordinator, &session_id).await;
        let epoch = adapter
            .ensure_mapped_epoch(session_id.clone())
            .expect("exact route");

        adapter
            .translate_api_event(ApiEvent::CallProgress {
                call_id: session_id.clone(),
                status_code: 180,
                reason: "Ringing".into(),
                sdp: None,
            })
            .await;
        assert!(matches!(
            events.recv().await,
            Some(OrchestratorAdapterEvent::Public(AdapterEvent::Progress {
                connection_id,
                status_code: 180,
                reason,
                early_media: false,
            })) if connection_id == epoch.connection_id && reason == "Ringing"
        ));

        adapter
            .translate_api_event(ApiEvent::CallProgress {
                call_id: session_id.clone(),
                status_code: 183,
                reason: "Session Progress".into(),
                sdp: Some("v=0\r\nm=audio 40000 RTP/SAVP 0\r\n".into()),
            })
            .await;
        assert!(matches!(
            events.recv().await,
            Some(OrchestratorAdapterEvent::Public(AdapterEvent::Progress {
                connection_id,
                status_code: 183,
                reason,
                early_media: true,
            })) if connection_id == epoch.connection_id && reason == "Session Progress"
        ));

        assert!(adapter.forget_epoch(&epoch));
        retire_test_session_if_current(&coordinator, &handle).await;
        drop(adapter);
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    fn sip_data_message_request(message: &DataMessage) -> rvoip_sip_core::Request {
        use rvoip_sip_core::types::ContentType;

        let wire = crate::sip_data_message::to_sip_data_message(message).expect("SIP mapping");
        let mut request = rvoip_sip_core::Request::new(
            rvoip_sip_core::Method::Message,
            Uri::from_str("sip:peer@example.test").expect("URI"),
        )
        .with_body(wire.bytes);
        request.headers.push(TypedHeader::ContentType(
            ContentType::from_str(&wire.content_type).expect("content type"),
        ));
        request.headers.extend(wire.extra_headers);
        request
    }

    #[tokio::test]
    async fn sip_data_message_stale_exact_handle_cannot_reach_reused_session() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("data-message-exact-handle", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let mut events = adapter
            .try_subscribe_atomic_events()
            .expect("atomic events");
        let session_id = SessionId::from("data-message-reused-session".to_string());
        let old_handle = admit_test_session(&coordinator, &session_id).await;
        let old_epoch = adapter
            .ensure_mapped_epoch(session_id.clone())
            .expect("old exact route");
        assert_eq!(old_epoch.admitted_handle(), Some(&old_handle));
        assert!(adapter.forget_epoch(&old_epoch));
        retire_test_session(&coordinator, &old_handle).await;
        elapse_test_reuse_horizon(&coordinator, &session_id);
        let new_handle = admit_test_session(&coordinator, &session_id).await;
        let new_epoch = adapter
            .ensure_mapped_epoch(session_id.clone())
            .expect("new exact route");
        assert_eq!(new_epoch.admitted_handle(), Some(&new_handle));
        assert_ne!(old_handle, new_handle);
        assert_ne!(old_epoch.connection_id, new_epoch.connection_id);

        let message = DataMessage::try_new(
            "bridgefu.context.v1",
            "application/json",
            bytes::Bytes::from_static(br#"{"event":"screen-pop"}"#),
            rvoip_core::DataReliability::ReliableOrdered,
            rvoip_core::MessageId::from_string("msg-exact-handle-test"),
        )
        .expect("message");
        let request = sip_data_message_request(&message);

        assert!(adapter
            .publish_sip_data_message_for_epoch(&old_epoch, &request)
            .expect("stale conversion"));
        assert!(matches!(
            events.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        assert!(adapter
            .publish_sip_data_message_for_epoch(&new_epoch, &request)
            .expect("current conversion"));
        assert!(matches!(
            events.recv().await,
            Some(OrchestratorAdapterEvent::Public(AdapterEvent::DataMessage {
                connection_id,
                message: delivered,
            })) if connection_id == new_epoch.connection_id && delivered == message
        ));

        assert!(adapter.forget_epoch(&new_epoch));
        retire_test_session(&coordinator, &new_handle).await;
        drop(adapter);
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    #[tokio::test]
    async fn unmapped_events_skip_an_orchestrator_that_does_not_log_them() {
        // No subscriber on this thread: the orchestrator's debug log is off.
        let _no_logs =
            tracing::subscriber::set_default(tracing::subscriber::NoSubscriber::default());
        let unmapped = || ApiEvent::CallEstablished {
            call_id: SessionId::new(),
        };

        // A direct subscriber still receives every unmapped event.
        let direct_coordinator = UnifiedCoordinator::new(ApiConfig::local("unmapped-direct", 0))
            .await
            .expect("coordinator");
        let direct = SipAdapter::new(Arc::clone(&direct_coordinator))
            .await
            .expect("adapter");
        let mut direct_events = direct.try_subscribe_atomic_events().expect("atomic events");
        direct.translate_api_event(unmapped()).await;
        assert!(matches!(
            direct_events.try_recv(),
            Ok(OrchestratorAdapterEvent::Public(AdapterEvent::Native {
                kind: "sip.api_event",
                ..
            }))
        ));

        // The orchestrator only logs them at debug, so its stream skips them.
        let orchestrated_coordinator =
            UnifiedCoordinator::new(ApiConfig::local("unmapped-orchestrated", 0))
                .await
                .expect("coordinator");
        let orchestrated = SipAdapter::new(Arc::clone(&orchestrated_coordinator))
            .await
            .expect("adapter");
        let mut orchestrator_events = orchestrated.subscribe_orchestrator_events();
        orchestrated.translate_api_event(unmapped()).await;
        assert!(matches!(
            orchestrator_events.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        drop(direct);
        drop(orchestrated);
        for coordinator in [direct_coordinator, orchestrated_coordinator] {
            coordinator
                .shutdown_gracefully(Some(Duration::from_secs(1)))
                .await
                .expect("shutdown");
        }
    }

    #[tokio::test]
    async fn refer_updates_are_typed_ordered_and_bound_to_the_exact_live_route() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("typed-refer-status", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let mut events = adapter
            .try_subscribe_atomic_events()
            .expect("atomic events");
        let session_id = SessionId::new();
        let handle = admit_test_session(&coordinator, &session_id).await;
        let epoch = adapter
            .ensure_mapped_epoch(session_id.clone())
            .expect("route mapping");
        let connection_id = epoch.connection_id.clone();
        let attempt_id = TransferAttemptId::new();
        assert_eq!(
            adapter
                .reserve_transfer_attempt(&connection_id, Some(attempt_id.clone()))
                .expect("transfer reservation"),
            epoch
        );

        adapter
            .translate_api_event(ApiEvent::TransferAccepted {
                call_id: session_id.clone(),
                refer_to: "sip:target@example.test".into(),
            })
            .await;
        adapter
            .translate_api_event(ApiEvent::ReferProgress {
                call_id: session_id.clone(),
                status_code: 180,
                reason: "Ringing".into(),
            })
            .await;
        adapter
            .translate_api_event(ApiEvent::ReferCompleted {
                call_id: session_id.clone(),
                target: "sip:target@example.test".into(),
                status_code: 200,
                reason: "OK".into(),
            })
            .await;

        let accepted = events.recv().await.expect("accepted event");
        assert!(matches!(
            accepted,
            OrchestratorAdapterEvent::Public(AdapterEvent::TransferStatus {
                connection_id: id,
                attempt_id: Some(ref observed_attempt_id),
                status: TransferStatus::Accepted,
            }) if id == connection_id && observed_attempt_id == &attempt_id
        ));
        let progress = events.recv().await.expect("progress event");
        assert!(matches!(
            progress,
            OrchestratorAdapterEvent::Public(AdapterEvent::TransferStatus {
                connection_id: id,
                attempt_id: Some(ref observed_attempt_id),
                status: TransferStatus::Progress {
                    status_code: 180,
                    ref reason,
                },
            }) if id == connection_id
                && observed_attempt_id == &attempt_id
                && reason == "Ringing"
        ));
        let completed = events.recv().await.expect("completed event");
        assert!(matches!(
            completed,
            OrchestratorAdapterEvent::Public(AdapterEvent::TransferStatus {
                connection_id: id,
                attempt_id: Some(ref observed_attempt_id),
                status: TransferStatus::Completed {
                    status_code: 200,
                    ref reason,
                },
            }) if id == connection_id
                && observed_attempt_id == &attempt_id
                && reason == "OK"
        ));

        assert!(adapter
            .reserve_transfer_attempt(&connection_id, Some(TransferAttemptId::new()))
            .is_err());
        adapter
            .translate_api_event(ApiEvent::TransferFailed {
                call_id: session_id.clone(),
                status_code: 503,
                reason: "duplicate terminal failure".into(),
            })
            .await;
        assert!(matches!(
            events.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        assert!(adapter.forget_epoch(&epoch));
        assert!(!adapter.transfer_attempts.contains_key(&connection_id));
        let next_epoch = adapter
            .ensure_mapped_epoch(session_id.clone())
            .expect("replacement exact route");
        let next_attempt_id = TransferAttemptId::new();
        adapter
            .reserve_transfer_attempt(&next_epoch.connection_id, Some(next_attempt_id.clone()))
            .expect("replacement route transfer reservation");
        assert!(!adapter.forget_epoch(&epoch));
        assert!(adapter
            .transfer_attempts
            .get(&next_epoch.connection_id)
            .is_some_and(|state| state.attempt_id.as_ref() == Some(&next_attempt_id)));
        assert!(adapter.forget_epoch(&next_epoch));
        adapter
            .translate_api_event(ApiEvent::TransferFailed {
                call_id: session_id.clone(),
                status_code: 503,
                reason: "late failure".into(),
            })
            .await;
        assert!(matches!(
            events.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        retire_test_session(&coordinator, &handle).await;
        drop(adapter);
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    #[tokio::test]
    async fn sip_data_message_requires_exact_live_dialog_and_supported_reliability() {
        let coordinator = UnifiedCoordinator::new(ApiConfig::local("data-message-dialog", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let session_id = SessionId::new();
        let handle = admit_test_session(&coordinator, &session_id).await;
        let epoch = adapter
            .ensure_mapped_epoch(session_id.clone())
            .expect("route mapping");
        let connection_id = epoch.connection_id.clone();

        let error = ConnectionAdapter::send_data_message(
            adapter.as_ref(),
            connection_id.clone(),
            DataMessage::reliable("context", "application/json", "{}"),
        )
        .await
        .expect_err("mapping without a dialog must fail closed");
        assert!(matches!(error, RvoipError::InvalidState(_)));

        let mut unsupported = DataMessage::reliable("context", "application/json", "{}");
        unsupported.reliability = rvoip_core::DataReliability::MaxLifetime {
            ordered: true,
            milliseconds: 1_000,
        };
        let error =
            ConnectionAdapter::send_data_message(adapter.as_ref(), connection_id, unsupported)
                .await
                .expect_err("SIP must not emulate an unsupported reliability policy");
        assert!(matches!(error, RvoipError::NotImplemented(_)));

        assert!(adapter.forget_epoch(&epoch));
        retire_test_session(&coordinator, &handle).await;
        drop(adapter);
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }
}

#[cfg(test)]
mod reject_terminal_owner_tests {
    use super::*;

    fn reject_owner(
        out_tx: &mpsc::Sender<OrchestratorAdapterEvent>,
        retained: &Arc<RetainedTasks>,
        connection_id: &ConnectionId,
    ) -> RejectTerminalOwner {
        RejectTerminalOwner {
            lifecycle: AdapterLifecycleSinkSlot::default(),
            out_tx: out_tx.clone(),
            retained_tasks: Arc::clone(retained),
            event: Some(AdapterEvent::Failed {
                connection_id: connection_id.clone(),
                detail: "session rejected locally: ServerError".to_owned(),
            }),
        }
    }

    #[tokio::test]
    async fn cancelled_reject_still_delivers_its_core_terminal_once() {
        let (out_tx, mut out_rx) = mpsc::channel(4);
        let retained = RetainedTasks::new();
        let cancelled = ConnectionId::new();
        let before = crate::cleanup_diag::session_cleanup_counters().cancelled_reject_terminals;
        // Model the orchestrator's attempt timeout dropping `reject` after
        // `forget_epoch` but before the network reject returned.
        let stalled_reject = async {
            let _owner = reject_owner(&out_tx, &retained, &cancelled);
            std::future::pending::<()>().await;
        };
        assert!(
            tokio::time::timeout(Duration::from_millis(10), stalled_reject)
                .await
                .is_err()
        );
        let delivered = tokio::time::timeout(Duration::from_secs(1), out_rx.recv())
            .await
            .expect("compensating terminal must be delivered")
            .expect("adapter event channel open");
        assert!(matches!(
            delivered,
            OrchestratorAdapterEvent::Public(AdapterEvent::Failed { ref connection_id, .. })
                if *connection_id == cancelled
        ));
        assert!(
            crate::cleanup_diag::session_cleanup_counters().cancelled_reject_terminals > before
        );
        retained.wait_idle().await;
        assert!(
            out_rx.try_recv().is_err(),
            "exactly one terminal per cancelled reject"
        );
    }

    #[tokio::test]
    async fn completed_reject_delivers_once_and_disarms_the_compensation() {
        let (out_tx, mut out_rx) = mpsc::channel(4);
        let retained = RetainedTasks::new();
        let connection_id = ConnectionId::new();
        reject_owner(&out_tx, &retained, &connection_id)
            .deliver("reject")
            .await;
        retained.wait_idle().await;
        assert_eq!(retained.count(), 0);
        assert!(matches!(
            out_rx.try_recv(),
            Ok(OrchestratorAdapterEvent::Public(AdapterEvent::Failed { connection_id: ref id, .. }))
                if *id == connection_id
        ));
        assert!(
            out_rx.try_recv().is_err(),
            "a completed reject must not deliver twice"
        );
    }
}

#[cfg(test)]
mod inbound_end_bound_tests {
    use super::*;

    fn never() -> futures::future::Pending<Result<(), ()>> {
        futures::future::pending()
    }

    /// The paused clock lands on the timer wheel's millisecond granularity.
    fn assert_near(elapsed: Duration, expected: Duration) {
        assert!(
            elapsed >= expected && elapsed < expected + Duration::from_millis(5),
            "elapsed {elapsed:?}, expected {expected:?}"
        );
    }

    /// A hangup whose session never takes its `HangupCall` transition: with
    /// the inline deadline off the backstop alone ends the wait.
    #[tokio::test(start_paused = true)]
    async fn inbound_end_backstop_bounds_a_hangup_that_never_completes() {
        let started = tokio::time::Instant::now();
        let joined =
            join_inbound_hangup(never(), None, Some(Duration::from_secs(10)), || false).await;
        assert_eq!(joined, InboundHangupJoin::BackstopExpired);
        assert_near(started.elapsed(), Duration::from_secs(10));
    }

    /// Before a BYE exists the inline deadline wins; once a BYE exists the
    /// wait continues, but only to the backstop.
    #[tokio::test(start_paused = true)]
    async fn inbound_end_backstop_keeps_the_inline_deadline_and_bounds_a_started_bye() {
        let five = Some(Duration::from_secs(5));
        let ten = Some(Duration::from_secs(10));
        let started = tokio::time::Instant::now();
        assert_eq!(
            join_inbound_hangup(never(), five, ten, || false).await,
            InboundHangupJoin::InlineDeadlineExpired
        );
        assert_near(started.elapsed(), Duration::from_secs(5));

        let started = tokio::time::Instant::now();
        assert_eq!(
            join_inbound_hangup(never(), five, ten, || true).await,
            InboundHangupJoin::BackstopExpired
        );
        assert_near(started.elapsed(), Duration::from_secs(10));

        // An inline deadline at or past the backstop never applies.
        let started = tokio::time::Instant::now();
        assert_eq!(
            join_inbound_hangup(never(), ten, five, || false).await,
            InboundHangupJoin::BackstopExpired
        );
        assert_near(started.elapsed(), Duration::from_secs(5));
    }

    #[tokio::test(start_paused = true)]
    async fn inbound_end_completed_hangup_is_returned_unchanged() {
        let hangup = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            Ok::<(), ()>(())
        };
        assert_eq!(
            join_inbound_hangup(
                hangup,
                Some(Duration::from_secs(5)),
                Some(Duration::from_secs(10)),
                || false
            )
            .await,
            InboundHangupJoin::Completed(Ok(()))
        );
        // Both bounds off means the unbounded join.
        let hangup = async {
            tokio::time::sleep(Duration::from_secs(3_600)).await;
            Err::<(), ()>(())
        };
        assert_eq!(
            join_inbound_hangup(hangup, None, None, || false).await,
            InboundHangupJoin::Completed(Err(()))
        );
    }
}

#[cfg(test)]
mod orphan_sweep_tests {
    use super::*;
    use crate::api::unified::SessionCleanupConfig;
    use crate::orphan_sweep::OrphanTracker;
    use crate::state_table::types::Role;

    const TTL: Duration = Duration::from_secs(6);

    async fn coordinator(name: &str, media_start: u16) -> Arc<UnifiedCoordinator> {
        UnifiedCoordinator::new(
            ApiConfig::local(name, 0).with_media_ports(media_start, media_start + 600),
        )
        .await
        .expect("orphan sweep coordinator")
    }

    /// One lifetime with real media (and so a media port), moved to `state`.
    async fn lifetime(
        coordinator: &UnifiedCoordinator,
        session_id: &SessionId,
        state: CallState,
    ) -> SessionRegistryHandle {
        let store = &coordinator.helpers.state_machine.store;
        store
            .create_session(session_id.clone(), Role::UAS, false)
            .await
            .expect("admit lifetime");
        let handle = store.lifecycle_handle(session_id).expect("exact lifetime");
        coordinator
            .allocate_media_for_test(session_id)
            .await
            .expect("allocate media");
        store
            .update_session_exact_with(&handle, None, |session| {
                session.call_state = state;
                session.entered_state_at = std::time::Instant::now();
            })
            .expect("move lifetime");
        handle
    }

    fn present(coordinator: &UnifiedCoordinator, handle: &SessionRegistryHandle) -> bool {
        coordinator
            .helpers
            .state_machine
            .store
            .get_session_retained_snapshot_exact(handle)
            .is_ok()
    }

    async fn wait_for_sessions(coordinator: &UnifiedCoordinator, expected: usize) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while coordinator.list_sessions().await.len() != expected {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("session count did not reach {expected}"));
    }

    /// A reclaim's claim drops after its outcome is counted.
    async fn wait_for_reclaims(adapter: &SipAdapter) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while !adapter.session_reclaims.is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("orphan reclaims finished");
    }

    async fn release(coordinator: &UnifiedCoordinator, handle: &SessionRegistryHandle) {
        coordinator
            .begin_force_reclaim_local_session_exact(handle)
            .await
            .finish()
            .await;
    }

    /// A setup abandoned after its route was retired has no owner left: no
    /// route, no rejection, no reclaim, no RTP and no watchdog. With the
    /// sweeper on (default TTL shortened to the minimum), the adapter's own
    /// maintenance task returns the session slot and its media port.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn abandoned_setup_is_swept_with_its_media_port_after_the_ttl() {
        let coordinator =
            UnifiedCoordinator::new(
                ApiConfig::local("orphan-sweep-abandoned", 0)
                    .with_media_ports(35_000, 35_100)
                    .with_session_cleanup(SessionCleanupConfig::default().with_orphan_session_ttl(
                        Some(SessionCleanupConfig::MIN_ORPHAN_SESSION_TTL),
                    )),
            )
            .await
            .expect("orphan sweep coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let ports_before = coordinator.allocated_media_port_count().await;
        let reclaims_before =
            crate::cleanup_diag::session_cleanup_counters().orphan_session_reclaims;

        let session_id = SessionId::new();
        let handle = lifetime(&coordinator, &session_id, CallState::AnsweringHangupPending).await;
        let epoch = adapter
            .ensure_mapped_epoch(session_id)
            .expect("the setup had a route");
        assert!(
            adapter.forget_epoch(&epoch),
            "the abandoned setup's route is retired"
        );
        assert!(coordinator.allocated_media_port_count().await > ports_before);

        tokio::time::timeout(Duration::from_secs(15), async {
            while present(&coordinator, &handle) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the abandoned setup was not released");
        assert_eq!(
            coordinator.allocated_media_port_count().await,
            ports_before,
            "the abandoned setup's media port is returned"
        );
        assert!(coordinator.list_sessions().await.is_empty());
        assert!(
            crate::cleanup_diag::session_cleanup_counters().orphan_session_reclaims
                > reclaims_before
        );
        drop(adapter);
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    /// The sweeper reclaims a lifetime that has had no route for the TTL, and
    /// only then. A live call with a route and a registration lifetime with
    /// none are never touched.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sweeper_reclaims_an_ownerless_session_after_the_ttl_and_spares_owned_ones() {
        let coordinator = coordinator("orphan-sweep-ttl", 33_000).await;
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let ports_before = coordinator.allocated_media_port_count().await;

        let active_id = SessionId::new();
        let active = lifetime(&coordinator, &active_id, CallState::Active).await;
        let active_epoch = adapter
            .ensure_mapped_epoch(active_id)
            .expect("active call route");
        let orphan_id = SessionId::new();
        let orphan = lifetime(&coordinator, &orphan_id, CallState::AnsweringHangupPending).await;
        let registration_id = SessionId::new();
        let registration = lifetime(&coordinator, &registration_id, CallState::Registered).await;
        let ports_with_calls = coordinator.allocated_media_port_count().await;
        assert!(ports_with_calls > ports_before);
        let before = crate::cleanup_diag::session_cleanup_counters();

        let mut tracker = OrphanTracker::default();
        let started = tokio::time::Instant::now();
        assert_eq!(
            adapter.orphan_sweep_pass(&mut tracker, started, TTL).await,
            0
        );
        assert_eq!(tracker.tracked(), 1, "only the routeless call is an orphan");
        assert_eq!(
            adapter.orphan_sessions_by_state(),
            vec![("AnsweringHangupPending", 1)]
        );
        assert_eq!(
            adapter
                .orphan_sweep_pass(&mut tracker, started + TTL / 2, TTL)
                .await,
            0,
            "nothing is reclaimed before the TTL"
        );
        assert!(present(&coordinator, &orphan));
        assert_eq!(
            adapter
                .orphan_sweep_pass(&mut tracker, started + TTL, TTL)
                .await,
            1
        );

        // The reclaim drops the orphan from `list_sessions` as soon as it
        // quiesces the lifetime, but removes the retained cell and returns
        // the media port only when it finishes. Join the reclaim itself
        // before checking what it left behind.
        wait_for_reclaims(&adapter).await;
        assert!(!present(&coordinator, &orphan));
        assert_eq!(coordinator.list_sessions().await.len(), 2);
        assert!(
            present(&coordinator, &active),
            "a call with a route is never reclaimed"
        );
        assert!(
            present(&coordinator, &registration),
            "registration lifetimes are never swept"
        );
        assert!(coordinator.allocated_media_port_count().await < ports_with_calls);
        let after = crate::cleanup_diag::session_cleanup_counters();
        assert!(after.orphan_session_reclaims > before.orphan_session_reclaims);
        assert!(after.orphan_session_reclaims_forced > before.orphan_session_reclaims_forced);

        // Later passes leave the live call and the registration alone.
        assert_eq!(
            adapter
                .orphan_sweep_pass(&mut tracker, started + TTL * 3, TTL)
                .await,
            0
        );
        assert_eq!(tracker.tracked(), 0);
        assert!(adapter.orphan_sessions_by_state().is_empty());

        assert!(adapter.forget_epoch(&active_epoch));
        release(&coordinator, &active).await;
        release(&coordinator, &registration).await;
        assert!(coordinator.list_sessions().await.is_empty());
        assert_eq!(coordinator.allocated_media_port_count().await, ports_before);
        drop(adapter);
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    /// A lifetime whose retained reclaim is already running (the inbound end
    /// reclaim) is owned: the sweeper never starts a second one for it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sweeper_skips_a_session_whose_reclaim_is_in_flight() {
        let coordinator = coordinator("orphan-sweep-claimed", 36_000).await;
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let session_id = SessionId::new();
        let handle = lifetime(&coordinator, &session_id, CallState::Terminated).await;
        let claim = SessionReclaimClaim {
            jobs: Arc::clone(&adapter.session_reclaims),
            handle: handle.clone(),
        };
        adapter.session_reclaims.insert(handle.clone(), ());

        let mut tracker = OrphanTracker::default();
        let started = tokio::time::Instant::now();
        assert_eq!(
            adapter.orphan_sweep_pass(&mut tracker, started, TTL).await,
            0
        );
        assert_eq!(
            adapter
                .orphan_sweep_pass(&mut tracker, started + TTL * 2, TTL)
                .await,
            0
        );
        assert_eq!(tracker.tracked(), 0);
        assert!(present(&coordinator, &handle));

        // Once the claim drops, the lifetime is ownerless and its clock starts.
        drop(claim);
        assert!(adapter.session_reclaims.is_empty());
        assert_eq!(
            adapter
                .orphan_sweep_pass(&mut tracker, started + TTL * 3, TTL)
                .await,
            0
        );
        assert_eq!(
            adapter
                .orphan_sweep_pass(&mut tracker, started + TTL * 4, TTL)
                .await,
            1
        );
        wait_for_sessions(&coordinator, 0).await;
        wait_for_reclaims(&adapter).await;
        drop(adapter);
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }

    /// A burst of failed and abandoned setups, in every state a signaling
    /// overload can leave them: never routed (rejected or dropped before the
    /// translator mapped them) or routed and then retired (`reject`, inbound
    /// `end`). Session and media-port counts return to their starting values
    /// within one TTL plus a pass.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_and_port_counts_return_to_zero_after_a_failed_setup_burst() {
        const BURST: usize = 48;
        let coordinator = coordinator("orphan-sweep-burst", 34_000).await;
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let ports_before = coordinator.allocated_media_port_count().await;
        let states = [
            CallState::Ringing,
            CallState::Answering,
            CallState::AnsweringHangupPending,
            CallState::Terminated,
        ];
        for index in 0..BURST {
            let session_id = SessionId::new();
            lifetime(&coordinator, &session_id, states[index % states.len()]).await;
            if index % 2 == 0 {
                let epoch = adapter.ensure_mapped_epoch(session_id).expect("route");
                assert!(
                    adapter.forget_epoch(&epoch),
                    "the failed setup's route is retired"
                );
            }
        }
        assert_eq!(coordinator.list_sessions().await.len(), BURST);
        assert!(coordinator.allocated_media_port_count().await >= ports_before + BURST);

        let mut tracker = OrphanTracker::default();
        let started = tokio::time::Instant::now();
        assert_eq!(
            adapter.orphan_sweep_pass(&mut tracker, started, TTL).await,
            0
        );
        assert_eq!(tracker.tracked(), BURST);
        assert_eq!(
            adapter
                .orphan_sweep_pass(&mut tracker, started + TTL, TTL)
                .await,
            BURST
        );

        wait_for_sessions(&coordinator, 0).await;
        wait_for_reclaims(&adapter).await;
        assert_eq!(coordinator.allocated_media_port_count().await, ports_before);
        assert!(adapter.session_reclaims.is_empty());
        assert_eq!(
            adapter.orphan_reclaim_slots.available_permits(),
            crate::orphan_sweep::ORPHAN_RECLAIM_CONCURRENCY
        );
        assert_eq!(
            adapter
                .orphan_sweep_pass(&mut tracker, started + TTL * 2, TTL)
                .await,
            0
        );
        drop(adapter);
        coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown");
    }
}
