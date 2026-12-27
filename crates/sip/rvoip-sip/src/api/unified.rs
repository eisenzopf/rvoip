//! Lower-level session orchestration API.
//!
//! [`UnifiedCoordinator`] is the shared engine underneath [`StreamPeer`] and
//! [`CallbackPeer`]. It exposes explicit [`SessionId`] values and direct
//! methods for call creation, incoming-call resolution, registration
//! lifecycle management, event subscription, transfer primitives, audio
//! bridging, and media control.
//!
//! Use this module directly when you are building an application framework on
//! top of `rvoip-sip`: B2BUA logic, gateways, carrier-facing services,
//! custom peer abstractions, or multi-leg call orchestration. It is also the
//! surface that exposes deterministic registration shutdown and metadata such
//! as registrar-accepted expiry, refresh timing, Service-Route, and GRUU. For
//! ordinary client/test code, [`StreamPeer`] is usually more ergonomic. For
//! reactive server endpoints, [`CallbackPeer`] is usually the better starting
//! point.
//!
//! Outbound calls flow through one builder, [`UnifiedCoordinator::invite`],
//! with chainable modifiers — `.with_credentials(...)` for per-call digest
//! auth, `.with_pai(...)` for per-call `P-Asserted-Identity`, and
//! `.with_headers(...)` through [`crate::api::headers::SipRequestOptions`]
//! for caller-supplied typed headers on the
//! first INVITE. Terminate the chain with `.send()`.
//!
//! # Example
//!
//! ```rust,no_run
//! use rvoip_sip::{Config, Event, Result, UnifiedCoordinator};
//!
//! # async fn example() -> Result<()> {
//! let coordinator = UnifiedCoordinator::new(Config::local("app", 5060)).await?;
//! let mut events = coordinator.events().await?;
//!
//! let call_id = coordinator
//!     .invite(Some("sip:app@127.0.0.1:5060".to_string()), "sip:bob@127.0.0.1:5070")
//!     .send()
//!     .await?;
//!
//! while let Some(event) = events.next().await {
//!     match event {
//!         Event::CallAnswered { call_id: id, .. } if id == call_id => {
//!             coordinator.send_dtmf(&call_id, '1').await?;
//!             coordinator.hangup(&call_id).await?;
//!         }
//!         Event::CallEnded { call_id: id, .. } if id == call_id => break,
//!         Event::CallFailed { call_id: id, .. } if id == call_id => break,
//!         _ => {}
//!     }
//! }
//! # Ok(())
//! # }
//! ```
//!
//! [`CallbackPeer`]: crate::api::callback_peer::CallbackPeer
//! [`StreamPeer`]: crate::api::stream_peer::StreamPeer

#![deny(missing_docs)]

use crate::adapters::dialog_adapter::StandaloneRequestOptions;
use crate::adapters::{CausalDialogToSessionIngress, DialogAdapter, MediaAdapter};
use crate::api::lifecycle::{
    CallLifecycleSnapshot, ExactTerminalClaim, ExactTerminalCompletion, LifecycleIndex,
    SessionEventPublisher,
};
use crate::auth::SipClientAuth;
use crate::errors::{Result, SessionError};
use crate::retained_tasks::RetainedTasks;
use crate::session_lifecycle::{SessionLeaseAuthority, TeardownOutcome};
use crate::session_registry::{PendingInboundBundle, SessionRegistry, SessionRegistryHandle};
use crate::session_store::SessionStore;
use crate::state_machine::{ProcessEventResult, StateMachine, StateMachineHelpers};
use crate::state_table::types::{Action, EventType, Role, SessionId};
use crate::types::CallState;
use crate::types::{IncomingCallInfo, SessionInfo};
// Callback system removed - using event-driven approach
use futures::FutureExt;
use rvoip_infra_common::events::coordinator::GlobalEventCoordinator;
use rvoip_media_core::types::AudioFrame;
use rvoip_rtp_core::transport::{
    DEFAULT_RTP_PORT_RANGE_END, DEFAULT_RTP_PORT_RANGE_START, MIN_PORT,
};
use rvoip_sip_core::types::sdp::CryptoSuite;
use rvoip_sip_core::types::{headers::HeaderAccess, headers::HeaderName, Method};
use rvoip_sip_core::{Request, Response};
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, RwLock};

pub use rvoip_media_core::relay::controller::{
    AudioSource, BridgeError, BridgeHandle, BridgeMode, MediaSessionControllerConfig,
};
pub use rvoip_rtp_core::executor::{MediaExecutorConfig, MediaExecutorMode};
pub use rvoip_rtp_core::task_runtime::{MediaLanes, MediaRuntimeConfig};
pub use rvoip_rtp_core::transport::{SymmetricRtpLatchPolicy, SymmetricRtpPolicy};
pub use rvoip_rtp_core::{RtpSessionBufferConfig, RtpTransportBufferConfig};
pub use rvoip_sip_core::validation::UasCapabilities;
pub use rvoip_sip_dialog::api::RelUsage;
pub use rvoip_sip_dialog::api::SipTlsProxyFlowPolicy;
pub use rvoip_sip_dialog::api::{OptionsPolicy, OptionsReadiness};
pub use rvoip_sip_dialog::subscription::{SubscriptionAdmission, SubscriptionPolicy};

const MAX_INBOUND_INVITE_OBSERVERS: usize = 16;
const OUTBOUND_DISPATCH_JOIN_FAILURE: &str = "SIP outbound dispatch task failed (class=join)";
/// RFC 4028 §5: the smallest permitted `Min-SE` (and so session interval).
const RFC4028_MIN_SE_FLOOR_SECS: u32 = 90;

type OutboundDispatchResult =
    std::result::Result<ProcessEventResult, Box<dyn std::error::Error + Send + Sync>>;

fn map_state_machine_dispatch_error(
    error: Box<dyn std::error::Error + Send + Sync>,
) -> SessionError {
    match error.downcast::<SessionError>() {
        Ok(error) => *error,
        Err(_) => SessionError::InternalError(
            "SIP outbound dispatch failed (class=state-machine)".to_string(),
        ),
    }
}

/// Owns a spawned outbound state-machine dispatch until it is joined.
///
/// The state-machine to dialog to transport poll chain is intentionally run
/// from the root of a fresh Tokio task. Keeping this abort-on-drop owner around
/// the join preserves cancellation semantics instead of detaching signaling
/// work when the public builder future is cancelled.
struct AbortOutboundDispatchTaskOnDrop {
    handle: tokio::task::JoinHandle<OutboundDispatchResult>,
    stage_claim: Option<Arc<crate::state_machine::executor::StageDispatchClaim>>,
    armed: bool,
}

/// Map a state-machine error from a REGISTER flow to the public error.
///
/// REGISTER dispatch failures (which carry a
/// [`RegisterDispatchReason`](crate::errors::RegisterDispatchReason)) and
/// REGISTER authentication failures are already typed and redacted, so they
/// reach the caller unchanged instead of being flattened into
/// `InternalError`.
fn registration_trigger_error(
    context: &'static str,
    error: Box<dyn std::error::Error + Send + Sync>,
) -> SessionError {
    match error.downcast::<SessionError>() {
        Ok(error)
            if error.register_dispatch_reason().is_some()
                || matches!(*error, SessionError::RegisterAuthConstructionFailed) =>
        {
            *error
        }
        Ok(error) => SessionError::InternalError(format!("{context}: {error}")),
        Err(error) => SessionError::InternalError(format!("{context}: {error}")),
    }
}

#[cfg(test)]
mod guarded_outbound_dispatch_tests {
    use super::{
        map_state_machine_dispatch_error, AbortOutboundDispatchTaskOnDrop, OutboundDispatchResult,
    };
    use crate::errors::SessionError;
    use crate::session_store::SessionState;
    use crate::state_machine::executor::{
        PendingOptionsSlot, ProcessEventResult, StageDispatchClaim,
    };
    use crate::state_table::{Role, SessionId};
    use crate::types::CallState;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn outbound_dispatch_preserves_typed_conflict() {
        let error = map_state_machine_dispatch_error(Box::new(SessionError::Conflict {
            method: rvoip_sip_core::Method::Info,
        }));
        assert!(matches!(
            error,
            SessionError::Conflict {
                method: rvoip_sip_core::Method::Info
            }
        ));
    }

    #[test]
    fn outbound_dispatch_redacts_unknown_state_machine_error() {
        let error =
            map_state_machine_dispatch_error("lower-layer request and credential detail".into());
        assert!(matches!(
            error,
            SessionError::InternalError(detail)
                if detail == "SIP outbound dispatch failed (class=state-machine)"
        ));
    }

    fn completed_dispatch() -> OutboundDispatchResult {
        Ok(ProcessEventResult {
            old_state: CallState::Active,
            next_state: None,
            transition: None,
            actions_executed: Vec::new(),
            events_published: Vec::new(),
        })
    }

    fn info_claim(session: &mut SessionState) -> Arc<StageDispatchClaim> {
        let options = Arc::new(rvoip_sip_dialog::api::unified::InfoRequestOptions::default());
        session.pending_info_options = Some(Arc::clone(&options));
        Arc::new(StageDispatchClaim::new(PendingOptionsSlot::Info(options)))
    }

    #[tokio::test]
    async fn dropping_public_dispatch_before_claim_aborts_task() {
        let mut session = SessionState::new(
            SessionId("public-cancel-before-claim".to_string()),
            Role::UAC,
        );
        let claim = info_claim(&mut session);
        let (sent, received) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            tokio::task::yield_now().await;
            let _ = sent.send(());
            completed_dispatch()
        });
        let owner = AbortOutboundDispatchTaskOnDrop::with_stage_claim(task, claim);
        drop(owner);

        assert!(
            tokio::time::timeout(Duration::from_secs(1), received)
                .await
                .expect("aborted task retained its sender")
                .is_err(),
            "pre-claim cancellation must abort the spawned dispatch"
        );
    }

    #[tokio::test]
    async fn dropping_public_dispatch_after_claim_detaches_task() {
        let mut session = SessionState::new(
            SessionId("public-cancel-after-claim".to_string()),
            Role::UAC,
        );
        let claim = info_claim(&mut session);
        claim.claim_exact(&mut session).unwrap();
        let (sent, received) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            tokio::task::yield_now().await;
            let _ = sent.send(());
            completed_dispatch()
        });
        let owner = AbortOutboundDispatchTaskOnDrop::with_stage_claim(task, claim);
        drop(owner);

        tokio::time::timeout(Duration::from_secs(1), received)
            .await
            .expect("claimed dispatch was aborted")
            .expect("claimed dispatch dropped before its work completed");
    }
}

impl AbortOutboundDispatchTaskOnDrop {
    fn new(handle: tokio::task::JoinHandle<OutboundDispatchResult>) -> Self {
        Self {
            handle,
            stage_claim: None,
            armed: true,
        }
    }

    fn with_stage_claim(
        handle: tokio::task::JoinHandle<OutboundDispatchResult>,
        stage_claim: Arc<crate::state_machine::executor::StageDispatchClaim>,
    ) -> Self {
        Self {
            handle,
            stage_claim: Some(stage_claim),
            armed: true,
        }
    }

    async fn join(mut self) -> std::result::Result<OutboundDispatchResult, tokio::task::JoinError> {
        let result = (&mut self.handle).await;
        self.armed = false;
        result
    }
}

impl Drop for AbortOutboundDispatchTaskOnDrop {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let abort = self
            .stage_claim
            .as_ref()
            .is_none_or(|claim| claim.cancel_before_claim());
        if abort {
            self.handle.abort();
        }
    }
}

/// Authenticated inbound INVITE material exposed only to internal adapter
/// observers before the public `IncomingCall` event is published. `request`
/// is absent when the compatibility event did not retain parseable raw bytes;
/// the authenticated principal is still delivered atomically in that case.
///
/// This deliberately bypasses `SessionRegistry::pending_incoming_request`,
/// whose compatibility slot is not keyed by session and therefore is unsafe
/// for concurrent call routing.
#[derive(Clone)]
pub(crate) struct InboundInviteObservation {
    pub(crate) session_id: SessionId,
    /// Source IP of the transport flow or datagram that carried the INVITE,
    /// taken from the transport event, never from a SIP header.
    pub(crate) observed_peer_address: Option<std::net::IpAddr>,
    pub(crate) request: Option<Arc<Request>>,
    pub(crate) principal: Option<rvoip_core_traits::identity::AuthenticatedPrincipal>,
}

pub(crate) type InboundInviteObserver =
    Arc<dyn Fn(InboundInviteObservation) + Send + Sync + 'static>;

/// SIP TLS operating mode for signalling transports.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SipTlsMode {
    /// Disable SIP TLS transport.
    #[default]
    Disabled,
    /// Dial outbound TLS connections only. This is the normal mode for
    /// registering to an upstream proxy/B2BUA such as Asterisk; no local
    /// certificate/key is required.
    ClientOnly,
    /// Bind a SIP TLS listener only. Requires a local certificate/key.
    ServerOnly,
    /// Bind a listener and support outbound TLS dials. Requires a local
    /// certificate/key for the listener side.
    ClientAndServer,
}

/// How this UA expects SIP peers to reach the Contact it advertises.
///
/// This is intentionally separate from [`SipTlsMode`]. The TLS mode controls
/// sockets; the contact mode controls the SIP registration/routing contract.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SipContactMode {
    /// Advertise a Contact address that peers can dial directly. For SIP TLS
    /// this normally means a local TLS listener and listener certificate/key.
    #[default]
    ReachableContact,
    /// RFC 5626 SIP Outbound: advertise outbound Contact parameters and
    /// receive inbound requests over the registered connection-oriented flow.
    RegisteredFlowRfc5626,
    /// Asterisk/PBX symmetric transport style: keep the registration flow
    /// alive and accept inbound requests on that flow without requiring the
    /// registrar to echo RFC 5626 Contact parameters.
    RegisteredFlowSymmetric,
}

/// SRTP key-agreement mechanism used when [`Config::offer_srtp`] is enabled.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum SrtpKeyingMode {
    /// SDP Security Descriptions (RFC 4568).
    #[default]
    Sdes,
    /// DTLS-SRTP with SDP fingerprint binding (RFC 5763/5764).
    ///
    /// Keys come from a DTLS handshake on the media port after the
    /// offer/answer commits. If that handshake fails (it times out after
    /// 10 s, the peer presents a certificate its `a=fingerprint` does not
    /// name, or it fails otherwise), the call cannot carry secure media and
    /// rvoip ends it: [`Event::MediaSecurityFailed`](crate::Event::MediaSecurityFailed)
    /// first, then BYE once answered, CANCEL before an outbound call is
    /// answered, or `488 Not Acceptable Here` before an inbound call is
    /// answered, each with `Reason: SIP;cause=488;text="DTLS-SRTP handshake
    /// failed"` (RFC 3326), then the usual terminal event. A failed handshake
    /// on a separate RTCP port ([`Config::rtcp_non_mux`]) only leaves the
    /// call without RTCP.
    DtlsSrtp,
}

/// DTLS connection role advertised in an outgoing SIP SDP offer.
///
/// [`DtlsSetupRole::Actpass`] is the standards-oriented default. Endpoints
/// behind NAT can select [`DtlsSetupRole::Active`] so they initiate the DTLS
/// handshake after the answer arrives instead of waiting for an inbound
/// ClientHello that may not reach their private media address.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum DtlsSetupRole {
    /// Let the answerer choose which endpoint initiates DTLS.
    #[default]
    Actpass,
    /// Advertise `a=setup:active` and initiate DTLS as the client.
    Active,
    /// Advertise `a=setup:passive` and wait for the peer to initiate DTLS.
    Passive,
}

impl DtlsSetupRole {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Actpass => "actpass",
            Self::Active => "active",
            Self::Passive => "passive",
        }
    }
}

/// DTLS role this stack takes when it answers an SDP offer of
/// `a=setup:actpass`, which leaves the choice to the answerer.
///
/// [`DtlsActpassAnswerRole::Active`] is the default: RFC 5763 §5 and JSEP
/// (RFC 8829 §5.3.1) recommend it, because the answerer can send its
/// ClientHello as soon as it answers, and because an answerer behind NAT
/// opens its own media path by sending first.
/// [`DtlsActpassAnswerRole::Passive`] makes this stack wait for the offerer's
/// ClientHello instead; use it only for a peer that cannot act as the DTLS
/// server. A passive answerer whose media address the offerer cannot reach
/// first (NAT without ICE) waits for a ClientHello that never arrives, and
/// the call fails its DTLS handshake.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum DtlsActpassAnswerRole {
    /// Answer `a=setup:active` and initiate DTLS as the client.
    #[default]
    Active,
    /// Answer `a=setup:passive` and wait for the offerer to initiate DTLS.
    Passive,
}

/// Named SRTP suite offer policies for common PBX/carrier interop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SrtpSuitePolicy {
    /// Conservative default: AES-128 CM suites, strongest auth tag first.
    Default,
    /// FreeSWITCH-compatible SDES policy: offer AES-256 CM and AES-128 CM
    /// suites in a deliberate preference order while avoiding AEAD-GCM until
    /// rtp-core supports it end to end.
    FreeSwitchCompatible,
}

/// Validation policy for Base64 key material in RFC 4568 `a=crypto` lines.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum SdesBase64Mode {
    /// Accept canonical Base64 and the interoperable form that omits only the
    /// trailing `=` padding. All other malformed encodings and decoded-length
    /// mismatches remain errors.
    #[default]
    Compatible,
    /// Require the canonical RFC 4648 representation, including any trailing
    /// `=` padding required by the selected SDES suite.
    Strict,
}

impl SrtpSuitePolicy {
    /// Suites to advertise for this policy, in local preference order.
    pub fn suites(self) -> Vec<CryptoSuite> {
        match self {
            Self::Default => vec![
                CryptoSuite::AesCm128HmacSha1_80,
                CryptoSuite::AesCm128HmacSha1_32,
            ],
            Self::FreeSwitchCompatible => vec![
                CryptoSuite::AesCm256HmacSha1_80,
                CryptoSuite::AesCm128HmacSha1_80,
                CryptoSuite::AesCm256HmacSha1_32,
                CryptoSuite::AesCm128HmacSha1_32,
            ],
        }
    }
}

/// Media allocation behavior for SIP sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaMode {
    /// Allocate media-core RTP sessions and RTP ports normally.
    Enabled,
    /// Skip media-core RTP allocation while still emitting SDP.
    ///
    /// The configured `sdp_rtp_port` is advertised unless
    /// [`Config::media_public_addr`] carries a nonzero port, in which case the
    /// explicit public media port is advertised.
    SignalingOnly {
        /// RTP port to advertise in SDP when no public media port override is set.
        sdp_rtp_port: u16,
    },
}

/// SIP media NAT behavior kept as a source-compatible sidecar to [`Config`].
///
/// Existing `Config` struct literals and constructors remain unchanged. Use
/// [`UnifiedCoordinator::new_with_nat`] when overriding the secure default.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SipNatConfig {
    /// Bounded source-learning/rebinding policy for RTP destinations.
    pub symmetric_rtp: SymmetricRtpPolicy,
}

impl SipNatConfig {
    /// Replace the default bounded symmetric-RTP policy.
    pub const fn with_symmetric_rtp_policy(mut self, policy: SymmetricRtpPolicy) -> Self {
        self.symmetric_rtp = policy;
        self
    }

    fn validate(self) -> Result<()> {
        self.symmetric_rtp
            .validate()
            .map_err(|detail| SessionError::ConfigError(detail.to_string()))
    }
}

/// Bounds on the SIP session cleanup the [`SipAdapter`](crate::adapter::SipAdapter)
/// owns.
///
/// The defaults bound every wait an inbound `ConnectionAdapter::end` makes, so
/// an ended call always hands its terminal to the orchestrator and leaves the
/// session store even when its hangup cannot make progress. `None` restores
/// the unbounded wait.
///
/// Only the adapter's waiter stops at a bound: the coordinator's retained
/// hangup keeps running, and a call whose hangup failed is reclaimed by a
/// bounded retained task that ends in a counted session-slot release (see
/// [`crate::cleanup_diag::session_cleanup_counters`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct SessionCleanupConfig {
    /// Deadline on an inbound end's hangup join while no BYE transaction
    /// exists yet. When it passes, the end delivers its terminal, returns an
    /// error and hands the call to the retained reclaim. Once a BYE
    /// transaction exists its own Timer F bounds the join, so this deadline
    /// is waived. A deadline at or past [`Self::inbound_end_backstop`] never
    /// applies. Default: `Some(5 s)`. Must be nonzero when set.
    pub inline_hangup_deadline: Option<Duration>,

    /// Absolute bound on an inbound end's hangup join, whether or not a BYE
    /// transaction exists. When it passes, the end delivers its terminal,
    /// returns an error and hands the call to the retained reclaim.
    /// Default: `Some(10 s)`. Valid values are 1 s to 600 s.
    pub inbound_end_backstop: Option<Duration>,

    /// Arm the accepted-call watchdog for a local hangup that has to wait
    /// for the ACK. A UAS that hangs up after its 200 OK and before the ACK
    /// waits in `AnsweringHangupPending` before it may send BYE; with the ACK
    /// lost, only this watchdog
    /// ([`Config::setup_teardown_timeout_secs`]) ends the call and releases
    /// its session and media port. `false` keeps the cancellation watchdog,
    /// which does not watch that state. Default: `true`.
    pub pending_hangup_watchdog: bool,

    /// How long a call session may go without an owner, and without
    /// receiving RTP, before the [`SipAdapter`](crate::adapter::SipAdapter)
    /// reclaims it.
    ///
    /// A session's owner is the adapter route that maps it to an
    /// orchestrator connection, an in-flight inbound rejection, or a
    /// retained reclaim. A setup abandoned on a path that loses all of them
    /// would otherwise keep its session slot and media port for good. The
    /// adapter checks every sixth of the TTL (1 s to 10 s). An ownerless
    /// session past the TTL gets a bounded reclaim: a BYE first when the call
    /// is established, then the forced local cleanup (dialog, media port,
    /// session slot). Registration, subscription, messaging and `Idle`
    /// sessions are never reclaimed, and neither is a session whose RTP is
    /// still arriving.
    ///
    /// Only coordinators with a `SipAdapter` run the sweeper, and it treats
    /// every call session the adapter does not route as ownerless. Calls
    /// placed directly on a coordinator that also has a `SipAdapter` are
    /// reclaimed once they have been silent for the TTL; turn the sweeper off
    /// for such mixed use.
    ///
    /// The TTL should exceed every owner that ends a session on its own: the
    /// setup/teardown watchdog ([`Config::setup_teardown_timeout_secs`]),
    /// [`Self::inbound_end_backstop`] and INVITE Timer B/H (32 s).
    /// Default: `Some(60 s)`. Valid values are 5 s to 1 h; `None` turns the
    /// sweeper off.
    pub orphan_session_ttl: Option<Duration>,
}

impl Default for SessionCleanupConfig {
    fn default() -> Self {
        Self {
            inline_hangup_deadline: Some(Self::DEFAULT_INLINE_HANGUP_DEADLINE),
            inbound_end_backstop: Some(Self::DEFAULT_INBOUND_END_BACKSTOP),
            pending_hangup_watchdog: true,
            orphan_session_ttl: Some(Self::DEFAULT_ORPHAN_SESSION_TTL),
        }
    }
}

impl SessionCleanupConfig {
    /// Default [`Self::inline_hangup_deadline`].
    pub const DEFAULT_INLINE_HANGUP_DEADLINE: Duration = Duration::from_secs(5);
    /// Default [`Self::inbound_end_backstop`].
    pub const DEFAULT_INBOUND_END_BACKSTOP: Duration = Duration::from_secs(10);
    /// Smallest accepted [`Self::inbound_end_backstop`].
    pub const MIN_INBOUND_END_BACKSTOP: Duration = Duration::from_secs(1);
    /// Largest accepted [`Self::inbound_end_backstop`].
    pub const MAX_INBOUND_END_BACKSTOP: Duration = Duration::from_secs(600);
    /// Default [`Self::orphan_session_ttl`].
    pub const DEFAULT_ORPHAN_SESSION_TTL: Duration = Duration::from_secs(60);
    /// Smallest accepted [`Self::orphan_session_ttl`].
    pub const MIN_ORPHAN_SESSION_TTL: Duration = Duration::from_secs(5);
    /// Largest accepted [`Self::orphan_session_ttl`].
    pub const MAX_ORPHAN_SESSION_TTL: Duration = Duration::from_secs(3_600);

    /// Set or clear [`Self::inline_hangup_deadline`].
    pub const fn with_inline_hangup_deadline(mut self, deadline: Option<Duration>) -> Self {
        self.inline_hangup_deadline = deadline;
        self
    }

    /// Set or clear [`Self::inbound_end_backstop`].
    pub const fn with_inbound_end_backstop(mut self, backstop: Option<Duration>) -> Self {
        self.inbound_end_backstop = backstop;
        self
    }

    /// Set [`Self::pending_hangup_watchdog`].
    pub const fn with_pending_hangup_watchdog(mut self, enabled: bool) -> Self {
        self.pending_hangup_watchdog = enabled;
        self
    }

    /// Set or clear [`Self::orphan_session_ttl`].
    pub const fn with_orphan_session_ttl(mut self, ttl: Option<Duration>) -> Self {
        self.orphan_session_ttl = ttl;
        self
    }

    fn validate(&self) -> Result<()> {
        if self.inline_hangup_deadline == Some(Duration::ZERO) {
            return Err(SessionError::ConfigError(
                "session_cleanup.inline_hangup_deadline must be nonzero when set".to_string(),
            ));
        }
        if let Some(backstop) = self.inbound_end_backstop {
            if !(Self::MIN_INBOUND_END_BACKSTOP..=Self::MAX_INBOUND_END_BACKSTOP)
                .contains(&backstop)
            {
                return Err(SessionError::ConfigError(format!(
                    "session_cleanup.inbound_end_backstop must be between {:?} and {:?} when set",
                    Self::MIN_INBOUND_END_BACKSTOP,
                    Self::MAX_INBOUND_END_BACKSTOP
                )));
            }
        }
        if let Some(ttl) = self.orphan_session_ttl {
            if !(Self::MIN_ORPHAN_SESSION_TTL..=Self::MAX_ORPHAN_SESSION_TTL).contains(&ttl) {
                return Err(SessionError::ConfigError(format!(
                    "session_cleanup.orphan_session_ttl must be between {:?} and {:?} when set",
                    Self::MIN_ORPHAN_SESSION_TTL,
                    Self::MAX_ORPHAN_SESSION_TTL
                )));
            }
        }
        Ok(())
    }
}

/// Construction-time options kept outside [`Config`].
///
/// They were split out while `Config` could still be built with a struct
/// literal (before 0.4, which made it `#[non_exhaustive]`), so that adding
/// them did not break existing callers.
///
/// The default preserves the existing bounded NAT policy and accepts canonical
/// SDES Base64 plus the interoperable form that omits trailing padding.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub struct SipRuntimeConfig {
    nat: SipNatConfig,
    sdes_base64_mode: SdesBase64Mode,
    symmetric_rtp_latch: SymmetricRtpLatchPolicy,
}

impl SipRuntimeConfig {
    /// Replace the SIP/RTP NAT policy.
    pub const fn with_nat(mut self, nat: SipNatConfig) -> Self {
        self.nat = nat;
        self
    }

    /// Select the inbound RFC 4568 SDES Base64 validation policy.
    ///
    /// Outbound SDP remains canonical in both modes.
    pub const fn with_sdes_base64_mode(mut self, mode: SdesBase64Mode) -> Self {
        self.sdes_base64_mode = mode;
        self
    }

    /// Choose which inbound sources may set a call's initial symmetric-RTP
    /// latch (where outbound media goes). The default,
    /// [`SymmetricRtpLatchPolicy::LearnAtSetup`], latches the SDP-signalled
    /// address and SRTP-authenticated sources at once, and plain RTP from
    /// any other source only after a short same-SSRC probation, so one
    /// spoofed packet cannot capture the call. It learns only at call setup
    /// and after the SDP address changes; once latched, other sources are
    /// refused, and the SDP address reclaims a latch learned elsewhere.
    /// Unencrypted RTP can still lose the setup-time race to an off-path
    /// sender that completes probation first; SRTP or ICE closes that.
    /// [`SymmetricRtpLatchPolicy::NatAware`] is the stricter opt-in (plain
    /// RTP from another IP only when the SDP address is private, CGNAT,
    /// link-local or unspecified), and [`SymmetricRtpLatchPolicy::Any`]
    /// restores the legacy first-packet-wins behaviour.
    pub const fn with_symmetric_rtp_latch_policy(mut self, latch: SymmetricRtpLatchPolicy) -> Self {
        self.symmetric_rtp_latch = latch;
        self
    }

    /// Return the configured symmetric-RTP latch policy.
    pub const fn symmetric_rtp_latch_policy(self) -> SymmetricRtpLatchPolicy {
        self.symmetric_rtp_latch
    }

    /// Return the configured SIP/RTP NAT policy.
    pub const fn nat(self) -> SipNatConfig {
        self.nat
    }

    /// Return the configured inbound SDES Base64 policy.
    pub const fn sdes_base64_mode(self) -> SdesBase64Mode {
        self.sdes_base64_mode
    }
}

#[derive(Debug, Clone, Copy)]
enum SetupTeardownTimeoutTerminal {
    Cancelled,
    Failed,
}

/// Established-dialog states whose `HangupCall` row sends BYE (RFC 3261
/// §15.1). A hangup from any of them joins the exact BYE transaction before
/// it reports success, exactly as from `Active`.
fn local_hangup_sends_bye(state: CallState) -> bool {
    matches!(
        state,
        CallState::Active
            | CallState::HoldPending
            | CallState::OnHold
            | CallState::Resuming
            | CallState::Muted
            | CallState::Bridged
    )
}

/// The watchdog a local hangup arms once its transition has committed.
///
/// A UAS hangup after 200 OK waits in `AnsweringHangupPending` for the ACK
/// before it may send BYE. That state needs the accepted-call watchdog (its
/// `DialogTimeout` row ends the call and cleans dialog and media); every other
/// non-terminal hangup outcome keeps the cancellation watchdog. With
/// `pending_hangup_watchdog` off the cancellation watchdog is armed in every
/// case, and it watches nothing in `AnsweringHangupPending`.
fn local_hangup_watchdog_kind(
    state_after_hangup: Option<CallState>,
    pending_hangup_watchdog: bool,
) -> SetupTeardownWatchdogKind {
    match state_after_hangup {
        Some(CallState::AnsweringHangupPending) if pending_hangup_watchdog => {
            SetupTeardownWatchdogKind::AcceptedCall
        }
        _ => SetupTeardownWatchdogKind::Cancellation,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SetupTeardownWatchdogKind {
    AcceptedCall,
    AcceptedCallWithSdp,
    Cancellation,
    OutboundSetup,
    InboundSetup,
}

impl SetupTeardownWatchdogKind {
    fn watched_states(self) -> &'static [CallState] {
        match self {
            Self::AcceptedCall | Self::AcceptedCallWithSdp => {
                &[CallState::Answering, CallState::AnsweringHangupPending]
            }
            Self::Cancellation => &[CallState::CancelPending, CallState::Cancelling],
            Self::OutboundSetup => &[CallState::Initiating],
            Self::InboundSetup => &[
                CallState::Ringing,
                CallState::Answering,
                CallState::AnsweringHangupPending,
            ],
        }
    }

    fn reason(self) -> &'static str {
        match self {
            Self::AcceptedCall => "UAS accepted call did not receive ACK",
            Self::AcceptedCallWithSdp => "UAS accepted call with SDP did not receive ACK",
            Self::Cancellation => "UAC cancellation did not receive terminal INVITE outcome",
            Self::OutboundSetup => "UAC INVITE did not receive a final setup outcome",
            Self::InboundSetup => "UAS INVITE did not receive a final setup outcome",
        }
    }

    fn terminal(self) -> SetupTeardownTimeoutTerminal {
        match self {
            Self::Cancellation => SetupTeardownTimeoutTerminal::Cancelled,
            Self::AcceptedCall
            | Self::AcceptedCallWithSdp
            | Self::OutboundSetup
            | Self::InboundSetup => SetupTeardownTimeoutTerminal::Failed,
        }
    }
}

/// One compact, generation-qualified timeout record. The old implementation
/// retained a full Tokio task (and a roughly 14 KiB async state machine) for
/// every armed call timeout. Records now share one coordinator scheduler and
/// instantiate the heavy timeout handler only when a deadline actually fires.
struct SetupTeardownDeadline {
    deadline: Instant,
    sequence: u64,
    handle: SessionRegistryHandle,
    entered_state_at: Instant,
    kind: SetupTeardownWatchdogKind,
}

impl PartialEq for SetupTeardownDeadline {
    fn eq(&self, other: &Self) -> bool {
        self.deadline == other.deadline && self.sequence == other.sequence
    }
}

impl Eq for SetupTeardownDeadline {}

impl PartialOrd for SetupTeardownDeadline {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SetupTeardownDeadline {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // BinaryHeap is a max-heap. Reverse both fields so the earliest
        // deadline, then the oldest insertion, is popped first.
        other
            .deadline
            .cmp(&self.deadline)
            .then_with(|| other.sequence.cmp(&self.sequence))
    }
}

struct SetupTeardownDeadlineQueue {
    deadlines: BinaryHeap<SetupTeardownDeadline>,
    live_sequences_by_lifetime: HashMap<SessionRegistryHandle, Vec<u64>>,
    /// The number of live sequences across `live_sequences_by_lifetime`.
    /// Every lifetime close consults it under the scheduler mutex, so it is
    /// kept in step with the map instead of summed over every live call.
    live_count: usize,
    cancelled_sequences: HashSet<u64>,
    closing_lifetimes: HashSet<SessionRegistryHandle>,
    next_sequence: u64,
    accepting: bool,
}

impl Default for SetupTeardownDeadlineQueue {
    fn default() -> Self {
        Self {
            deadlines: BinaryHeap::new(),
            live_sequences_by_lifetime: HashMap::new(),
            live_count: 0,
            cancelled_sequences: HashSet::new(),
            closing_lifetimes: HashSet::new(),
            next_sequence: 0,
            accepting: true,
        }
    }
}

impl SetupTeardownDeadlineQueue {
    fn push(
        &mut self,
        deadline: Instant,
        handle: SessionRegistryHandle,
        entered_state_at: Instant,
        kind: SetupTeardownWatchdogKind,
    ) -> bool {
        self.prune_cancelled_head();
        let previous = self.deadlines.peek().map(|entry| entry.deadline);
        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.wrapping_add(1);
        self.live_sequences_by_lifetime
            .entry(handle.clone())
            .or_default()
            .push(sequence);
        self.live_count += 1;
        self.deadlines.push(SetupTeardownDeadline {
            deadline,
            sequence,
            handle,
            entered_state_at,
            kind,
        });
        previous.is_none_or(|previous| deadline < previous)
    }

    fn next_deadline(&mut self) -> Option<Instant> {
        self.prune_cancelled_head();
        self.deadlines.peek().map(|entry| entry.deadline)
    }

    fn begin_lifetime_close(&mut self, handle: &SessionRegistryHandle) -> usize {
        self.closing_lifetimes.insert(handle.clone());
        let sequences = self
            .live_sequences_by_lifetime
            .remove(handle)
            .unwrap_or_default();
        let cancelled = sequences.len();
        self.live_count -= cancelled;
        self.cancelled_sequences.extend(sequences);
        self.prune_cancelled_records();
        cancelled
    }

    fn finish_lifetime_close(&mut self, handle: &SessionRegistryHandle) {
        self.closing_lifetimes.remove(handle);
    }

    fn is_lifetime_closing(&self, handle: &SessionRegistryHandle) -> bool {
        self.closing_lifetimes.contains(handle)
    }

    fn consume_live_sequence(&mut self, handle: &SessionRegistryHandle, sequence: u64) -> bool {
        let mut remove_lifetime = false;
        let found = self
            .live_sequences_by_lifetime
            .get_mut(handle)
            .is_some_and(|sequences| {
                let Some(index) = sequences.iter().position(|current| *current == sequence) else {
                    return false;
                };
                sequences.swap_remove(index);
                remove_lifetime = sequences.is_empty();
                true
            });
        if remove_lifetime {
            self.live_sequences_by_lifetime.remove(handle);
        }
        if found {
            self.live_count -= 1;
        }
        found
    }

    fn live_deadline_count(&self) -> usize {
        debug_assert_eq!(
            self.live_count,
            self.live_sequences_by_lifetime
                .values()
                .map(Vec::len)
                .sum::<usize>()
        );
        self.live_count
    }

    fn prune_cancelled_head(&mut self) {
        while self
            .deadlines
            .peek()
            .is_some_and(|entry| self.cancelled_sequences.contains(&entry.sequence))
        {
            let cancelled = self
                .deadlines
                .pop()
                .expect("peeked cancelled setup timeout deadline");
            self.cancelled_sequences.remove(&cancelled.sequence);
        }
    }

    fn prune_cancelled_records(&mut self) {
        let live = self.live_deadline_count();
        if live == 0 {
            self.deadlines.clear();
            self.cancelled_sequences.clear();
            return;
        }
        self.prune_cancelled_head();
        // Rebuilding only after tombstones reach the number of live records
        // amortizes cancellation to O(1) while bounding retained heap storage
        // to less than twice the active deadline population.
        if self.cancelled_sequences.len() >= live {
            let cancelled = &self.cancelled_sequences;
            self.deadlines
                .retain(|entry| !cancelled.contains(&entry.sequence));
            self.cancelled_sequences.clear();
        }
    }

    fn take_due(&mut self, now: Instant, limit: usize) -> Vec<SetupTeardownDeadline> {
        let mut due = Vec::with_capacity(limit.min(self.deadlines.len()));
        while due.len() < limit
            && self
                .deadlines
                .peek()
                .is_some_and(|entry| entry.deadline <= now)
        {
            let entry = self.deadlines.pop().expect("peeked setup timeout deadline");
            if self.cancelled_sequences.remove(&entry.sequence) {
                continue;
            }
            if self.consume_live_sequence(&entry.handle, entry.sequence) {
                due.push(entry);
            }
        }
        due
    }

    fn drain(&mut self) -> Vec<SetupTeardownDeadline> {
        let mut live = Vec::with_capacity(self.live_deadline_count());
        while let Some(entry) = self.deadlines.pop() {
            if self.cancelled_sequences.remove(&entry.sequence) {
                continue;
            }
            if self.consume_live_sequence(&entry.handle, entry.sequence) {
                live.push(entry);
            }
        }
        self.live_sequences_by_lifetime.clear();
        self.live_count = 0;
        self.cancelled_sequences.clear();
        self.closing_lifetimes.clear();
        live
    }
}

struct SetupTeardownDeadlineScheduler {
    queue: StdMutex<SetupTeardownDeadlineQueue>,
    /// Queue-order changes consumed exclusively by the single heap runner.
    changed: tokio::sync::Notify,
    /// One-shot close wakeup shared by optional long-sleep watchdogs.
    closed: tokio::sync::Notify,
    fire_slots: Arc<tokio::sync::Semaphore>,
    tasks: Arc<RetainedTasks>,
    session_store: OnceLock<Weak<SessionStore>>,
    #[cfg(test)]
    fire_test_gate: SetupTeardownFireTestGate,
    #[cfg(test)]
    runner_waiting_deadline: StdMutex<Option<Instant>>,
    #[cfg(test)]
    runner_waiting_changed: tokio::sync::Notify,
}

#[cfg(test)]
struct SetupTeardownFireTestGate {
    pause_next: std::sync::atomic::AtomicBool,
    started: tokio::sync::Semaphore,
    resume: tokio::sync::Semaphore,
}

#[cfg(test)]
impl Default for SetupTeardownFireTestGate {
    fn default() -> Self {
        Self {
            pause_next: std::sync::atomic::AtomicBool::new(false),
            started: tokio::sync::Semaphore::new(0),
            resume: tokio::sync::Semaphore::new(0),
        }
    }
}

impl Default for SetupTeardownDeadlineScheduler {
    fn default() -> Self {
        Self {
            queue: StdMutex::new(SetupTeardownDeadlineQueue::default()),
            changed: tokio::sync::Notify::new(),
            closed: tokio::sync::Notify::new(),
            fire_slots: Arc::new(tokio::sync::Semaphore::new(
                SETUP_TEARDOWN_TIMEOUT_CONCURRENCY,
            )),
            tasks: RetainedTasks::new(),
            session_store: OnceLock::new(),
            #[cfg(test)]
            fire_test_gate: SetupTeardownFireTestGate::default(),
            #[cfg(test)]
            runner_waiting_deadline: StdMutex::new(None),
            #[cfg(test)]
            runner_waiting_changed: tokio::sync::Notify::new(),
        }
    }
}

impl SetupTeardownDeadlineScheduler {
    fn attach_session_store(&self, session_store: &Arc<SessionStore>) {
        let _ = self.session_store.set(Arc::downgrade(session_store));
    }

    fn schedule(
        &self,
        deadline: Instant,
        handle: SessionRegistryHandle,
        entered_state_at: Instant,
        kind: SetupTeardownWatchdogKind,
    ) -> bool {
        let advances_deadline = {
            let mut queue = self
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let exact_lifetime_is_current = self
                .session_store
                .get()
                .and_then(Weak::upgrade)
                .is_none_or(|store| store.get_session_retained_snapshot_exact(&handle).is_ok());
            if !queue.accepting || queue.is_lifetime_closing(&handle) || !exact_lifetime_is_current
            {
                return false;
            }
            crate::cleanup_diag::record_setup_teardown_watchdog_armed();
            queue.push(deadline, handle, entered_state_at, kind)
        };
        if advances_deadline {
            self.changed.notify_one();
        }
        true
    }

    fn begin_lifetime_close(&self, handle: &SessionRegistryHandle) {
        let cancelled = self
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .begin_lifetime_close(handle);
        for _ in 0..cancelled {
            crate::cleanup_diag::record_setup_teardown_watchdog_disarmed();
        }
        if cancelled != 0 {
            self.changed.notify_one();
        }
    }

    fn finish_lifetime_close(&self, handle: &SessionRegistryHandle) {
        self.queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .finish_lifetime_close(handle);
    }

    fn next_deadline_if_accepting(&self) -> Option<Option<Instant>> {
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        queue.accepting.then(|| queue.next_deadline())
    }

    fn take_due_if_accepting(
        &self,
        now: Instant,
        limit: usize,
    ) -> Option<Vec<SetupTeardownDeadline>> {
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        queue.accepting.then(|| queue.take_due(now, limit))
    }

    fn begin_close(&self) {
        {
            let mut queue = self
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            queue.accepting = false;
        }
        self.tasks.close();
        self.changed.notify_waiters();
        self.closed.notify_waiters();
    }

    /// Admit owner-scoped lifecycle work through the lock-free retained-task
    /// fence. This is used by per-call paths such as hangup and media-idle
    /// supervision, so it must not contend on the deadline heap mutex.
    fn spawn_lifecycle_task(
        &self,
        future: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> bool {
        self.tasks.spawn(future)
    }

    /// Admit a cold deadline-fire child after it has been removed from the
    /// heap. A close racing this admission rejects the child and the runner
    /// accounts the claimed deadline as disarmed.
    fn spawn_deadline_fire(
        &self,
        future: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> bool {
        self.tasks.spawn(future)
    }

    fn is_accepting(&self) -> bool {
        self.queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .accepting
    }

    async fn sleep_or_closed(&self, duration: Duration) -> bool {
        let sleep = tokio::time::sleep(duration);
        tokio::pin!(sleep);
        let closed = self.closed.notified();
        tokio::pin!(closed);
        closed.as_mut().enable();
        if !self.is_accepting() {
            return false;
        }
        tokio::select! {
            _ = &mut sleep => true,
            _ = &mut closed => false,
        }
    }

    fn drain_queued(&self) -> Vec<SetupTeardownDeadline> {
        self.queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .drain()
    }

    async fn close_and_wait(&self, timeout: Duration) -> Result<()> {
        self.begin_close();
        if tokio::time::timeout(timeout, self.tasks.wait_idle())
            .await
            .is_err()
        {
            return Err(SessionError::InternalError(format!(
                "setup/teardown deadline scheduler drain timed out with {} retained tasks",
                self.tasks.count()
            )));
        }
        if self.tasks.panicked() {
            return Err(SessionError::InternalError(
                "setup/teardown deadline scheduler retained task panicked".to_string(),
            ));
        }
        Ok(())
    }

    #[cfg(test)]
    fn pause_next_fire_for_test(&self) {
        self.fire_test_gate
            .pause_next
            .store(true, Ordering::Release);
    }

    #[cfg(test)]
    async fn pause_if_requested_for_test(&self) {
        if !self.fire_test_gate.pause_next.swap(false, Ordering::AcqRel) {
            return;
        }
        self.fire_test_gate.started.add_permits(1);
        let permit = self
            .fire_test_gate
            .resume
            .acquire()
            .await
            .expect("setup/teardown fire test gate remains open");
        permit.forget();
    }

    #[cfg(test)]
    async fn wait_for_paused_fire_for_test(&self) {
        let permit = self
            .fire_test_gate
            .started
            .acquire()
            .await
            .expect("setup/teardown fire test gate remains open");
        permit.forget();
    }

    #[cfg(test)]
    fn resume_paused_fire_for_test(&self) {
        self.fire_test_gate.resume.add_permits(1);
    }

    #[cfg(test)]
    fn is_accepting_for_test(&self) -> bool {
        self.is_accepting()
    }

    #[cfg(test)]
    fn record_runner_waiting_for_test(&self, deadline: Instant) {
        *self
            .runner_waiting_deadline
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(deadline);
        self.runner_waiting_changed.notify_waiters();
    }

    #[cfg(test)]
    async fn wait_for_runner_deadline_for_test(&self, expected: Instant) {
        loop {
            let changed = self.runner_waiting_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if *self
                .runner_waiting_deadline
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                == Some(expected)
            {
                return;
            }
            changed.await;
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .live_deadline_count()
    }

    #[cfg(any(test, feature = "perf-tests"))]
    fn perf_diagnostic_counts(&self) -> serde_json::Value {
        let queue = self
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut accepted_call = 0_usize;
        let mut accepted_call_with_sdp = 0_usize;
        let mut cancellation = 0_usize;
        let mut outbound_setup = 0_usize;
        let mut inbound_setup = 0_usize;
        for deadline in queue.deadlines.iter() {
            if queue.cancelled_sequences.contains(&deadline.sequence) {
                continue;
            }
            match deadline.kind {
                SetupTeardownWatchdogKind::AcceptedCall => accepted_call += 1,
                SetupTeardownWatchdogKind::AcceptedCallWithSdp => accepted_call_with_sdp += 1,
                SetupTeardownWatchdogKind::Cancellation => cancellation += 1,
                SetupTeardownWatchdogKind::OutboundSetup => outbound_setup += 1,
                SetupTeardownWatchdogKind::InboundSetup => inbound_setup += 1,
            }
        }
        serde_json::json!({
            "pending_deadlines": queue.live_deadline_count(),
            "retained_deadline_records": queue.deadlines.len(),
            "cancelled_deadline_records": queue.cancelled_sequences.len(),
            "closing_lifetimes": queue.closing_lifetimes.len(),
            "fire_in_flight": SETUP_TEARDOWN_TIMEOUT_CONCURRENCY
                .saturating_sub(self.fire_slots.available_permits()),
            "retained_tasks": self.tasks.count(),
            "retained_task_panicked": self.tasks.panicked(),
            "accepting": queue.accepting,
            "fire_concurrency_limit": SETUP_TEARDOWN_TIMEOUT_CONCURRENCY,
            "deadline_record_bytes": std::mem::size_of::<SetupTeardownDeadline>(),
            "pending_by_owner": {
                "accepted_call": accepted_call,
                "accepted_call_with_sdp": accepted_call_with_sdp,
                "cancellation": cancellation,
                "outbound_setup": outbound_setup,
                "inbound_setup": inbound_setup,
            },
        })
    }
}

/// Generation-scoped admission fence for setup/teardown deadlines during
/// exact terminal reclamation.
#[derive(Clone)]
pub(crate) struct SetupTeardownDeadlineCancellation {
    scheduler: Arc<SetupTeardownDeadlineScheduler>,
}

impl SetupTeardownDeadlineCancellation {
    fn begin_lifetime_close(&self, handle: &SessionRegistryHandle) {
        self.scheduler.begin_lifetime_close(handle);
    }

    fn finish_lifetime_close(&self, handle: &SessionRegistryHandle) {
        self.scheduler.finish_lifetime_close(handle);
    }
}

const SETUP_TEARDOWN_DEADLINE_BATCH: usize = 2_048;
/// Bound on the BYE an ownerless established call is given before its forced
/// reclaim. Only the waiter stops; the retained hangup keeps running.
const ORPHAN_GRACEFUL_HANGUP_TIMEOUT: Duration = Duration::from_secs(5);
/// Bound on an orphan's forced local reclaim. Like the inbound end reclaim,
/// it covers two exact release attempts and the final slot release.
const ORPHAN_RECLAIM_FINISH_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound on the direct slot release after an orphan reclaim timed out.
const ORPHAN_SLOT_RELEASE_TIMEOUT: Duration = Duration::from_secs(12);
const SETUP_TEARDOWN_TIMEOUT_CONCURRENCY: usize = 64;
const SETUP_TEARDOWN_SCHEDULER_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
/// Bound for answered inbound BYEs to reach the session layer during shutdown.
const BYE_CLEANUP_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest an `OutboundCallBuilder::send` that failed after allocating a
/// session waits for that session's local release before returning its error.
const OUTBOUND_SETUP_ROLLBACK_WAIT: Duration = Duration::from_secs(5);
const EXACT_RESPONSE_OWNER_DEADLINE: Duration = Duration::from_secs(5);
const EXACT_RESPONSE_RETRY_DELAY: Duration = Duration::from_millis(100);
const EXACT_RESPONSE_SLOW_RETRY_DELAY: Duration = Duration::from_secs(1);
const EXACT_RESPONSE_DEADLINE_BATCH: usize = 2_048;
const EXACT_RESPONSE_DEADLINE_CONCURRENCY: usize = 256;
const EXACT_RESPONSE_SEND_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(2);
const EXACT_RESPONSE_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const EXACT_RESPONSE_MAX_RETRIES: u8 = 10;

struct ExactResponseDeadline {
    deadline: Instant,
    sequence: u64,
    transaction: rvoip_sip_dialog::transaction::TransactionKey,
}

impl PartialEq for ExactResponseDeadline {
    fn eq(&self, other: &Self) -> bool {
        self.deadline == other.deadline && self.sequence == other.sequence
    }
}

impl Eq for ExactResponseDeadline {}

impl PartialOrd for ExactResponseDeadline {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ExactResponseDeadline {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .deadline
            .cmp(&self.deadline)
            .then_with(|| other.sequence.cmp(&self.sequence))
    }
}

struct ExactResponseDeadlineQueue {
    deadlines: BinaryHeap<ExactResponseDeadline>,
    next_sequence: u64,
    accepting: bool,
    closing_lifetimes: HashSet<SessionRegistryHandle>,
}

impl Default for ExactResponseDeadlineQueue {
    fn default() -> Self {
        Self {
            deadlines: BinaryHeap::new(),
            next_sequence: 0,
            accepting: true,
            closing_lifetimes: HashSet::new(),
        }
    }
}

/// Single-writer owners for generation-scoped INFO and standalone REGISTER
/// final responses.
///
/// `by_lifetime` indexes the transactions of session-scoped `entries` by
/// session lifetime. Exact call teardown reads its lifetime's pending
/// obligations one to three times; the index makes each read one shard lookup
/// instead of a walk over every pending obligation of every call. An
/// obligation's lifetime is fixed before it can register, so the index is
/// maintained by `register` and `remove_owner` alone. Lock order: a
/// `by_lifetime` guard may be held while reading `entries`, never the reverse.
pub(crate) struct PendingExactResponseRegistry {
    entries: dashmap::DashMap<
        rvoip_sip_dialog::transaction::TransactionKey,
        Arc<crate::api::incoming::ExactResponseObligation>,
    >,
    retry_attempts: dashmap::DashMap<rvoip_sip_dialog::transaction::TransactionKey, u8>,
    by_lifetime: dashmap::DashMap<
        SessionRegistryHandle,
        HashSet<rvoip_sip_dialog::transaction::TransactionKey>,
    >,
    deadlines: StdMutex<ExactResponseDeadlineQueue>,
    changed: tokio::sync::Notify,
    fire_in_flight: Arc<AtomicUsize>,
    session_store: OnceLock<Weak<SessionStore>>,
}

struct ExactResponseFireGuard {
    fire_in_flight: Arc<AtomicUsize>,
}

impl Drop for ExactResponseFireGuard {
    fn drop(&mut self) {
        self.fire_in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) enum ExactResponseRegistration {
    Registered,
    Closed,
    Collision,
}

enum ManagedExactResponseOutcome {
    Completed,
    Busy,
    ZeroWireRetryable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ExactResponseRetryCause {
    BusyOrTimeout,
    ZeroWire,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ExactResponseRetryPlan {
    delay: Duration,
    slow_path: bool,
}

impl Default for PendingExactResponseRegistry {
    fn default() -> Self {
        Self {
            entries: dashmap::DashMap::new(),
            retry_attempts: dashmap::DashMap::new(),
            by_lifetime: dashmap::DashMap::new(),
            deadlines: StdMutex::new(ExactResponseDeadlineQueue::default()),
            changed: tokio::sync::Notify::new(),
            fire_in_flight: Arc::new(AtomicUsize::new(0)),
            session_store: OnceLock::new(),
        }
    }
}

impl PendingExactResponseRegistry {
    fn attach_session_store(&self, session_store: &Arc<SessionStore>) {
        let _ = self.session_store.set(Arc::downgrade(session_store));
    }

    fn begin_fire(&self) -> ExactResponseFireGuard {
        self.fire_in_flight.fetch_add(1, Ordering::AcqRel);
        ExactResponseFireGuard {
            fire_in_flight: Arc::clone(&self.fire_in_flight),
        }
    }

    fn register(
        &self,
        obligation: Arc<crate::api::incoming::ExactResponseObligation>,
    ) -> ExactResponseRegistration {
        if !obligation.has_owner_scope()
            || !obligation.transaction().is_server()
            || !(200..=699).contains(&obligation.fallback_status())
        {
            return ExactResponseRegistration::Collision;
        }
        let transaction = obligation.transaction().clone();
        let mut deadlines = self
            .deadlines
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let exact_lifetime_is_current = obligation.lifecycle_handle().is_none_or(|handle| {
            self.session_store
                .get()
                .and_then(Weak::upgrade)
                .is_some_and(|store| store.get_session_retained_snapshot_exact(handle).is_ok())
        });
        if !deadlines.accepting
            || !exact_lifetime_is_current
            || obligation
                .lifecycle_handle()
                .is_some_and(|handle| deadlines.closing_lifetimes.contains(handle))
        {
            return ExactResponseRegistration::Closed;
        }
        if let Some(existing) = self.entries.get(&transaction) {
            return if Arc::ptr_eq(existing.value(), &obligation) {
                ExactResponseRegistration::Registered
            } else {
                ExactResponseRegistration::Collision
            };
        }
        let lifetime = obligation.lifecycle_handle().cloned();
        // Insert into `entries` before indexing: a concurrent `remove_owner`
        // of an earlier obligation for the same transaction then finds this
        // one registered and keeps the index entry. `deadlines` is held, so a
        // lifetime close cannot observe the gap between the two inserts.
        self.entries.insert(transaction.clone(), obligation);
        if let Some(lifetime) = lifetime {
            self.by_lifetime
                .entry(lifetime)
                .or_default()
                .insert(transaction.clone());
        }
        let previous = deadlines.deadlines.peek().map(|entry| entry.deadline);
        let deadline = Instant::now() + EXACT_RESPONSE_OWNER_DEADLINE;
        let sequence = deadlines.next_sequence;
        deadlines.next_sequence = deadlines.next_sequence.wrapping_add(1);
        deadlines.deadlines.push(ExactResponseDeadline {
            deadline,
            sequence,
            transaction,
        });
        drop(deadlines);
        if previous.is_none_or(|previous| deadline < previous) {
            self.changed.notify_one();
        }
        ExactResponseRegistration::Registered
    }

    fn remove_owner(&self, obligation: &crate::api::incoming::ExactResponseObligation) {
        let transaction = obligation.transaction();
        if self
            .entries
            .remove_if(transaction, |_, current| {
                std::ptr::eq(current.as_ref(), obligation)
            })
            .is_some()
        {
            self.retry_attempts.remove(transaction);
            if let Some(lifetime) = obligation.lifecycle_handle() {
                self.unindex_lifetime(lifetime, transaction);
            }
        }
    }

    /// Drop `transaction` from `lifetime`'s index entry unless an obligation
    /// of that lifetime has registered the transaction again.
    fn unindex_lifetime(
        &self,
        lifetime: &SessionRegistryHandle,
        transaction: &rvoip_sip_dialog::transaction::TransactionKey,
    ) {
        if let dashmap::mapref::entry::Entry::Occupied(mut transactions) =
            self.by_lifetime.entry(lifetime.clone())
        {
            let registered_again = self
                .entries
                .get(transaction)
                .is_some_and(|current| current.lifecycle_handle() == Some(lifetime));
            if !registered_again {
                transactions.get_mut().remove(transaction);
            }
            if transactions.get().is_empty() {
                transactions.remove();
            }
        }
    }

    fn retry_plan(
        &self,
        transaction: &rvoip_sip_dialog::transaction::TransactionKey,
        cause: ExactResponseRetryCause,
    ) -> ExactResponseRetryPlan {
        if cause == ExactResponseRetryCause::BusyOrTimeout {
            return ExactResponseRetryPlan {
                delay: EXACT_RESPONSE_RETRY_DELAY,
                slow_path: false,
            };
        }

        let mut attempts = self.retry_attempts.entry(transaction.clone()).or_insert(0);
        if *attempts < EXACT_RESPONSE_MAX_RETRIES {
            *attempts += 1;
            ExactResponseRetryPlan {
                delay: EXACT_RESPONSE_RETRY_DELAY,
                slow_path: false,
            }
        } else {
            ExactResponseRetryPlan {
                delay: EXACT_RESPONSE_SLOW_RETRY_DELAY,
                slow_path: true,
            }
        }
    }

    fn reschedule(
        &self,
        transaction: &rvoip_sip_dialog::transaction::TransactionKey,
        delay: Duration,
    ) {
        let mut deadlines = self
            .deadlines
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(obligation) = self.entries.get(transaction) else {
            return;
        };
        let generation_is_closing = obligation
            .lifecycle_handle()
            .is_some_and(|handle| deadlines.closing_lifetimes.contains(handle));
        drop(obligation);
        if !deadlines.accepting || generation_is_closing {
            return;
        }
        let previous = deadlines.deadlines.peek().map(|entry| entry.deadline);
        let deadline = Instant::now() + delay;
        let sequence = deadlines.next_sequence;
        deadlines.next_sequence = deadlines.next_sequence.wrapping_add(1);
        deadlines.deadlines.push(ExactResponseDeadline {
            deadline,
            sequence,
            transaction: transaction.clone(),
        });
        drop(deadlines);
        if previous.is_none_or(|previous| deadline < previous) {
            self.changed.notify_one();
        }
    }

    fn next_deadline_if_accepting(&self) -> Option<Option<Instant>> {
        let deadlines = self
            .deadlines
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        deadlines
            .accepting
            .then(|| deadlines.deadlines.peek().map(|entry| entry.deadline))
    }

    fn take_due_if_accepting(
        &self,
        now: Instant,
        limit: usize,
    ) -> Option<Vec<rvoip_sip_dialog::transaction::TransactionKey>> {
        let mut deadlines = self
            .deadlines
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !deadlines.accepting {
            return None;
        }
        let mut due = Vec::with_capacity(limit.min(deadlines.deadlines.len()));
        while due.len() < limit
            && deadlines
                .deadlines
                .peek()
                .is_some_and(|entry| entry.deadline <= now)
        {
            let entry = deadlines
                .deadlines
                .pop()
                .expect("peeked exact-response deadline");
            let eligible = self
                .entries
                .get(&entry.transaction)
                .is_some_and(|obligation| {
                    obligation.lifecycle_handle().map_or_else(
                        || obligation.has_owner_scope(),
                        |handle| !deadlines.closing_lifetimes.contains(handle),
                    )
                });
            if eligible {
                due.push(entry.transaction);
            }
        }
        Some(due)
    }

    fn obligation(
        &self,
        transaction: &rvoip_sip_dialog::transaction::TransactionKey,
    ) -> Option<Arc<crate::api::incoming::ExactResponseObligation>> {
        self.entries
            .get(transaction)
            .map(|entry| Arc::clone(entry.value()))
    }

    fn snapshot(&self) -> Vec<Arc<crate::api::incoming::ExactResponseObligation>> {
        self.entries
            .iter()
            .map(|entry| Arc::clone(entry.value()))
            .collect()
    }

    fn snapshot_lifetime(
        &self,
        handle: &SessionRegistryHandle,
    ) -> Vec<Arc<crate::api::incoming::ExactResponseObligation>> {
        let Some(transactions) = self.by_lifetime.get(handle) else {
            return Vec::new();
        };
        transactions
            .iter()
            .filter_map(|transaction| self.entries.get(transaction))
            .filter(|entry| entry.value().lifecycle_handle() == Some(handle))
            .map(|entry| Arc::clone(entry.value()))
            .collect()
    }

    fn begin_lifetime_close(&self, handle: &SessionRegistryHandle) {
        self.deadlines
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .closing_lifetimes
            .insert(handle.clone());
        self.changed.notify_waiters();
    }

    fn finish_lifetime_close(&self, handle: &SessionRegistryHandle) {
        self.deadlines
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .closing_lifetimes
            .remove(handle);
    }

    async fn drain_lifetime(
        &self,
        handle: &SessionRegistryHandle,
        dialog_adapter: &DialogAdapter,
    ) -> Result<()> {
        let deadline = Instant::now() + EXACT_RESPONSE_SHUTDOWN_DRAIN_TIMEOUT;
        loop {
            let pending = self.snapshot_lifetime(handle);
            if pending.is_empty() {
                return Ok(());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(SessionError::InternalError(format!(
                    "exact response lifetime drain timed out for {} with {} pending obligations",
                    handle.session_id(),
                    pending.len()
                )));
            }
            let attempt_timeout = remaining.min(EXACT_RESPONSE_SEND_ATTEMPT_TIMEOUT);
            let batch = run_bounded_exact_response_batch(
                pending,
                EXACT_RESPONSE_DEADLINE_CONCURRENCY,
                |obligation| async move {
                    let _fire = self.begin_fire();
                    let owner = Arc::clone(&obligation);
                    if matches!(
                        tokio::time::timeout(
                            attempt_timeout,
                            author_pending_exact_response_with_adapter(
                                dialog_adapter,
                                obligation,
                                503,
                            ),
                        )
                        .await,
                        Ok(ManagedExactResponseOutcome::Completed)
                    ) {
                        // `ExactResponseClaim::complete` normally removes via
                        // the coordinator weak reference. Exact teardown also
                        // removes directly so draining remains correct while
                        // the coordinator itself is being released.
                        self.remove_owner(owner.as_ref());
                    }
                },
            );
            let _ = tokio::time::timeout(remaining, batch).await;
            if self.snapshot_lifetime(handle).is_empty() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(SessionError::InternalError(format!(
                    "exact response lifetime drain timed out for {} with pending obligations",
                    handle.session_id()
                )));
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn begin_close(&self) {
        self.deadlines
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .accepting = false;
        self.changed.notify_waiters();
    }

    fn clear(&self) {
        self.entries.clear();
        self.retry_attempts.clear();
        self.by_lifetime.clear();
        let mut deadlines = self
            .deadlines
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        deadlines.deadlines.clear();
        deadlines.closing_lifetimes.clear();
    }

    #[cfg(any(test, feature = "perf-tests"))]
    fn perf_diagnostic_counts(&self) -> serde_json::Value {
        let deadlines = self
            .deadlines
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        serde_json::json!({
            "pending_obligations": self.entries.len(),
            "indexed_lifetimes": self.by_lifetime.len(),
            "retry_attempts": self.retry_attempts.len(),
            "pending_deadlines": deadlines.deadlines.len(),
            "closing_lifetimes": deadlines.closing_lifetimes.len(),
            "fire_in_flight": self.fire_in_flight.load(Ordering::Acquire),
            "accepting": deadlines.accepting,
            "fire_concurrency_limit": EXACT_RESPONSE_DEADLINE_CONCURRENCY,
            "deadline_record_bytes": std::mem::size_of::<ExactResponseDeadline>(),
        })
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CoordinatorShutdownOutcome {
    Succeeded,
    RegistrationRefreshDrainFailed,
    ExactResponseDrainFailed,
    SchedulerDrainFailed,
    DialogStopFailed,
    DriverPanicked,
}

impl CoordinatorShutdownOutcome {
    fn into_result(self) -> Result<()> {
        match self {
            Self::Succeeded => Ok(()),
            Self::RegistrationRefreshDrainFailed => Err(SessionError::InternalError(
                "coordinator shutdown failed (class=registration-refresh-drain)".to_string(),
            )),
            Self::ExactResponseDrainFailed => Err(SessionError::InternalError(
                "coordinator shutdown failed (class=exact-response-drain)".to_string(),
            )),
            Self::SchedulerDrainFailed => Err(SessionError::InternalError(
                "coordinator shutdown failed (class=setup-teardown-scheduler-drain)".to_string(),
            )),
            Self::DialogStopFailed => Err(SessionError::InternalError(
                "coordinator shutdown failed (class=dialog-stop)".to_string(),
            )),
            Self::DriverPanicked => Err(SessionError::InternalError(
                "coordinator shutdown failed (class=driver-panicked)".to_string(),
            )),
        }
    }
}

struct CoordinatorShutdownAttempt {
    outcome: StdMutex<Option<CoordinatorShutdownOutcome>>,
    completed: tokio::sync::Notify,
}

impl CoordinatorShutdownAttempt {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            outcome: StdMutex::new(None),
            completed: tokio::sync::Notify::new(),
        })
    }

    fn outcome(&self) -> Option<CoordinatorShutdownOutcome> {
        *self
            .outcome
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn finish(&self, outcome: CoordinatorShutdownOutcome) {
        let mut slot = self
            .outcome
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.is_some() {
            return;
        }
        *slot = Some(outcome);
        drop(slot);
        self.completed.notify_waiters();
    }

    async fn wait(&self) -> CoordinatorShutdownOutcome {
        loop {
            let completed = self.completed.notified();
            tokio::pin!(completed);
            completed.as_mut().enable();
            if let Some(outcome) = self.outcome() {
                return outcome;
            }
            completed.await;
        }
    }
}

#[derive(Default)]
struct CoordinatorShutdownFlights {
    current: StdMutex<Option<Arc<CoordinatorShutdownAttempt>>>,
}

impl CoordinatorShutdownFlights {
    fn begin(&self) -> (Arc<CoordinatorShutdownAttempt>, bool) {
        let mut current = self
            .current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(attempt) = current.as_ref() {
            match attempt.outcome() {
                None | Some(CoordinatorShutdownOutcome::Succeeded) => {
                    return (Arc::clone(attempt), false);
                }
                Some(
                    CoordinatorShutdownOutcome::RegistrationRefreshDrainFailed
                    | CoordinatorShutdownOutcome::ExactResponseDrainFailed
                    | CoordinatorShutdownOutcome::SchedulerDrainFailed
                    | CoordinatorShutdownOutcome::DialogStopFailed
                    | CoordinatorShutdownOutcome::DriverPanicked,
                ) => {}
            }
        }
        let attempt = CoordinatorShutdownAttempt::new();
        *current = Some(Arc::clone(&attempt));
        (attempt, true)
    }
}

struct CoordinatorConstructionGuard {
    coordinator: Option<Arc<UnifiedCoordinator>>,
}

struct CausalIngressConstructionGuard {
    ingress: Option<CausalDialogToSessionIngress>,
}

impl CausalIngressConstructionGuard {
    fn new(ingress: CausalDialogToSessionIngress) -> Self {
        Self {
            ingress: Some(ingress),
        }
    }

    fn disarm(&mut self) {
        self.ingress = None;
    }
}

impl Drop for CausalIngressConstructionGuard {
    fn drop(&mut self) {
        if let Some(ingress) = self.ingress.take() {
            ingress.close_pending();
        }
    }
}

impl CoordinatorConstructionGuard {
    fn new(coordinator: Arc<UnifiedCoordinator>) -> Self {
        Self {
            coordinator: Some(coordinator),
        }
    }

    fn disarm(&mut self) {
        self.coordinator = None;
    }
}

impl Drop for CoordinatorConstructionGuard {
    fn drop(&mut self) {
        if let Some(coordinator) = self.coordinator.take() {
            // Constructor cancellation cannot perform async cleanup in Drop.
            // Start the same cancellation-safe ordered shutdown driver used by
            // public shutdown; its retained Arc owns partial dependencies until
            // cleanup reaches a terminal outcome.
            coordinator.shutdown();
        }
    }
}

#[cfg(test)]
fn exact_terminal_completion_result(completion: ExactTerminalCompletion) -> Result<()> {
    match completion {
        ExactTerminalCompletion::Released => Ok(()),
        ExactTerminalCompletion::ReleaseFailed => Err(SessionError::InternalError(
            "exact terminal resource release failed".to_string(),
        )),
        ExactTerminalCompletion::OwnerDropped => Err(SessionError::InternalError(
            "exact terminal release owner stopped before completion".to_string(),
        )),
    }
}

/// Resolve an established local-BYE dispatch against its authoritative wire
/// confirmation. A post-send state/lifecycle race may make dispatch report an
/// error even though the adapter retained the exact new transaction. Only
/// that concrete side effect permits joining confirmation; without it the
/// original dispatch error remains authoritative. Confirmation still fails
/// closed on non-2xx, timeout, and an unobservable transaction.
async fn complete_established_bye_dispatch<F>(
    dispatch: Result<()>,
    retained_new_bye: bool,
    confirmation: F,
) -> Result<()>
where
    F: std::future::Future<Output = Result<()>>,
{
    match dispatch {
        Ok(()) => confirmation.await,
        Err(_) if retained_new_bye => confirmation.await,
        Err(error) => Err(error),
    }
}

/// Committed session-lifecycle result for one exact outbound BYE wire
/// completion.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LocalByeLifecycleCommit {
    Ended,
    Cancelled,
    AlreadyReleased,
}

fn local_bye_terminal_kind(state: CallState) -> LocalByeLifecycleCommit {
    if matches!(
        state,
        CallState::CancelPending | CallState::Cancelling | CallState::Cancelled
    ) {
        LocalByeLifecycleCommit::Cancelled
    } else {
        LocalByeLifecycleCommit::Ended
    }
}

/// Feed an exact outbound-BYE transaction outcome into the YAML lifecycle.
///
/// The transaction layer owns response correlation and authentication retry;
/// this helper owns only the application-visible state transition. It is safe
/// for both the causal completion handler and a public waiter to call: the
/// per-session executor lane admits one transition, while a later caller sees
/// the already-final state or the already-released exact lifetime.
pub(crate) async fn commit_local_bye_lifecycle_exact(
    state_machine: Arc<StateMachine>,
    handle: &SessionRegistryHandle,
) -> Result<LocalByeLifecycleCommit> {
    if state_machine
        .store
        .get_session_snapshot_exact(handle)
        .is_err()
    {
        return Ok(LocalByeLifecycleCommit::AlreadyReleased);
    }
    let task_handle = handle.clone();
    let task_state_machine = Arc::clone(&state_machine);
    let task = AbortOutboundDispatchTaskOnDrop::new(tokio::spawn(async move {
        task_state_machine
            .process_event_exact(&task_handle, EventType::DialogTerminated)
            .await
    }));
    let result = match task.join().await {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => {
            let error = SessionError::from(error);
            let current = state_machine.store.get_session_snapshot_exact(handle).ok();
            let Some(current) = current else {
                return Ok(LocalByeLifecycleCommit::AlreadyReleased);
            };
            if current.call_state.is_final() {
                tracing::debug!(
                    session = %handle.session_id(),
                    %error,
                    state = ?current.call_state,
                    "local BYE transition reached a terminal state before an action error"
                );
                return Ok(local_bye_terminal_kind(current.call_state));
            }
            return Err(error);
        }
        Err(_) => {
            return Err(SessionError::InternalError(
                "local BYE lifecycle dispatch task failed (class=join)".to_string(),
            ));
        }
    };

    let committed_state = result.next_state.unwrap_or(result.old_state);
    if result.transition.is_none() && !result.old_state.is_final() {
        return Err(SessionError::InvalidTransition(format!(
            "outbound BYE completion has no lifecycle transition from {:?}",
            result.old_state
        )));
    }
    if !committed_state.is_final() {
        return Err(SessionError::InvalidTransition(format!(
            "outbound BYE completion remained in non-terminal state {:?}",
            committed_state
        )));
    }

    Ok(local_bye_terminal_kind(committed_state))
}

fn shared_hangup_completion_result(succeeded: bool) -> Result<()> {
    if succeeded {
        Ok(())
    } else {
        Err(SessionError::InvalidTransition(
            "the exact hangup operation failed".to_string(),
        ))
    }
}

struct RetainedHangupTaskCompletion {
    control: Arc<crate::session_store::state::SessionHangupControl>,
    finished: bool,
}

impl RetainedHangupTaskCompletion {
    fn new(control: Arc<crate::session_store::state::SessionHangupControl>) -> Self {
        Self {
            control,
            finished: false,
        }
    }

    fn finish(&mut self, succeeded: bool) {
        self.control.finish(succeeded);
        self.finished = true;
    }
}

impl Drop for RetainedHangupTaskCompletion {
    fn drop(&mut self) {
        if !self.finished {
            self.control.finish(false);
        }
    }
}

/// Runtime configuration for [`UnifiedCoordinator`].
///
/// `Config` controls SIP and media binding, advertised addresses, TLS,
/// registration Contact behavior, registration refresh/unregister policy, SRTP
/// policy, session timers, reliable provisionals, caller identity headers,
/// outbound proxy routing for INVITEs and REGISTERs, NAT/media address
/// discovery, and codec negotiation.
///
/// Start with [`Config::local`] for loopback examples, [`Config::on`] for a
/// specific LAN/host address, then adjust the feature-specific fields for the
/// deployment profile. The profile constructors are conservative starting
/// points for common interop targets; they do not imply carrier certification
/// or full RFC 5626 multi-flow behavior.
///
/// # Deployment profiles
///
/// Each profile is a constructor that fills in documented defaults for one
/// way of deploying; every value it sets stays a public field you can
/// change afterwards.
///
/// | Deployment | Profile |
/// | --- | --- |
/// | Loopback examples and tests | [`Config::local`] ([`Config::local_lab`] is an alias) |
/// | Endpoint on a PBX's LAN | [`Config::lan_pbx`] |
/// | TLS registration to Asterisk | [`Config::asterisk_tls_registered_flow`] |
/// | TLS + SRTP to FreeSWITCH | [`Config::freeswitch_tls_srtp_reachable_contact`] |
/// | Carrier/SBC you register with over TLS | [`Config::carrier_sbc`] |
/// | IP-authenticated UDP SIP trunk | [`Config::carrier_trunk_udp`] |
/// | Server on a public or 1:1-NAT IP | [`Config::public_server`] |
/// | Endpoint behind NAT | [`Config::behind_nat`] |
/// | Behind a SIP proxy + RTPengine | [`Config::proxy_rtpengine`] |
/// | mTLS SBC peering (Teams Direct Routing shape) | [`Config::tls_direct_routing`] |
///
/// # Media options
///
/// Two media settings change what a listener hears and what the far end
/// can measure, and both default to the LAN/lab-friendly choice:
///
/// - [`Config::playout`] — the inbound jitter buffer and packet-loss
///   concealment. `None` (pass-through) by default; turn it on for any route
///   over the public internet. The internet-facing deployment profiles
///   ([`Config::carrier_sbc`], [`Config::public_server`] and the others
///   listed under "Deployment profiles" below) turn it on.
/// - [`Config::rtcp_mux_required`] — the reference for RTCP behavior.
///   Periodic RTCP SR/RR is sent only on calls that negotiate `a=rtcp-mux`;
///   set this to refuse peers that do not.
///
/// The crate README's "Media options" section has a decision table by
/// deployment shape.
///
/// # Examples
///
/// ```rust
/// use rvoip_sip::{Config, SipContactMode, SipTlsMode};
///
/// let lan = Config::on("alice", "192.168.1.50".parse().unwrap(), 5060);
/// assert_eq!(lan.local_uri, "sip:alice@192.168.1.50:5060");
///
/// let tls_registered = Config::local("alice", 5060)
///     .tls_registered_flow_symmetric("urn:uuid:00000000-0000-0000-0000-000000000001");
/// assert_eq!(tls_registered.sip_tls_mode, SipTlsMode::ClientOnly);
/// assert_eq!(
///     tls_registered.sip_contact_mode,
///     SipContactMode::RegisteredFlowSymmetric
/// );
/// ```
#[derive(Clone)]
#[non_exhaustive]
pub struct Config {
    /// Local IP address for media
    pub local_ip: IpAddr,
    /// SIP port
    pub sip_port: u16,
    /// Starting port for media
    pub media_port_start: u16,
    /// Ending port for media
    pub media_port_end: u16,
    /// Requested media port range capacity when configured by capacity.
    ///
    /// `None` means the explicit start/end range is authoritative. When set,
    /// validation checks that the configured range can satisfy the requested
    /// number of RTP ports.
    pub media_port_capacity: Option<usize>,
    /// Bind address for SIP
    pub bind_addr: SocketAddr,
    /// Optional advertised address for SIP Via sent-by and fallback Contact
    /// generation. This is distinct from [`Config::bind_addr`]: bind can be
    /// `0.0.0.0`, while the advertised address must name a concrete interface.
    pub sip_advertised_addr: Option<SocketAddr>,
    /// Optional path to custom state table YAML
    /// Priority: 1) this config path, 2) embedded default
    pub state_table_path: Option<String>,
    /// Local SIP URI (e.g., "sip:alice@127.0.0.1:5060")
    pub local_uri: String,
    /// Policy for RFC 3262 `100rel` reliable provisionals on outgoing INVITE.
    ///
    /// Default is `Supported` — advertise capability without demanding it,
    /// which is the safe setting for interop and unchanged wire behavior.
    /// Set to `Required` when connecting to a carrier that mandates 100rel,
    /// or `NotSupported` to omit the tag entirely.
    pub use_100rel: RelUsage,

    /// Whether the default inbound INVITE path sends automatic `180 Ringing`.
    ///
    /// Default: `true`, which is appropriate for PBX-style ringing behavior
    /// and preserves previous API behavior. Set to `false` for IVR,
    /// contact-center, and auto-answer services that immediately send a final
    /// response and do not need the extra provisional response.
    pub auto_180_ringing: bool,

    /// Whether INVITE server transactions arm the automatic RFC 3261
    /// `100 Trying` timer.
    ///
    /// Default: `true`, which preserves RFC-friendly behavior for ordinary
    /// endpoints. Set to `false` only for fixed fast-answer services that
    /// immediately send a final response and do not need one timer task per
    /// inbound INVITE.
    pub auto_100_trying: bool,

    /// Whether inbound INVITEs are accepted immediately in the session event
    /// path before application callback dispatch.
    ///
    /// Default: `false`, preserving normal app-controlled accept/reject/defer
    /// behavior. Set to `true` only for fixed auto-answer services and
    /// high-CPS benchmarks where the app callback must not sit on the first
    /// final response path.
    pub fast_auto_accept_incoming_calls: bool,

    /// Whether an inbound REFER that the application neither accepts nor
    /// rejects within a short decision window (500 ms) is answered
    /// `202 Accepted`.
    ///
    /// Default: `false`: such a REFER is answered `603 Decline`. An
    /// application accepts a transfer by handling
    /// [`Event::ReferReceived`](crate::api::events::Event::ReferReceived)
    /// and calling `accept_refer`, or by returning `true` from a
    /// `CallbackPeer` `on_refer_received` hook. Set to `true` to restore the
    /// earlier behaviour of accepting every undecided REFER. Accepting a
    /// REFER never places the referenced call by itself.
    pub auto_accept_unanswered_refer: bool,

    /// Maximum seconds a locally-initiated setup teardown state may wait for
    /// its matching dialog event before rvoip-sip synthesizes the existing
    /// `DialogTimeout` transition and releases local resources.
    ///
    /// This bounds UAC pre-answer cancellation (`CancelPending`/`Cancelling`)
    /// and UAS accepted-but-unacked calls (`Answering`/
    /// `AnsweringHangupPending`). `0` disables the watchdog. Default: `120`.
    pub setup_teardown_timeout_secs: u64,

    /// Maximum seconds an inbound answered call may remain active without
    /// receiving any RTP packets after answer before rvoip-sip sends local BYE
    /// cleanup and releases the session.
    ///
    /// This is disabled by default because SIP permits long silent calls. It
    /// is intended for high-density auto-answer servers and carrier burst
    /// tests where an answered call that never produces RTP is more likely to
    /// be an abandoned late-setup edge than a valid silent call. `0` disables
    /// the watchdog.
    pub active_call_no_media_timeout_secs: u64,

    /// Maximum seconds an inbound answered call may remain active without RTP
    /// packet-count progress after it has previously received media.
    ///
    /// This is disabled by default because SIP permits silent calls and
    /// application-layer policy varies. It is intended for high-density
    /// auto-answer servers and carrier burst tests where a media-bearing call
    /// that stops receiving RTP and never receives BYE should not retain
    /// server resources indefinitely. `0` disables the watchdog.
    pub active_call_media_idle_timeout_secs: u64,

    /// Count RTCP from the call's peer as media activity for the two
    /// active-call media watchdogs above.
    ///
    /// Both watchdogs normally watch the RTP packet count only, so a call on
    /// hold, or a peer that suppresses silence, is torn down even while its
    /// RTCP reports show the far end is alive. Set this to `true` to treat
    /// each accepted RTCP report as activity too. Only RTCP from the call's
    /// own peer counts: reports from any other source are dropped before
    /// they reach the session. RTCP flows only when `a=rtcp-mux` was
    /// negotiated (see [`Config::rtcp_mux_required`]).
    ///
    /// Default: `false` — RTP only. Has no effect while both watchdog
    /// timeouts are `0`.
    pub active_call_rtcp_counts_as_media: bool,

    /// RFC 4028 `Session-Expires` value in seconds to advertise on outgoing
    /// INVITEs. `None` disables session timers entirely. Common carrier
    /// value is 1800 (30 min). [`Config::validate`] rejects values below
    /// 90 seconds and below [`session_timer_min_se`](Self::session_timer_min_se).
    pub session_timer_secs: Option<u32>,

    /// Minimum-session-expires (`Min-SE:`) we're willing to accept, in
    /// seconds. Default 90, which is also the floor: RFC 4028 §5 forbids a
    /// Min-SE below 90 seconds, so [`Config::validate`] rejects smaller
    /// values. A timer-capable caller that proposes a shorter interval gets
    /// `422 Session Interval Too Small` with this value.
    pub session_timer_min_se: u32,

    /// Test-only escape hatch: accept `session_timer_secs` and
    /// `session_timer_min_se` below the RFC 4028 §5 floor of 90 seconds so
    /// refresh and expiry behavior can be exercised in seconds. Exists only
    /// with the `test-hooks` feature, so no production build can set it.
    /// Default: `false`.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub session_timer_allow_short_intervals_for_testing: bool,

    /// Test-only: present a certificate other than the advertised one on
    /// the RTP component's DTLS-SRTP handshake, so the peer's
    /// `a=fingerprint` check fails. Exists only with the `test-hooks`
    /// feature. Default: `false`.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub dtls_present_unadvertised_rtp_certificate_for_testing: bool,

    /// The addresses that calls on this listener may use. `None` (the
    /// default) follows a peer's `Contact` and `Record-Route` anywhere and
    /// accepts a request in a call from any source.
    ///
    /// With a policy, a call uses only the address that was dialled or that
    /// called us, and the networks that the policy lists. A request in a call
    /// from elsewhere, and one that names another address for our requests,
    /// gets 403. An SDP that asks for audio at an internal address outside
    /// the policy gets 488. An answer to a dial that names a refused address
    /// ends the call. If the policy lists networks, new calls are taken only
    /// from them; without a list, not from internal addresses.
    ///
    /// Many carriers answer from other machines than the one that was
    /// dialled: list their networks before turning this on. It can't be
    /// combined with [`ice`](Self::ice), because ICE candidates are not
    /// checked. See
    /// [`DialogPeerPolicy`](rvoip_sip_dialog::DialogPeerPolicy).
    pub dialog_peers: Option<rvoip_sip_dialog::DialogPeerPolicy>,

    /// Default Digest credentials for UAC 401/407 retry.
    ///
    /// This is the Digest shorthand. When a supported outbound request is
    /// challenged and no per-request auth was supplied, `rvoip-sip` can use
    /// these credentials to compute a Digest response. Use
    /// [`Config::auth`](Self::auth) for Bearer, Basic, AKA, or
    /// multi-challenge negotiation. Default: `None`.
    pub credentials: Option<crate::types::Credentials>,

    /// General UAC auth configuration used for 401/407 retries across
    /// supported SIP access-auth schemes.
    ///
    /// Configure this with [`crate::SipClientAuth`] for Digest, Bearer, Basic,
    /// AKA, or [`crate::SipClientAuth::any`] multi-challenge negotiation.
    /// `credentials` remains the Digest shorthand; precedence is per-request
    /// auth, then this field, then `credentials`.
    pub auth: Option<crate::auth::SipClientAuth>,

    /// Default `P-Asserted-Identity` URI (RFC 3325 §9.1) to attach to every
    /// outgoing INVITE. Carrier trunks (Twilio, Vonage, Bandwidth, most PBX
    /// trunks) require PAI for caller-ID assertion on outbound trunk calls;
    /// without it the call is often hard-rejected or stripped of caller ID.
    /// `None` (the default) suppresses the header entirely. Per-call override
    /// is available via [`UnifiedCoordinator::invite`] + `.with_pai(...)`.
    pub pai_uri: Option<String>,

    /// Optional SIP transport-boundary tracing for diagnostics.
    pub sip_trace: crate::api::events::SipTraceConfig,

    /// SIP_API_DESIGN_2 §12.4 — pluggable trace-output redaction. Every
    /// header value passing through the trace sink is run through the
    /// configured policy before logging; the wire form is unaffected.
    /// `None` selects the production-safe [`DefaultTraceRedactor`]; verbatim
    /// traces require an explicit [`PassthroughRedactor`] development/operator
    /// opt-in. See
    /// [`crate::api::trace_redactor::TraceRedactor`] for the policy
    /// hook contract and [`Config::trace_passthrough_for_development`] for the
    /// explicit unsafe override.
    ///
    /// [`DefaultTraceRedactor`]: crate::api::trace_redactor::DefaultTraceRedactor
    /// [`PassthroughRedactor`]: crate::api::trace_redactor::PassthroughRedactor
    pub trace_redaction: Option<std::sync::Arc<dyn crate::api::trace_redactor::TraceRedactor>>,

    /// Outbound proxy URI (RFC 3261 §8.1.2). When set, a `Route:
    /// <outbound-proxy-uri;lr>` header is pre-loaded as the first Route on
    /// every outgoing INVITE this UA originates, forcing the dialog-
    /// initiating request through the specified proxy. Typical values:
    /// `sip:sbc.example.com;lr`, `sips:sbc.example.com:5061;lr`.
    ///
    /// The URI should carry the `;lr` parameter to signal a loose-routing
    /// proxy (RFC 3261 §16.12.1.1). rvoip-sip does **not** auto-add `;lr`
    /// — set it explicitly in the URI string.
    ///
    /// Applied to outgoing INVITEs and REGISTERs. For REGISTER, the registrar
    /// remains the SIP Request-URI while the network destination is the
    /// outbound proxy and a loose Route header is included. `None` (the
    /// default) suppresses the header entirely. Per-request override is not
    /// yet exposed.
    pub outbound_proxy_uri: Option<String>,

    /// Enable RFC 5626 "SIP Outbound" behaviour on outgoing REGISTERs.
    ///
    /// When `true` and [`Config::sip_instance`] is set, the REGISTER Contact
    /// carries the outbound-aware parameters:
    ///
    /// - `+sip.instance="<urn:...>"` (RFC 5626 §4.1) — UA-stable instance
    ///   URN, so the registrar can associate a binding with a specific
    ///   physical device across flow failures.
    /// - `reg-id=1` (RFC 5626 §4.2) — flow identifier. Multi-flow support
    ///   will bump this; today we always register flow 1.
    /// - The Contact URI gets a `;ob` flag (RFC 5626 §5.4) signalling that
    ///   the UA wants the registrar to preserve the flow association.
    ///
    /// Enable this for carriers and SBCs that assume RFC 5626 — most
    /// modern carrier infra does. Default: `false` (pre-5626 REGISTER
    /// behaviour for backwards compatibility).
    ///
    /// When the registrar echoes the outbound Contact in a 2xx REGISTER,
    /// rvoip-sip-dialog starts CRLFCRLF keep-alive pings on the registration
    /// flow. Flow failure is surfaced back into rvoip-sip so the
    /// registration can be refreshed.
    pub sip_outbound_enabled: bool,

    /// UA-stable instance URN advertised on outbound REGISTERs (RFC 5626
    /// §4.1). Typically a `urn:uuid:<uuid>` generated once per device and
    /// persisted across process restarts. Without this, the registrar
    /// cannot tell a restarted UA apart from a different device with the
    /// same AoR — flow stickiness breaks.
    ///
    /// When [`Config::sip_outbound_enabled`] is `true` and this is `None`,
    /// a warning is logged and outbound-aware parameters are suppressed
    /// on the REGISTER (falling back to pre-5626 behaviour). Callers
    /// SHOULD supply a stable URN explicitly; leaving it `None` is only
    /// appropriate for single-shot dev / lab usage.
    pub sip_instance: Option<String>,

    /// Interval in seconds between RFC 5626 §5.1 CRLFCRLF keep-alive pings
    /// on long-lived TCP / TLS flows. Default 25 s per the RFC
    /// recommendation (ping every 25 s, flow declared dead after 30 s
    /// without a response).
    ///
    /// This is honored when outbound registration flow support is
    /// enabled with a stable [`Config::sip_instance`].
    pub outbound_keepalive_interval_secs: u64,

    /// SIP over WebSocket (RFC 7118) toward an outbound proxy. Set it with
    /// [`Config::with_websocket_outbound`], which also derives the route,
    /// Contact mode and keep-alive interval. `None` (the default) adds no
    /// WebSocket transport.
    pub websocket_outbound: Option<crate::api::websocket_outbound::WebSocketOutbound>,

    /// Peers to probe with periodic out-of-dialog `OPTIONS` (RFC 3261 §11).
    ///
    /// SIP trunks and SBC peering arrangements — Microsoft Teams Direct
    /// Routing among them — expect the SBC side to ping each peer with
    /// `OPTIONS` so both ends know the trunk is up. When this list is
    /// non-empty and [`Config::options_keepalive_interval_secs`] is non-zero,
    /// the coordinator sends one `OPTIONS` to every target one second after
    /// it starts (sooner if the interval is shorter) and then once per
    /// interval until shutdown.
    ///
    /// Each entry is a SIP URI such as
    /// `sip:sip.pstnhub.microsoft.com:5061;transport=tls`. The ping carries
    /// [`Config::contact_uri`] as its `Contact` when one is set, because
    /// some peers check the SBC FQDN there.
    ///
    /// A target is *reachable* when it answers with any final response other
    /// than `408` or `503` — even a `404` proves its SIP stack is up. A
    /// timeout, a transport error, `408` or `503` marks it *unreachable*.
    /// [`Event::PeerReachabilityChanged`](crate::api::events::Event::PeerReachabilityChanged)
    /// is published for each target's first outcome and whenever it flips.
    ///
    /// Default: empty (no pings).
    pub options_keepalive_targets: Vec<String>,

    /// Seconds between [`Config::options_keepalive_targets`] pings. `0`
    /// disables them. Each ping waits up to the smaller of this interval and
    /// 8 seconds for a response. Default: `60`.
    pub options_keepalive_interval_secs: u64,

    /// Automatically refresh successful registrations before they expire.
    ///
    /// When enabled, rvoip-sip schedules a re-REGISTER after a successful
    /// REGISTER 2xx using the registrar-accepted expiry. Default: `true`.
    pub registration_auto_refresh: bool,

    /// Maximum percentage of the refresh interval to subtract as jitter.
    ///
    /// The base refresh interval is 85% of the accepted expiry. Jitter is
    /// applied earlier, never later, so a value of 5 means the refresh fires
    /// between 80.75% and 85% of the accepted expiry. Default: `5`.
    pub registration_refresh_jitter_percent: u8,

    /// Timeout for best-effort unregister during graceful shutdown.
    ///
    /// `0` disables unregister-on-shutdown. Default: `3` seconds.
    pub unregister_on_shutdown_timeout_secs: u64,

    /// SIP TLS signalling mode.
    pub sip_tls_mode: SipTlsMode,

    /// SIP Contact reachability strategy.
    ///
    /// [`SipContactMode::ReachableContact`] is the classic SIP UA model:
    /// the Contact URI is directly reachable by the peer. For SIP TLS that
    /// means this process usually also runs a TLS listener. The registered
    /// flow modes are for proxy/B2BUA deployments where inbound requests are
    /// expected on the existing outbound registration flow.
    pub sip_contact_mode: SipContactMode,

    /// Opt-in compatibility for explicit SIP TLS Contacts on inbound SIPS calls.
    /// Requires an observed TLS transaction. The peer's `sip:...;transport=tls`
    /// Contact (exactly one transport parameter, `tls`) is kept unchanged as
    /// the remote target, so in-dialog requests stay on TLS.
    /// Defaults to `false`. This field is the only switch: the library reads no
    /// environment variable for it, so embedders map deployment settings here.
    pub sip_allow_tls_contact_on_sips: bool,

    /// Trusted record-routing TLS proxies whose accepted connection carries
    /// the in-dialog requests (BYE, re-INVITE, UPDATE, ...) of the calls they
    /// deliver, instead of a new connection dialled to the Record-Route.
    ///
    /// Empty by default, which leaves routing unchanged. A policy applies to
    /// an inbound call only when its INVITE was admitted by the listener
    /// auth policy (for example [`crate::SipListenerAuthPolicy::with_trusted_cidr`])
    /// with a principal whose issuer, tenant and subject equal the policy's,
    /// arrived over TLS from the policy's proxy address, and record-routes
    /// through exactly the policy's loose-routing TLS proxy URI. At most
    /// 64 entries; [`Config::validate`] checks each with
    /// [`SipTlsProxyFlowPolicy::validate`]. See [`SipTlsProxyFlowPolicy`].
    pub sip_tls_proxy_flow_policies: Vec<SipTlsProxyFlowPolicy>,

    /// Keep the in-dialog requests of a call this endpoint placed over SIP
    /// TLS on the certificate-verified connection its INVITE used, while
    /// their next hop is the same route (or Contact) at the same address.
    /// This covers peers that are dialled by DNS name but record-route with
    /// an IP address their certificate does not name. A closed connection
    /// then makes the request fail instead of being redialled. Defaults to
    /// `false` (normal routing).
    pub sip_retain_outbound_tls_flow: bool,

    /// Admission and resource policy for inbound SUBSCRIBE requests
    /// (RFC 6665): which event packages accept new subscriptions, the
    /// largest `Expires` granted, and how many subscriptions are held in
    /// total and per source IP. The default rejects every new subscription
    /// with `403 Forbidden` (no state is kept), caps a granted `Expires` at
    /// 3600 seconds, and holds at most 1024 subscriptions, 64 per source IP;
    /// over a cap the answer is `503` with `Retry-After`. Opt in per event
    /// package with [`SubscriptionPolicy::accept_event_packages`], or restore
    /// the earlier accept-everything behaviour with
    /// [`SubscriptionPolicy::accept_all`]. REFER transfers (RFC 3515
    /// implicit subscriptions) and this endpoint's own outbound
    /// subscriptions are not affected.
    pub sip_subscription_policy: SubscriptionPolicy,

    /// What this endpoint implements as a UAS. Inbound requests are checked
    /// against it before they are processed (RFC 3261 §8.2: 405/501 with
    /// Allow, 416, 420 with Unsupported, 415 with Accept, 406), and the
    /// automatic OPTIONS response advertises it in Allow, Supported and
    /// Accept (RFC 3261 §11.2). The default lists what rvoip implements.
    /// Add an option tag only when the application implements that
    /// extension, for example `replaces` (RFC 3891) for an application that
    /// performs call replacement itself. `100rel` is withdrawn automatically
    /// when [`Config::use_100rel`] is [`RelUsage::NotSupported`].
    pub uas_capabilities: UasCapabilities,

    /// How inbound OPTIONS requests are answered. Set with
    /// [`Config::with_options_policy`] or
    /// [`Config::with_options_unavailable_while_draining`]; the default
    /// always answers `200 OK`.
    pub(crate) inbound_options: InboundOptionsAnswer,

    /// Optional local SIP TLS listener address. Used for
    /// [`SipTlsMode::ServerOnly`] and [`SipTlsMode::ClientAndServer`].
    /// When unset, rvoip-sip-dialog retains its legacy default of deriving the
    /// TLS listener address from [`Config::bind_addr`] by adding 1 to the
    /// port.
    pub tls_bind_addr: Option<SocketAddr>,

    /// Optional advertised address for SIP TLS Via sent-by and fallback
    /// Contact generation. This is distinct from [`Config::tls_bind_addr`]:
    /// bind can be `0.0.0.0`, while the advertised address must be routable
    /// by peers.
    pub tls_advertised_addr: Option<SocketAddr>,

    /// Optional Contact URI override used by rvoip-sip-dialog for
    /// dialog-creating and target-refresh requests. Registrations can
    /// still override Contact per REGISTER via [`Registration`].
    pub contact_uri: Option<String>,

    /// Path to the PEM-encoded TLS listener certificate (RFC 3261
    /// §26.2 / RFC 5630). Required only for [`SipTlsMode::ServerOnly`]
    /// and [`SipTlsMode::ClientAndServer`]. It is not required for
    /// [`SipTlsMode::ClientOnly`], where this endpoint connects to a
    /// remote TLS server and verifies that server's certificate.
    pub tls_cert_path: Option<std::path::PathBuf>,

    /// Path to the PEM-encoded PKCS#8 listener private key matching
    /// [`Config::tls_cert_path`].
    pub tls_key_path: Option<std::path::PathBuf>,

    /// Optional PEM-encoded client certificate chain for mutual TLS.
    /// Leave unset for normal server-authenticated SIP TLS.
    pub tls_client_cert_path: Option<std::path::PathBuf>,

    /// Optional PEM-encoded PKCS#8 private key matching
    /// [`Config::tls_client_cert_path`].
    pub tls_client_key_path: Option<std::path::PathBuf>,

    /// Optional path to a PEM-encoded CA bundle to *add to* the system
    /// trust store on the client side. Used for enterprise PKI / private
    /// carriers where the server cert is signed by a private CA not in
    /// the system root store. Default: `None` (system roots only).
    pub tls_extra_ca_path: Option<std::path::PathBuf>,

    /// Inbound SIP TLS client-certificate verification policy.
    ///
    /// This controls certificates presented by peers connecting to this
    /// listener. It is independent from [`Config::tls_client_cert_path`],
    /// which controls the certificate this endpoint presents on outbound
    /// connections. The default is disabled. Tenant-bound mTLS listener
    /// mappings require `Optional` or `Required` with an explicit client CA.
    pub tls_server_client_auth: rvoip_sip_transport::transport::tls::TlsServerClientAuthConfig,

    /// Per-flow behaviour of the SIP TLS transport: what a reader does while
    /// the transaction layer's event queue is full, `TCP_NODELAY`, and an
    /// optional ingress admission hook that can answer or drop messages
    /// before they are queued.
    ///
    /// The default pauses reads (TCP backpressure to the peer) for at most
    /// 600 s instead of closing a shared flow, sets `TCP_NODELAY`, and
    /// installs no hook. Keep a clone to read
    /// [`TlsFlowConfig::stats`](rvoip_sip_transport::TlsFlowConfig::stats).
    ///
    /// Set
    /// [`bind_outbound_to_local_ip`](rvoip_sip_transport::TlsFlowConfig::bind_outbound_to_local_ip)
    /// to make dialed TLS connections leave from the TLS listener's IP
    /// address; [`Config::with_sip_bind_outbound_to_local_ip`] sets it
    /// together with the TCP equivalent in [`Config::sip_tcp_flow`].
    pub sip_tls_flow: rvoip_sip_transport::TlsFlowConfig,

    /// Outbound behaviour of the SIP TCP transport.
    ///
    /// With
    /// [`bind_outbound_to_local_ip`](rvoip_sip_transport::TcpFlowConfig::bind_outbound_to_local_ip)
    /// set, every TCP connection this endpoint dials is bound to the IP
    /// address of [`Config::bind_addr`] before it connects, so the flow
    /// leaves from that address rather than the one the kernel's routing
    /// table picks. Use it when one host runs several endpoints, each bound
    /// to its own address (for example a multi-source load generator). It
    /// has no effect when the bind address is unspecified (`0.0.0.0` /
    /// `::`). Default: [`TcpFlowConfig::default`](rvoip_sip_transport::TcpFlowConfig),
    /// the kernel picks the source address.
    ///
    /// [`max_message_bytes`](rvoip_sip_transport::TcpFlowConfig::max_message_bytes)
    /// bounds how much one connection buffers for a single inbound message
    /// (default 1 MiB); [`Config::with_sip_stream_max_message_bytes`] sets
    /// it together with the TLS equivalent in [`Config::sip_tls_flow`].
    pub sip_tcp_flow: rvoip_sip_transport::TcpFlowConfig,

    /// Coordinator-wide early policy for the UDP, TCP and TLS receive paths.
    #[cfg(feature = "sip-policy")]
    pub sip_ingress_policy: Option<rvoip_sip_transport::IngressPolicy>,

    /// **Dev only.** When `true`, server certs are accepted without
    /// identity verification. Required for self-signed test certs. The
    /// TLS handshake still runs end-to-end (encrypted), but a malicious
    /// peer can MITM. Default: `false`. **Must not** be enabled in
    /// production.
    ///
    /// Gated behind the `dev-insecure-tls` Cargo feature — production
    /// builds physically cannot access this field. The matching
    /// `InsecureCertVerifier` in `sip-transport` is also feature-gated,
    /// so even with the feature enabled the verifier type only exists
    /// in the dev-build binary.
    #[cfg(feature = "dev-insecure-tls")]
    pub tls_insecure_skip_verify: bool,

    /// Offer RFC 4568 SDES-SRTP on outgoing INVITEs.
    ///
    /// When `true`:
    ///
    /// - The `m=audio` line in the offer uses `RTP/SAVP` (RFC 4568
    ///   §3.1.4) instead of `RTP/AVP`.
    /// - One `a=crypto:` line per suite in
    ///   [`Config::srtp_offered_suites`] is attached, each with a
    ///   freshly-generated master key (RFC 4568 §6.1).
    /// - When the answer accepts SRTP, paired `SrtpContext`s are
    ///   installed on the outgoing+incoming RTP transport before the
    ///   first packet flows. All RTP payload is then AES-encrypted
    ///   end-to-end per RFC 3711.
    ///
    /// Enable this when targeting:
    /// - **Cloud SIP carriers** (Twilio, Vonage, Bandwidth, Telnyx)
    ///   on production tier — they typically require `srtp=mandatory`.
    /// - **Modern Asterisk / FreeSWITCH** trunks configured with
    ///   `srtp=mandatory`.
    /// - **Microsoft Teams Direct Routing** (which also requires TLS
    ///   for signalling — see [`Config::tls_cert_path`]).
    ///
    /// Leave disabled (the default) for:
    /// - LAN-only PBX deployments where carriers don't enforce SRTP.
    /// - Dev / lab setups exercising the RTP path without crypto
    ///   overhead.
    /// - Codec / RTP profile experiments where SRTP would obscure
    ///   the wire bytes.
    ///
    /// See [`Config::srtp_required`] for the strict-mode variant.
    pub offer_srtp: bool,

    /// Offer RTP/RTCP multiplexing (`a=rtcp-mux`, RFC 5761) in every SDP offer.
    ///
    /// The media stack runs RTP and RTCP on one socket, so periodic RTCP
    /// reports flow only when the offer and the answer both carry
    /// `a=rtcp-mux`. With this on, every offer rvoip generates (initial
    /// INVITE, re-INVITE/UPDATE, hold/resume, late-SDP offers in 200 OK)
    /// carries it. A peer that answers without it simply gets no periodic
    /// RTCP: nothing is sent to the RTP port or to RTP port + 1
    /// (RFC 5761 §5.1.1). Answers are unaffected: they echo `a=rtcp-mux`
    /// only when the peer's offer had it.
    ///
    /// Set to `false` for an interop-sensitive peer that mishandles the
    /// attribute; offers then omit it, as releases before 0.4.0 did, and
    /// those calls carry no periodic RTCP. Ignored when
    /// [`Config::rtcp_mux_required`] is `true`, which always offers mux.
    ///
    /// Default: `true`.
    pub offer_rtcp_mux: bool,

    /// Require SDP negotiation of RTP/RTCP multiplexing (`a=rtcp-mux`,
    /// RFC 5761) for the call's single media socket. Default: `false`.
    ///
    /// This field is the reference for how rvoip sends RTCP.
    ///
    /// # How RTCP reaches a peer
    ///
    /// Periodic RTCP sender/receiver reports (SR/RR) reach a peer in one of
    /// two ways:
    ///
    /// - **Multiplexed** (the default path): the offer and the answer both
    ///   carry `a=rtcp-mux`, and RTCP shares the call's RTP port.
    /// - **Separate RTCP port**: with [`Config::rtcp_non_mux`] on, a peer that
    ///   declines mux gets RTCP from our RTP port + 1 to its RTCP port.
    ///
    /// With neither, a peer that declines mux gets no periodic RTCP at all:
    /// RFC 5761 forbids sending RTCP to its RTP port, and nothing ever is.
    /// RTP itself is unaffected either way.
    ///
    /// # Who negotiates mux
    ///
    /// When rvoip answers, it accepts mux whenever the offer carries
    /// `a=rtcp-mux`. rvoip's own offers carry `a=rtcp-mux` by default
    /// ([`Config::offer_rtcp_mux`]), so RTCP flows with any peer that echoes
    /// it. With this field `true` offers also carry `a=rtcp-mux-only` and the
    /// peer must echo it. Inspect the negotiated SDP if you need to know what
    /// a given call ended up with.
    ///
    /// # Strict mode
    ///
    /// With `rtcp_mux_required = true` a peer that declines mux fails
    /// negotiation instead of silently running without RTCP: an inbound
    /// offer without `a=rtcp-mux` is refused, and an outbound call whose
    /// answer omits it fails. Turn it on when you control both ends, or know
    /// the peer supports mux (WebRTC gateways, modern SBCs and softphones),
    /// and RTCP matters to you. Strict mode wins over
    /// [`Config::rtcp_non_mux`]: no RTCP port is reserved, and no `a=rtcp:`
    /// accompanies `a=rtcp-mux-only` (RFC 8858 §5.3).
    ///
    /// # What a peer that declines mux loses
    ///
    /// With the default `false` and [`Config::rtcp_non_mux`] off, a peer that
    /// declines mux still gets a working call, but rvoip sends it **no
    /// periodic RTCP**. Turn on [`Config::rtcp_non_mux`] to avoid this.
    /// Operationally, without it:
    ///
    /// - **No RTCP quality statistics**: the peer receives no SR/RR from
    ///   rvoip, so its loss, jitter and round-trip figures for the call are
    ///   empty, and reports built on RTCP (carrier QoS dashboards, RTCP-XR
    ///   style monitoring) show nothing for these calls.
    /// - **RTCP-based dead-media detection can misfire**: an SBC or PBX that
    ///   tears calls down when RTCP stops arriving (an RTCP inactivity or
    ///   "media timeout on RTCP" setting) may hang up a healthy call. Use the
    ///   SBC's RTP inactivity timer instead, require mux, or enable
    ///   [`Config::rtcp_non_mux`].
    /// - **No peer-reported quality here either**: rvoip receives no RTCP
    ///   from the peer, so the `rtt_ms` and `remote_*` fields of
    ///   [`MediaQualityStats`](crate::MediaQualityStats) stay `None`; local
    ///   statistics still work.
    ///
    /// # Example
    ///
    /// ```
    /// use rvoip_sip::Config;
    ///
    /// // Insist on RTCP: peers that cannot multiplex RTCP are refused.
    /// let mut config = Config::on("alice", "203.0.113.10".parse().unwrap(), 5060);
    /// config.rtcp_mux_required = true;
    /// ```
    pub rtcp_mux_required: bool,

    /// How often to sample per-call media quality and publish
    /// [`Event::MediaQualityChanged`](crate::Event::MediaQualityChanged) for
    /// every call that has sent or received RTP.
    ///
    /// Default: `None` — no periodic events. Quality is still available on
    /// demand from [`UnifiedCoordinator::media_quality`], which needs no
    /// configuration. Periodic emission is opt-in because on a busy server it
    /// adds one event per call per interval to the shared application event
    /// stream, where it competes with call-lifecycle events for every
    /// subscriber's buffer. `Some(Duration::from_secs(5))` is a reasonable
    /// cadence: RTCP reports, which feed the `remote_*` fields, arrive on a
    /// multi-second interval themselves. A zero interval is rejected by
    /// [`Config::validate`].
    ///
    /// The sampler also feeds `rvoip-core`: with it on, SIP media streams
    /// report `has_quality_measurement() == true` and the orchestrator emits
    /// `Event::MediaQuality` for SIP connections.
    pub media_quality_interval: Option<Duration>,

    /// How long [`AudioSender::send`](crate::api::audio::AudioSender::send)
    /// (and so `EndpointAudioSender::send`) waits for room when a call's
    /// outbound audio queue is full.
    ///
    /// Each call's outbound audio passes through a bounded queue to its
    /// media pump: nine pending frames plus the one being sent, 200 ms of
    /// 20 ms audio. A producer faster than real time (TTS, a file reader)
    /// fills it; `send` then waits for the pump to take a frame instead of
    /// failing. If the queue is still full when this wait ends, that one
    /// frame is refused with [`SessionError::Timeout`] and the stream stays
    /// open, so the application can retry or drop it. A media failure or
    /// hang-up still ends the stream at once, whatever this is set to.
    /// [`AudioSender::send_timeout`](crate::api::audio::AudioSender::send_timeout)
    /// overrides the wait per call.
    ///
    /// `Duration::ZERO` never waits: a full queue refuses the frame at once,
    /// still without closing the stream.
    ///
    /// Default: 60 ms, three 20 ms frame periods. The pump is not paced; it
    /// hands each frame to the transport as soon as it has one, so in a
    /// healthy call a full queue frees a slot within one scheduler turn and
    /// the wait is far shorter than this. A wait of three frame periods
    /// rides out a busy runtime or a brief transport stall without the
    /// application seeing an error, while a pump that is stuck for longer is
    /// reported before a real-time producer falls more than three frames
    /// behind its own clock.
    pub audio_send_timeout: Duration,

    /// Send and receive RTCP on a separate port for peers that decline
    /// RTP/RTCP multiplexing.
    ///
    /// Many PBXes (Asterisk with its default pjsip settings, for example)
    /// and carriers do not do `a=rtcp-mux`. Without this option their calls
    /// carry no RTCP, so neither side gets loss, jitter or round-trip
    /// reports. With it:
    /// - Each call reserves an even RTP port and the port above it for RTCP
    ///   (RFC 3550 §11), together, so concurrent calls never share one.
    ///   Calls rvoip offers (outbound INVITEs, late-SDP 200 OKs) reserve the
    ///   pair up front, because the answer may decline mux; inbound calls
    ///   reserve it only when the offer lacks `a=rtcp-mux`.
    /// - Offers carry `a=rtcp:<port>` (RFC 3605) next to `a=rtcp-mux`, and
    ///   answers to non-mux offers carry it too.
    /// - When the peer declines mux, periodic SR/RR reports and the
    ///   close-time BYE go from our RTCP port to the peer's `a=rtcp:`
    ///   address, or its RTP port + 1 when it names none. Reports arriving
    ///   on our RTCP port are accepted only from the call's peer, and
    ///   SRTCP protects them whenever SRTP is in use.
    /// - When the peer accepts mux, RTCP shares the RTP port as usual and
    ///   the RTCP port is released as soon as the negotiation commits.
    ///
    /// # With SRTP
    ///
    /// SDES-SRTP (`a=crypto`) keys both ports from the one negotiated key.
    /// DTLS-SRTP ([`SrtpKeyingMode::DtlsSrtp`]) runs a second DTLS handshake
    /// on the RTCP port, as RFC 5764 §4.1 requires when RTP and RTCP are not
    /// multiplexed: same `a=setup` role, same certificate and
    /// `a=fingerprint`, its own SRTCP keys. The two handshakes run at the
    /// same time once the answer commits. Until the RTCP handshake finishes
    /// the RTCP port sends nothing and drops everything it receives. If it
    /// fails (timeout, or a certificate the SDP did not name), the call
    /// keeps its SRTP media and simply has no RTCP; a warning is logged.
    ///
    /// Behind NAT, a peer's RTCP is learned from the source it actually
    /// arrives from (symmetric RTCP, following the symmetric-RTP policy in
    /// [`SipNatConfig`]), but only from a report carrying the SSRC of the RTP
    /// stream already latched, from the same IP. A static public address
    /// whose port differs from the local RTP port gets no `a=rtcp:`, and a
    /// NAT that does not keep RTP + 1 adjacent may lose RTCP the peer sends
    /// before it hears from us.
    ///
    /// Cost: a call that keeps its RTCP port uses two ports, so a media port
    /// range filled with such calls holds half as many calls (size
    /// [`Config::media_port_start`]..=[`Config::media_port_end`]
    /// accordingly). Ignored, and no port reserved, when ICE is enabled
    /// (ICE here negotiates RTP's component only), in strict
    /// [`Config::rtcp_mux_required`] mode, and in signalling-only media
    /// mode.
    ///
    /// Default: `false` — RTCP flows only to peers that multiplex.
    pub rtcp_non_mux: bool,

    /// Send RFC 3611 VoIP-metrics extended reports (RTCP XR) to peers that
    /// ask for them.
    ///
    /// When `true`, a call whose remote SDP carries `a=rtcp-xr` naming
    /// `voip-metrics` (RFC 3611 §5.1) appends a VoIP-metrics block — loss,
    /// discard rate, round-trip delay, R-factor and MOS for the stream it
    /// receives — to each periodic RTCP report. Calls whose peer did not ask
    /// get none. rvoip does not itself advertise `a=rtcp-xr`.
    ///
    /// Enable it for carriers or monitoring systems that collect per-call
    /// quality from RTCP XR. Default: `false` — no XR is ever sent.
    pub rtcp_xr_voip_metrics: bool,

    /// Let the RTCP report interval use the RFC 3550 §6.2 reduced minimum.
    ///
    /// RTCP reports go out on average every 5 / (e − 3/2) ≈ 4.1 seconds,
    /// randomised between about 2 and 6 seconds, as RFC 3550 recommends. When
    /// `true`, the five-second minimum becomes 360 divided by the session
    /// bandwidth in kbit/s whenever that is smaller: about 4.5 s for G.711
    /// (80 kbit/s with headers), less for wideband sessions. Narrowband
    /// codecs below 72 kbit/s keep five seconds.
    ///
    /// Enable it when you need RTT and loss feedback sooner, at the cost of
    /// more RTCP traffic. Default: `false` — the fixed five-second minimum.
    pub rtcp_reduced_minimum_interval: bool,

    /// Select how SRTP keys are established when [`Config::offer_srtp`] is
    /// enabled. SDES remains the compatibility default. DTLS-SRTP requires
    /// the `dtls-srtp` Cargo feature and full media mode; configuration fails
    /// closed when either requirement is missing. A call whose DTLS-SRTP
    /// handshake fails is ended; see [`SrtpKeyingMode::DtlsSrtp`].
    pub srtp_keying: SrtpKeyingMode,

    /// DTLS role to advertise on outgoing offers when
    /// [`Config::srtp_keying`] is [`SrtpKeyingMode::DtlsSrtp`].
    ///
    /// The default is [`DtlsSetupRole::Actpass`]. Choose
    /// [`DtlsSetupRole::Active`] for a client behind NAT that must open the
    /// media path by sending the first DTLS packet.
    pub dtls_setup_role: DtlsSetupRole,

    /// DTLS role to answer with when an incoming offer says
    /// `a=setup:actpass`, when [`Config::srtp_keying`] is
    /// [`SrtpKeyingMode::DtlsSrtp`].
    ///
    /// The default is [`DtlsActpassAnswerRole::Active`] (RFC 5763 §5,
    /// RFC 8829 §5.3.1). See [`DtlsActpassAnswerRole`] for the NAT trade-off
    /// of [`DtlsActpassAnswerRole::Passive`]. Offers of `active` or `passive`
    /// always get the complementary answer.
    pub dtls_actpass_answer_role: DtlsActpassAnswerRole,

    /// Inbound jitter buffer: playout smoothing and packet-loss concealment
    /// for received audio.
    ///
    /// With `Some(config)`, each call's decoded inbound frames go through a
    /// [`PlayoutBuffer`](rvoip_media_core::processing::audio::playout::PlayoutBuffer)
    /// that:
    ///
    /// - holds a short backlog so frames arriving in bursts are played out
    ///   evenly on a local media clock;
    /// - reorders frames by RTP timestamp, and drops a frame that arrives
    ///   after its playout moment rather than playing audio out of order;
    /// - conceals a missing frame by replaying the previous one with a fading
    ///   gain, then plays silence once the loss runs past
    ///   [`PlayoutConfig::max_consecutive_concealed`](crate::PlayoutConfig::max_consecutive_concealed);
    /// - tracks remote clock skew and drains excess depth, so a burst does
    ///   not become permanent latency.
    ///
    /// With `None`, frames are forwarded exactly as they arrive: arrival
    /// order, no pacing, and a gap wherever a packet was lost.
    ///
    /// **Default: `None`** from [`Config::local`], [`Config::on`],
    /// [`Config::local_lab`], [`Config::lan_pbx`] and the Asterisk/FreeSWITCH
    /// profiles. The internet-facing profiles — [`Config::carrier_sbc`],
    /// [`Config::carrier_trunk_udp`], [`Config::public_server`],
    /// [`Config::behind_nat`], [`Config::proxy_rtpengine`] and
    /// [`Config::tls_direct_routing`] — set `Some(PlayoutConfig::default())`.
    ///
    /// # Knobs
    ///
    /// Depths are in frames: one decoded RTP packet, 20 ms at the usual
    /// telephony ptime. See [`PlayoutConfig`](crate::PlayoutConfig) for the
    /// full description.
    ///
    /// | Field | Default | Meaning |
    /// | --- | --- | --- |
    /// | `target_depth_frames` | `2` (~40 ms) | Backlog held before and during playout. |
    /// | `max_depth_frames` | `10` (~200 ms) | Ceiling on the backlog; older frames are dropped beyond it. |
    /// | `max_consecutive_concealed` | `5` (~100 ms) | Lost frames concealed before switching to silence. |
    /// | `adaptive` | `true` | Grow the depth with measured jitter, up to `max_depth_frames`. |
    ///
    /// # Latency cost
    ///
    /// The buffer adds about `target_depth_frames × ptime` of mouth-to-ear
    /// delay: ~40 ms at the default depth and 20 ms ptime, more while the
    /// adaptive depth has grown on a jittery route (bounded by
    /// `max_depth_frames`, ~200 ms). The first inbound frame is delivered
    /// that much later than it would be without the buffer.
    ///
    /// # When to turn it on
    ///
    /// On any route that crosses the public internet — carrier trunks,
    /// SBCs, remote softphones, mobile or Wi-Fi endpoints. Those routes
    /// deliver audio in bursts and lose packets, and without a buffer a
    /// listener (or a speech recognizer) hears them directly as clicks and
    /// dropouts.
    ///
    /// # When to leave it off
    ///
    /// On a LAN, and in labs and tests. A clean switched network has
    /// nothing to smooth, so the buffer only adds latency, and packet-level
    /// tests that assert on exact arrival order, first-frame timing or raw
    /// gaps need frames passed through untouched.
    ///
    /// # Scope
    ///
    /// The buffer is applied on the inbound side of the per-call
    /// [`MediaStream`](rvoip_core::stream::MediaStream) that
    /// [`SipAdapter`](crate::SipAdapter) exposes to the `rvoip-core`
    /// orchestrator (and therefore to bridges and the `rvoip` facade).
    /// Direct PCM subscriptions such as
    /// [`UnifiedCoordinator::subscribe_to_audio`] receive frames as decoded;
    /// wrap them in a `PlayoutBuffer` yourself if you need smoothing there.
    ///
    /// # Examples
    ///
    /// ```
    /// use rvoip_sip::{Config, PlayoutConfig};
    ///
    /// // A carrier trunk on a public address: production default (~40 ms).
    /// let mut trunk = Config::on("trunk", "203.0.113.10".parse().unwrap(), 5060);
    /// trunk.playout = Some(PlayoutConfig::default());
    ///
    /// // A jittery mobile route: trade more delay for fewer dropouts.
    /// let mut mobile = Config::on("mobile", "203.0.113.11".parse().unwrap(), 5060);
    /// mobile.playout = Some(PlayoutConfig {
    ///     target_depth_frames: 4, // ~80 ms
    ///     max_depth_frames: 15,   // ~300 ms ceiling
    ///     ..PlayoutConfig::default()
    /// });
    ///
    /// // LAN or lab: forward frames as they arrive (the default).
    /// let lab = Config::local("alice", 5060);
    /// assert!(lab.playout.is_none());
    /// ```
    pub playout: Option<crate::PlayoutConfig>,

    /// ICE posture (RFC 8445). `Disabled` is today's behavior exactly.
    ///
    /// `Lite` answers connectivity checks on the advertised address — the
    /// right mode for a server on a public or 1:1-NAT address. `Full` runs
    /// the whole agent: gathering, checks, nomination — the mode for an
    /// endpoint behind NAT, and for reaching peers that are. Requires
    /// rtcp-mux semantics on the media socket (the default single-socket
    /// layout): ICE v1 traverses one component.
    pub ice: crate::adapters::ice_adapter::SipIcePolicy,

    /// Most peer-reflexive candidates each call's ICE agent learns from
    /// inbound connectivity checks (RFC 8445 §7.3.1.3), per component.
    ///
    /// Each authenticated check from a new source address would otherwise
    /// add a candidate, so checks replayed from many spoofed sources could
    /// grow memory without bound. Past the cap, checks from further unknown
    /// sources are still answered but learn nothing. `0` disables
    /// peer-reflexive learning. Ignored when [`Config::ice`] is `Disabled`,
    /// and by `Lite`, which learns no candidates.
    ///
    /// Default: 64 ([`rvoip_ice_core::DEFAULT_MAX_PEER_REFLEXIVE_CANDIDATES`]),
    /// the agent's pair-table size and far above the handful a genuine peer
    /// produces.
    pub ice_max_peer_reflexive_candidates: usize,

    /// Refuse to fall back to plaintext RTP when SRTP can't be
    /// negotiated.
    ///
    /// - **UAC**: a remote SDP answer without an acceptable
    ///   `a=crypto:` line causes the call to surface as
    ///   [`Event::CallFailed`](crate::api::events::Event::CallFailed)
    ///   rather than silently downgrading.
    /// - **UAS**: an offer without `a=crypto:` is rejected with
    ///   `488 Not Acceptable Here`.
    ///
    /// Mirrors the RFC 3261 `Require:` header semantic — fail
    /// loudly rather than silently downgrade a security guarantee.
    /// Pair with [`Config::offer_srtp`] = `true` for the canonical
    /// "I require encrypted media" stance.
    ///
    /// Default: `false` — soft-prefer SRTP but accept plaintext.
    pub srtp_required: bool,

    /// SRTP crypto suites to advertise on outgoing offers, in preference
    /// order. For SDES these become `a=crypto:` attributes; for DTLS-SRTP
    /// they become `use_srtp` protection profiles in the DTLS ClientHello.
    /// The answerer picks the first suite it supports.
    ///
    /// Default:
    /// `[AesCm128HmacSha1_80, AesCm128HmacSha1_32]` —
    /// RFC 4568 §6.2.1 MTI suite first (`_80`, ubiquitous), then
    /// `_32` (smaller auth tag for bandwidth-conscious carriers).
    /// Modify when a specific carrier requires a non-default preference.
    /// DTLS-SRTP currently supports only the two AES-128 suites.
    pub srtp_offered_suites: Vec<CryptoSuite>,

    /// Override the RTP-side public address advertised in SDP `c=` /
    /// `o=` and `m=audio <port>` lines. Use when:
    ///
    /// - The rvoip-sip process runs behind a 1:1 NAT or IP alias
    ///   and the operator already knows the external IP/port.
    /// - The deployment uses an SBC that performs media latching, and
    ///   we want to advertise the SBC's public IP rather than rely on
    ///   STUN.
    ///
    /// Mutually exclusive with [`Config::stun_server`]. If both are
    /// set, the static override wins and a warning is logged.
    /// Default: `None` — advertise the local interface address (today's
    /// behaviour).
    pub media_public_addr: Option<SocketAddr>,

    /// Enable AMR discontinuous transmission: replace silence with SID
    /// (comfort-noise) frames and gaps rather than coding it as speech.
    ///
    /// Local sender policy, not a negotiated parameter. RFC 4867 defines no
    /// fmtp for DTX and a sender may use it without telling the peer, because
    /// every conforming AMR receiver must handle SID and NO_DATA frames
    /// regardless. It therefore needs no offer/answer support and cannot be
    /// refused by the far end — but it does change what goes on the wire, so
    /// it is off unless a deployment asks for it.
    ///
    /// Ignored by every codec but AMR. Default: `false`.
    ///
    /// Private with a builder on purpose: it was added while `Config`'s
    /// constructible shape was frozen, and this is media policy, not
    /// signaling — set it with [`Config::with_amr_dtx`].
    amr_dtx: bool,

    /// Let AMR sessions ask the peer to change rate on their own.
    ///
    /// A damper watches which modes actually arrive and, at most once every
    /// five seconds, asks for one step toward a mode the peer is not using —
    /// the shape rtpengine documents. Like [`Config::with_amr_dtx`] this is
    /// local policy: a codec mode request is advice to the sender and needs
    /// no negotiation.
    ///
    /// Off by default, and deliberately so: an automatic requester that damps
    /// badly oscillates the peer's rate, which is worse than never asking.
    /// Explicit `request_peer_codec_mode` calls always outrank it.
    ///
    /// Ignored by every codec but AMR. Default: `false`. Set with
    /// [`Config::with_amr_auto_cmr`].
    amr_auto_cmr: bool,

    /// Restrict AMR to these modes, offered as RFC 4867 `mode-set`.
    ///
    /// Unlike [`Config::with_amr_dtx`] and [`Config::with_amr_auto_cmr`],
    /// this one is negotiated rather than local policy. `mode-set` is
    /// bi-directional
    /// (RFC 4867 §8.1): one active set governs both directions, so naming
    /// modes here constrains what the peer may send as well as what this
    /// endpoint sends, and a conforming answerer must echo the set or reject
    /// the payload type.
    ///
    /// Members are mode *indices*, not bitrates: 0..=7 for narrowband
    /// (4.75 – 12.2 kbit/s) and 0..=8 for wideband (6.6 – 23.85 kbit/s).
    /// Members outside the variant's range are dropped rather than offered,
    /// since a set naming a mode the variant lacks is one a peer may reject
    /// the whole payload type over. The rendered list is sorted and
    /// deduplicated so an offer and its echo compare byte for byte.
    ///
    /// Empty or `None` offers no `mode-set` at all, which is the correct
    /// thing for an endpoint that supports every mode — and is the default.
    /// Set it when a deployment or a conformance run needs a specific rate,
    /// such as pinning AMR-WB to 12.65 kbit/s with `Some(vec![2])`.
    ///
    /// Ignored by every codec but AMR. Default: `None`. Set with
    /// [`Config::with_amr_mode_set`].
    amr_mode_set: Option<Vec<u8>>,

    /// Media allocation behavior.
    ///
    /// Default: [`MediaMode::Enabled`], which allocates real media-core RTP
    /// sessions and RTP ports. [`MediaMode::SignalingOnly`] skips media-core
    /// RTP allocation but still emits SDP; useful for signaling-only services
    /// and controlled tests.
    pub media_mode: MediaMode,

    /// Optional capacity hint for media-core session and RTP port indexes.
    ///
    /// This is intentionally separate from [`Config::server_call_capacity`]:
    /// high-CPS media servers may want RTP/media preallocation without
    /// inflating SIP dialog and transaction indexes.
    pub media_session_capacity: Option<usize>,

    /// RTP session queue sizing for SIP media calls.
    pub rtp_session_buffer_config: RtpSessionBufferConfig,

    /// RTP transport event and receive buffer sizing for SIP media calls.
    pub rtp_transport_buffer_config: RtpTransportBufferConfig,

    /// Per-packet RTP taps for each call, off by default; see
    /// [`Config::with_rtp_tap_provider`].
    pub rtp_tap_provider: Option<Arc<dyn crate::api::rtp_tap::RtpTapProvider>>,

    /// Media-core controller pool and capacity tuning for SIP media calls.
    pub media_session_controller_config: MediaSessionControllerConfig,

    /// Layout of the process-wide media executor (shared lanes and their
    /// worker threads, or dedicated single-threaded lanes, optionally pinned
    /// to CPUs); `None` leaves it at the default single shared lane.
    ///
    /// The media executor is shared by every coordinator in the process and
    /// starts on first use, so the layout is installed when the coordinator
    /// is created: before the first call. A coordinator whose layout differs
    /// from the one already in effect fails to start with a configuration
    /// error. See [`MediaRuntimeConfig`].
    pub media_runtime: Option<MediaRuntimeConfig>,

    /// The process-wide media executor: [`MediaExecutorConfig::v1`], the
    /// per-call task graph, or [`MediaExecutorConfig::v2`], inline receive on
    /// the socket owner with lane pollers, a lane clock and synchronous
    /// sends, with per-feature switches. `None` leaves the default (v1).
    ///
    /// Like [`Self::media_runtime`] it is shared by every coordinator in the
    /// process and captured when media objects are built, so it is installed
    /// when the coordinator is created, before the first call. A coordinator
    /// whose executor differs from the one already in effect fails to start
    /// with a configuration error.
    pub media_executor: Option<MediaExecutorConfig>,

    /// STUN server (RFC 8489 §14) used to discover each RTP socket's exact
    /// public mapping before its SDP is rendered. Format: `"host:port"` or `"host"`
    /// (default port 3478). Common public servers:
    /// `stun.l.google.com:19302`, `stun.cloudflare.com:3478`.
    ///
    /// The probe uses the allocated per-call RTP socket, so its mapped IP and
    /// port match the media path. SDP generation waits up to 1.5 seconds for
    /// discovery. Failure is soft: timeout, resolution, or parse errors log a
    /// warning and fall back to the local interface address. Use a static
    /// [`Config::media_public_addr`] when the mapping is already known.
    ///
    /// Default: `None` — no probe runs (today's behaviour).
    pub stun_server: Option<String>,

    /// RFC 3389 Comfort Noise (PT 13) advertisement.
    ///
    /// When `true`, outgoing offers and answers carry `13` in the
    /// `m=audio` format list plus `a=rtpmap:13 CN/8000` so peers know
    /// we accept Comfort Noise during silence periods. The session
    /// also enables media-core comfort-noise support so callers can drive CN
    /// packets through their chosen media-control path.
    ///
    /// Default: `false` — peers see the pre-Sprint-3 PCMU + PCMA +
    /// telephone-event format set with no CN.
    pub comfort_noise_enabled: bool,

    /// RFC 3264 §6 strict codec matching for SDP answers.
    ///
    /// When `true` (default), the SDP answer's format list is the
    /// strict intersection of the offer's formats and our supported
    /// set, in offerer-preference order. RFC-correct: a peer that
    /// offered `0 101` (PCMU + telephone-event only) gets answered
    /// with `0 101`, not `0 8 101`.
    ///
    /// When `false`, the answer always advertises our full supported
    /// set regardless of offer (the pre-Sprint-3.5 permissive
    /// behaviour). Set to `false` for deployments where a carrier or
    /// PBX accidentally relied on the legacy "always full set"
    /// answer shape — this provides a one-line escape hatch back to
    /// the prior behaviour without code changes.
    ///
    /// Default: `true`.
    pub strict_codec_matching: bool,

    /// RTP payload types this UA advertises in outgoing offers and accepts in
    /// answers. Default `[0, 8, 101]` (PCMU + PCMA + telephone-event)
    /// preserves the established beta media profile.
    ///
    /// Beta validation limits this SIP coordinator's negotiable payloads to
    /// PCMU (`0`), PCMA (`8`), telephone-event (`101`),
    /// comfort noise (`13`) when `comfort_noise_enabled = true`, G.729 (`18`)
    /// when the `g729` feature is enabled, Opus (`111`) when the `opus`
    /// feature is enabled, AMR-WB (`104` bandwidth-efficient, `105`
    /// octet-aligned) when `amr-wb` is enabled, and wideband G.711 sampled at
    /// 16 kHz (`120` PCMA/16000, `121` PCMU/16000). When the peer offers
    /// wideband G.711 next to the 8 kHz formats, the answer prefers it.
    ///
    /// With telephone-event (`101`) and a 16 kHz codec (`104`, `105`, `120`,
    /// `121`) in the list, offers also carry `122 telephone-event/16000`, and
    /// an answer keeps the telephone-event format on the chosen codec's clock
    /// (RFC 4733 §7.1.1), on whatever payload type the offer used. DTMF is
    /// then sent and received on that format. Lists without a 16 kHz codec,
    /// the default included, are offered and answered exactly as before.
    ///
    /// G.722 (`9`) retains wire metadata support but is rejected because no
    /// working encoder/decoder is implemented. AMR-NB payload types `106`
    /// and `107` remain available to the coordinator-only media path when
    /// `amr-nb` is enabled; they are not supported by the core-facing
    /// `SipMediaStream` and are not an end-to-end codec claim for this API.
    ///
    /// Default: `vec![0, 8, 101]`.
    pub offered_codecs: Vec<u8>,

    /// G.729 Annex B VAD/DTX/CNG SDP preference for payload type 18.
    ///
    /// When PT 18 is present in [`Config::offered_codecs`] and the `g729`
    /// feature is enabled, outgoing offers carry `a=fmtp:18 annexb=yes` when
    /// this is `true` and `a=fmtp:18 annexb=no` when this is `false`. Answers
    /// disable Annex B if either side advertises `annexb=no`.
    ///
    /// Default: `true` (G.729A speech plus Annex B).
    pub g729_annex_b: bool,

    /// Capacity for the legacy incoming-call compatibility channel.
    ///
    /// Modern [`CallbackPeer`](crate::api::callback_peer::CallbackPeer) and
    /// [`StreamPeer`](crate::api::stream_peer::StreamPeer) consumers receive
    /// incoming calls through the app event publisher. The compatibility
    /// receiver exposed by [`UnifiedCoordinator::get_incoming_call`] is still
    /// kept for lower-level callers, so the buffer must be large enough for
    /// bursts without becoming a hidden backpressure point in the dialog event
    /// handler. Default: `1000`.
    pub incoming_call_channel_capacity: usize,

    /// Capacity for the internal state-machine event channel.
    ///
    /// State transitions publish lightweight internal events that the session
    /// event handler consumes and maps onto public API events where needed.
    /// This buffer must absorb short bursts so SIP request processing does not
    /// block behind event fan-out during load tests. Default: `1000`.
    pub state_event_channel_capacity: usize,

    /// Capacity for SIP transport event channels.
    ///
    /// This controls the per-transport receive queue (UDP/TCP/WS) and the
    /// combined transport-manager queue feeding the transaction layer. It is
    /// intentionally larger than the app-facing queues because one call setup
    /// produces multiple SIP messages and retransmission bursts can otherwise
    /// backpressure the UDP receive loop. Default: `10000`.
    pub sip_transport_channel_capacity: usize,

    /// Optional SIP transport-manager forwarding worker count.
    ///
    /// `None` preserves the single per-transport event bridge. Values above
    /// `1` enable keyed sharding between transport receive/parse and
    /// transaction-manager ingress.
    pub sip_transport_dispatch_workers: Option<usize>,

    /// Optional SIP transport-manager forwarding queue capacity.
    ///
    /// `None` uses [`Config::sip_transport_channel_capacity`]. When dispatch
    /// workers are enabled, this capacity is divided across workers.
    pub sip_transport_dispatch_queue_capacity: Option<usize>,

    /// Optional SIP UDP receive socket buffer size (`SO_RCVBUF`) in bytes.
    ///
    /// `None` preserves the OS default, which is appropriate for clients and
    /// small servers. High-CPS server profiles should set this alongside the
    /// transport channel capacity so kernel UDP bursts do not overflow before
    /// the async receive loop can drain them.
    pub sip_udp_recv_buffer_size: Option<usize>,

    /// Optional SIP UDP send socket buffer size (`SO_SNDBUF`) in bytes.
    ///
    /// `None` preserves the OS default. Server deployments with large reply
    /// bursts can set this to match the receive-side sizing policy.
    pub sip_udp_send_buffer_size: Option<usize>,

    /// Optional UDP parse worker count for the SIP UDP receive path.
    ///
    /// `None` keeps the transport default. High-CPS UDP servers can set this
    /// when parsing/dispatch work behind the socket receive loop needs more
    /// parallelism.
    pub sip_udp_parse_workers: Option<usize>,

    /// Optional per-worker UDP parse queue capacity.
    ///
    /// `None` uses the SIP transport channel capacity. When set, this bounds
    /// how many datagrams each UDP parse worker may buffer before overload is
    /// counted and dropped explicitly.
    pub sip_udp_parse_queue_capacity: Option<usize>,

    /// Optional UDP parse worker dispatch strategy.
    ///
    /// `None` preserves the transport default (`SourceHash`). High-CPS perf
    /// tests can opt into `RoundRobin` when the traffic generator sends all
    /// calls from a single source socket and source hashing cannot fan out.
    pub sip_udp_parse_dispatch: Option<rvoip_sip_transport::UdpParseDispatch>,

    /// Capacity for the transaction-manager event channel consumed by dialog
    /// core.
    ///
    /// A small transaction event queue can block transaction processing while
    /// dialog/session cleanup catches up. Default: `10000`.
    pub transaction_event_channel_capacity: usize,

    /// Optional transaction-manager ingress worker count.
    ///
    /// `None` preserves the single receive/handle loop used by clients and
    /// ordinary endpoints. High-CPS servers can set this above `1` to fan out
    /// transaction handling by a stable call/transaction key while preserving
    /// per-call request ordering.
    pub sip_transaction_dispatch_workers: Option<usize>,

    /// Optional transaction-manager ingress queue capacity.
    ///
    /// `None` uses [`Config::transaction_event_channel_capacity`]. When
    /// dispatch workers are enabled, this capacity is divided across workers.
    pub sip_transaction_dispatch_queue_capacity: Option<usize>,

    /// Optional per-transaction command channel capacity.
    ///
    /// Each SIP transaction owns a private command queue for timer and
    /// state-machine messages. This is not a global call burst queue; raising it
    /// increases per-transaction memory. `None` uses
    /// [`Config::DEFAULT_SIP_TRANSACTION_COMMAND_CHANNEL_CAPACITY`]. High-CPS
    /// tuned profiles may raise it when measured timer/state command pressure
    /// proves the default is too small.
    pub sip_transaction_command_channel_capacity: Option<usize>,

    /// Optional priority-lane burst limit for transaction ingress workers.
    ///
    /// This applies only when [`Config::sip_transaction_dispatch_workers`] is
    /// greater than `1`. The transaction dispatcher lets ACK and BYE requests
    /// jump ahead of older normal-lane work on their assigned worker, then
    /// gives one ready normal item a turn after this many consecutive priority
    /// items. `None` uses the transaction-layer default (`64`). Lower this
    /// when INVITE/CANCEL/response work must make progress during teardown
    /// storms; raise it when ACK/BYE latency is the dominant failure mode and
    /// normal-lane delay is acceptable.
    pub sip_transaction_dispatch_priority_burst_max: Option<usize>,

    /// Optional cached INVITE `2xx` retransmission maintenance budget.
    ///
    /// The transaction manager keeps a short-lived cache of successful INVITE
    /// responses so duplicate INVITEs can be answered without rebuilding the
    /// SIP response. This limit controls how many cached `2xx` responses the
    /// proactive maintenance task may retransmit per 100 ms tick. `None` uses
    /// the transaction-layer default (`2048`). Lower this to pace retransmit
    /// storms when UDP send pressure starves teardown work; raise it when the
    /// host send path has headroom and UAC timeout/dead-call volume is driven
    /// by uncleared INVITE `2xx` loss bursts.
    pub sip_invite_2xx_retransmit_max_due_per_tick: Option<usize>,

    /// Optional rvoip-sip-dialog transaction-event dispatch worker count.
    ///
    /// `None` preserves the single dialog event processor. High-CPS servers can
    /// set this above `1` to fan out transaction events by stable call key while
    /// preserving per-call dialog ordering.
    pub sip_dialog_dispatch_workers: Option<usize>,

    /// Optional rvoip-sip-dialog transaction-event dispatch queue capacity.
    ///
    /// `None` uses the dialog max-dialog capacity hint. When dispatch workers
    /// are enabled, this capacity is divided across workers.
    pub sip_dialog_dispatch_queue_capacity: Option<usize>,

    /// Capacity for the infra-common global cross-crate event bus used inside
    /// this coordinator.
    ///
    /// ACK, BYE, media, and app-session events all cross this bus before they
    /// reach their local consumers. The default is intentionally modest so
    /// ordinary clients and PBX apps do not retain a large app-event ring.
    /// High-CPS server profiles should size it with the other signaling queues
    /// so the event bridge does not drop cleanup-driving events.
    /// Default: [`Config::DEFAULT_APP_EVENT_CHANNEL_CAPACITY`].
    pub global_event_channel_capacity: usize,

    /// Number of async workers used to publish app-level session events onto
    /// the global infra-common event bus.
    ///
    /// Internal per-call waits use the lifecycle index directly, but public
    /// event subscribers still receive events through the global bus. This
    /// worker pool avoids spawning one task per non-terminal event under
    /// server load. Default: logical CPU count capped at 16.
    pub session_event_dispatcher_workers: usize,

    /// Per-worker queue capacity for app-level session event publication.
    ///
    /// This bounded queue sits in front of the global event coordinator for
    /// every app event. Terminal publication awaits both queue admission and
    /// the worker's delivery acknowledgement, so exact session cleanup begins
    /// only after the terminal event's ordered publication attempt completes.
    /// Default: [`Config::DEFAULT_APP_EVENT_CHANNEL_CAPACITY`].
    pub session_event_dispatcher_channel_capacity: usize,

    /// Expected server-side active call capacity for hot lookup indexes.
    ///
    /// `None` keeps client/small-endpoint behavior lazy and uses existing
    /// channel-derived defaults. Server/high-CPS profiles should set this to
    /// the expected active-call burst size so dialog, transaction, session,
    /// lifecycle, and media indexes can reserve capacity up front without
    /// tying that memory reservation to the larger event-queue capacities.
    pub server_call_capacity: Option<usize>,

    /// Concurrent calls the `SipAdapter` event handoff is sized for.
    ///
    /// While an inbound call is answered and awaits its ACK, the adapter
    /// reserves one event slot for its `Connected` handoff; a call that
    /// finds no free slot is rejected with `503` before it is answered.
    /// `None` keeps the default queue of 256 events and 4096 pending inbound
    /// observations. When set, the queue holds two events per call and the
    /// pending observations one per call, never fewer than those defaults.
    /// Servers that answer more than about 128 calls at once should set this
    /// to their expected concurrent call count. Valid values are 1 to
    /// [`Config::MAX_SIP_ADAPTER_CALL_CAPACITY`].
    pub sip_adapter_call_capacity: Option<usize>,

    /// Bounds on the SIP session cleanup the `SipAdapter` owns. See
    /// [`SessionCleanupConfig`]; every bound is on by default.
    pub session_cleanup: SessionCleanupConfig,

    /// Maximum active, quarantined, and retired SIP lifecycle records retained
    /// by the session authority.
    ///
    /// This is distinct from [`Config::server_call_capacity`], which limits
    /// simultaneous active lifetimes. A short-call, high-CPS server can retire
    /// many identifiers during the 64-second SIP anti-reuse horizon even when
    /// its active concurrency remains modest. Set this to at least the active
    /// capacity plus the expected call-arrival rate multiplied by that horizon,
    /// with suitable burst headroom. It requires `server_call_capacity` and
    /// must be greater than or equal to it. `None` preserves the library's
    /// conservative default retained-capacity calculation.
    pub server_retained_lifecycle_capacity: Option<usize>,

    /// Server-side admission limit for concurrently retained SIP call sessions.
    ///
    /// This is an enforcement knob, not a preallocation hint. When set and the
    /// session store is already at or above this limit, new inbound INVITEs are
    /// rejected by the library with a SIP overload response instead of being
    /// accepted into unbounded work. Server performance recipes should size
    /// this high enough for the expected CPS multiplied by call lifetime.
    /// `None` preserves endpoint/client behavior with no library admission cap.
    pub server_call_admission_limit: Option<usize>,

    /// Soft threshold for server-side admission pacing.
    ///
    /// When set and the active retained session count is at or above this
    /// value but below [`Config::server_call_admission_limit`], inbound INVITE
    /// processing is delayed by
    /// [`Config::server_call_admission_pacing_delay_ms`]. This gives active
    /// calls a chance to drain before the hard overload policy starts
    /// rejecting. `None` disables soft pacing.
    pub server_call_admission_soft_limit: Option<usize>,

    /// Delay applied when the server admission soft threshold is reached.
    ///
    /// Applies only when [`Config::server_call_admission_soft_limit`] is set.
    /// Values below `1` are rejected when set.
    pub server_call_admission_pacing_delay_ms: Option<u64>,

    /// `Retry-After` value in seconds for Config-owned server overload
    /// rejections.
    ///
    /// Applies only when [`Config::server_call_admission_limit`] is set and an
    /// inbound INVITE arrives while the server is at capacity. `Some(n)` adds
    /// `Retry-After: n` to the default `503 Service Unavailable` response;
    /// `None` omits the header. Default is `Some(1)`.
    pub server_overload_retry_after_secs: Option<u32>,

    /// Stateless admission for new inbound INVITEs in the SIP transaction
    /// layer.
    ///
    /// While the mode is not
    /// [`AdmissionMode::Off`](rvoip_sip_dialog::transaction::AdmissionMode::Off),
    /// a new dialog-forming INVITE that the gate rejects is answered with a
    /// stateless `503 Service Unavailable` before any transaction, dialog,
    /// session or media state exists, and the ACK for that 503 is absorbed.
    /// Over TLS the gate runs on the connection reader, unless
    /// [`Config::sip_tls_flow`] carries an ingress hook of its own; over UDP
    /// and TCP it runs on the transaction dispatch path. The level and rate
    /// limit can be changed at run time through
    /// [`UnifiedCoordinator::new_call_admission`].
    ///
    /// Default: `Off` with no rate limit, so applications that do not opt in
    /// never see these 503s.
    pub sip_new_call_admission: rvoip_sip_dialog::transaction::NewCallAdmissionConfig,

    /// Answer new inbound INVITEs at [`Config::server_call_admission_limit`]
    /// with a stateless 503 in the transaction layer.
    ///
    /// When `true` and the admission limit is set, a new INVITE that arrives
    /// while the session store is at the limit is refused before any
    /// transaction, dialog or session state exists, with `Retry-After` from
    /// [`Config::server_overload_retry_after_secs`] (1 s when that is
    /// `None`). Rejecting there costs far less than admitting. The session
    /// layer's own check, with its soft-limit pacing, stays authoritative
    /// below the limit, and in-dialog requests are never affected.
    /// Default: `false`.
    pub server_call_admission_early_reject: bool,
    /// Decide server call admission without the admission mutex.
    ///
    /// Applies only when [`Config::server_call_admission_limit`] is set. By
    /// default every inbound INVITE takes one mutex to read the current
    /// session count, apply the overload hysteresis and reserve a pending
    /// slot, so concurrent INVITEs on different dialog workers queue on it.
    /// When `true`, the slot is reserved first with one atomic add and
    /// returned when the attempt does not admit. The hard limit still holds
    /// and sequential decisions are identical, but when concurrent INVITEs
    /// race exactly at the hard limit one of them may be rejected with `503`
    /// where the serialized path would have admitted it. It never admits
    /// more. Default `false`.
    pub server_call_admission_lock_free: bool,

    /// Record per-transition history for inbound (UAS) sessions.
    ///
    /// The history is a diagnostic ring that only shows in a session's
    /// `Debug` output; outbound sessions never record it. Keeping it copies
    /// the ring on every state transition and commits an extra session-store
    /// revision for every rejected internal event. `false` creates inbound
    /// sessions without history, as outbound ones are. Default `true`.
    pub inbound_session_history: bool,

    /// Process each inbound initial INVITE (`IncomingCall`) on the SIP dialog
    /// worker that delivered it instead of a session event shard.
    ///
    /// The dialog worker waits for the shard to finish an initial INVITE
    /// before it continues, so the hand-off costs a queue round trip and a
    /// task wakeup without adding parallelism. When `true` the INVITE is
    /// processed in place with the same result. What changes is placement:
    /// the work runs inside the dialog worker's task (sharing its stack and
    /// its cancellation) and is not bounded by the shard queue capacity.
    /// Every other dialog event still goes through the shards. Default
    /// `false`.
    pub session_inline_incoming_call_dispatch: bool,

    /// Enable SIP UDP transport and duplicate-recovery diagnostics.
    ///
    /// This is a Config-owned replacement for benchmark-only diagnostic env
    /// toggles. It enables UDP receive/send counters and SIP duplicate
    /// INVITE/BYE cache counters for this process.
    pub sip_udp_diagnostics: bool,

    /// Enable high-cardinality transaction timing diagnostics.
    ///
    /// This records per-message transaction dispatch, handler, transaction
    /// creation, existing-transaction dispatch, and event-send histograms. It
    /// is intentionally separate from [`Config::sip_udp_diagnostics`] because
    /// it adds hot-path timestamp and atomic work under high CPS.
    pub sip_transaction_timing_diagnostics: bool,

    /// Enable high-cardinality dialog timing diagnostics.
    ///
    /// This records transaction-event-to-dialog queueing, dialog handler,
    /// dialog lookup, and dialog-to-session publish histograms. It is separate
    /// from transaction timing so 20k CPS tests can isolate the current hot
    /// layer.
    pub sip_dialog_timing_diagnostics: bool,

    /// Enable media setup/teardown timing diagnostics.
    ///
    /// This records media start/stop, RTP port allocation, RTP session
    /// creation, event subscription, and handler-spawn timing.
    pub media_setup_diagnostics: bool,

    /// Enable cleanup-stage timing diagnostics.
    ///
    /// This records cleanup and high-rate call-progress subpath counters used
    /// by the perf listener and high-CPS investigations.
    pub cleanup_diagnostics: bool,

    /// Enable per-operation cleanup diagnostic event logs.
    ///
    /// This is intentionally separate from [`Config::cleanup_diagnostics`]
    /// because it emits one log line per measured operation and is much more
    /// expensive under load.
    pub cleanup_diagnostic_events: bool,

    /// Maximum allowed RSS growth in MB/hour for perf soak release gates.
    ///
    /// This is compiled only with the `perf-tests` feature because it is a
    /// benchmark/release-gate control, not a production runtime memory limit.
    /// `None` uses [`Config::DEFAULT_PERF_MAX_RSS_GROWTH_MB_PER_HR`].
    #[cfg(feature = "perf-tests")]
    pub perf_max_rss_growth_mb_per_hr: Option<f64>,

    /// Enable SRTP negotiation diagnostic log lines.
    pub srtp_diagnostics: bool,

    /// Enable RTP packet diagnostic log lines.
    pub rtp_diagnostics: bool,

    /// Enable SDP media diagnostic log lines.
    pub media_sdp_diagnostics: bool,

    /// SIP_API_DESIGN_2 §7.4 — application-supplied headers stamped
    /// on every outbound message the state machine emits
    /// **automatically** (session-timer auto-BYE, dialog-terminated-
    /// during-INVITE auto-CANCEL, REFER-completion auto-NOTIFY).
    ///
    /// Stack-managed names (`Call-ID`, `CSeq`, `Via`, `Max-Forwards`,
    /// `Content-Length`, `Record-Route`) are rejected at
    /// [`Config::validate`] time. Method-shaped names that have a
    /// dedicated builder setter (e.g. `Authorization`) are accepted
    /// here — auto-emit messages have no per-call builder to route
    /// through.
    ///
    /// Applies to auto-emitted messages only; application-initiated
    /// builders inherit `Config` defaults through the §6.1 merge
    /// table, not through this field. The §7.4 precedence rule is:
    /// the state machine's auto-emit handler checks
    /// `pending_<method>_options` stash first; if populated those
    /// win and `auto_emit_extra_headers` is **not** appended.
    pub auto_emit_extra_headers: Vec<rvoip_sip_core::types::TypedHeader>,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Config")
            .field("sip_port", &self.sip_port)
            .field("media_port_start", &self.media_port_start)
            .field("media_port_end", &self.media_port_end)
            .field("media_port_capacity", &self.media_port_capacity)
            .field("use_100rel", &self.use_100rel)
            .field("auto_180_ringing", &self.auto_180_ringing)
            .field("auto_100_trying", &self.auto_100_trying)
            .field(
                "fast_auto_accept_incoming_calls",
                &self.fast_auto_accept_incoming_calls,
            )
            .field(
                "auto_accept_unanswered_refer",
                &self.auto_accept_unanswered_refer,
            )
            .field(
                "setup_teardown_timeout_secs",
                &self.setup_teardown_timeout_secs,
            )
            .field("session_timer_secs", &self.session_timer_secs)
            .field("session_timer_min_se", &self.session_timer_min_se)
            .field("dialog_peers", &self.dialog_peers)
            .field("credentials_configured", &self.credentials.is_some())
            .field("auth_configured", &self.auth.is_some())
            .field("pai_configured", &self.pai_uri.is_some())
            .field("sip_trace_enabled", &self.sip_trace.enabled)
            .field("sip_trace_capacity", &self.sip_trace.capacity)
            .field(
                "sip_trace_sensitive_redaction",
                &self.sip_trace.redact_sensitive_headers,
            )
            .field("sip_trace_include_body", &self.sip_trace.include_body)
            .field(
                "trace_redaction_configured",
                &self.trace_redaction.is_some(),
            )
            .field(
                "outbound_proxy_configured",
                &self.outbound_proxy_uri.is_some(),
            )
            .field("sip_outbound_enabled", &self.sip_outbound_enabled)
            .field("sip_instance_configured", &self.sip_instance.is_some())
            .field("websocket_outbound", &self.websocket_outbound)
            .field(
                "options_keepalive_target_count",
                &self.options_keepalive_targets.len(),
            )
            .field(
                "options_keepalive_interval_secs",
                &self.options_keepalive_interval_secs,
            )
            .field("sip_tls_mode", &self.sip_tls_mode)
            .field("sip_contact_mode", &self.sip_contact_mode)
            .field(
                "sip_tls_proxy_flow_policy_count",
                &self.sip_tls_proxy_flow_policies.len(),
            )
            .field(
                "sip_retain_outbound_tls_flow",
                &self.sip_retain_outbound_tls_flow,
            )
            .field("sip_subscription_policy", &self.sip_subscription_policy)
            .field("uas_capabilities", &self.uas_capabilities)
            .field("inbound_options", &self.inbound_options)
            .field("tls_bind_configured", &self.tls_bind_addr.is_some())
            .field(
                "tls_advertised_configured",
                &self.tls_advertised_addr.is_some(),
            )
            .field("contact_uri_configured", &self.contact_uri.is_some())
            .field("tls_cert_configured", &self.tls_cert_path.is_some())
            .field("tls_key_configured", &self.tls_key_path.is_some())
            .field(
                "tls_client_cert_configured",
                &self.tls_client_cert_path.is_some(),
            )
            .field(
                "tls_client_key_configured",
                &self.tls_client_key_path.is_some(),
            )
            .field("tls_extra_ca_configured", &self.tls_extra_ca_path.is_some())
            .field(
                "tls_server_client_auth_mode",
                &self.tls_server_client_auth.mode,
            )
            .field("sip_tls_flow", &self.sip_tls_flow)
            .field("sip_tcp_flow", &self.sip_tcp_flow)
            .field("offer_srtp", &self.offer_srtp)
            .field("offer_rtcp_mux", &self.offer_rtcp_mux)
            .field("rtcp_mux_required", &self.rtcp_mux_required)
            .field("rtcp_non_mux", &self.rtcp_non_mux)
            .field("srtp_keying", &self.srtp_keying)
            .field("dtls_setup_role", &self.dtls_setup_role)
            .field("dtls_actpass_answer_role", &self.dtls_actpass_answer_role)
            .field("ice", &self.ice)
            .field(
                "ice_max_peer_reflexive_candidates",
                &self.ice_max_peer_reflexive_candidates,
            )
            .field("srtp_required", &self.srtp_required)
            .field("amr_dtx", &self.amr_dtx)
            .field("amr_auto_cmr", &self.amr_auto_cmr)
            .field("amr_mode_set", &self.amr_mode_set)
            .field("srtp_suite_count", &self.srtp_offered_suites.len())
            .field(
                "media_public_address_configured",
                &self.media_public_addr.is_some(),
            )
            .field("media_mode", &self.media_mode)
            .field("rtcp_mux_required", &self.rtcp_mux_required)
            .field("media_quality_interval", &self.media_quality_interval)
            .field("audio_send_timeout", &self.audio_send_timeout)
            .field("media_session_capacity", &self.media_session_capacity)
            .field("rtp_tap_provider", &self.rtp_tap_provider.is_some())
            .field("stun_configured", &self.stun_server.is_some())
            .field("offered_codec_count", &self.offered_codecs.len())
            .field(
                "incoming_call_channel_capacity",
                &self.incoming_call_channel_capacity,
            )
            .field(
                "state_event_channel_capacity",
                &self.state_event_channel_capacity,
            )
            .field(
                "sip_transport_channel_capacity",
                &self.sip_transport_channel_capacity,
            )
            .field(
                "transaction_event_channel_capacity",
                &self.transaction_event_channel_capacity,
            )
            .field(
                "global_event_channel_capacity",
                &self.global_event_channel_capacity,
            )
            .field("server_call_capacity", &self.server_call_capacity)
            .field("sip_adapter_call_capacity", &self.sip_adapter_call_capacity)
            .field("session_cleanup", &self.session_cleanup)
            .field(
                "server_retained_lifecycle_capacity",
                &self.server_retained_lifecycle_capacity,
            )
            .field(
                "server_call_admission_limit",
                &self.server_call_admission_limit,
            )
            .field("media_runtime", &self.media_runtime)
            .field("sip_new_call_admission", &self.sip_new_call_admission)
            .field(
                "server_call_admission_early_reject",
                &self.server_call_admission_early_reject,
            )
            .field("media_executor", &self.media_executor)
            .field(
                "server_call_admission_lock_free",
                &self.server_call_admission_lock_free,
            )
            .field("inbound_session_history", &self.inbound_session_history)
            .field(
                "session_inline_incoming_call_dispatch",
                &self.session_inline_incoming_call_dispatch,
            )
            .field("sip_udp_diagnostics", &self.sip_udp_diagnostics)
            .field(
                "sip_transaction_timing_diagnostics",
                &self.sip_transaction_timing_diagnostics,
            )
            .field(
                "sip_dialog_timing_diagnostics",
                &self.sip_dialog_timing_diagnostics,
            )
            .field("media_setup_diagnostics", &self.media_setup_diagnostics)
            .field("cleanup_diagnostics", &self.cleanup_diagnostics)
            .field(
                "auto_emit_extra_header_count",
                &self.auto_emit_extra_headers.len(),
            )
            .finish_non_exhaustive()
    }
}

/// The `sip:<name>@<hostport>` address of record for a local endpoint.
///
/// `SocketAddr` displays the RFC 3261 §25.1 `hostport`, so an IPv6 address
/// is written as an `IPv6reference` (`sip:alice@[::1]:5060`, RFC 5118 §4.1)
/// rather than as bare colons that would read as a port.
pub(crate) fn local_sip_uri(name: &str, ip: IpAddr, port: u16) -> String {
    format!("sip:{}@{}", name, SocketAddr::new(ip, port))
}

/// How a coordinator answers inbound OPTIONS requests.
#[derive(Clone, Debug, Default)]
pub(crate) enum InboundOptionsAnswer {
    /// Always `200 OK`.
    #[default]
    Ready,
    /// The application's policy.
    Policy(OptionsPolicy),
    /// `503` with `Retry-After` once the coordinator or its SIP adapter has
    /// started to drain or shut down.
    UnavailableWhileDraining { retry_after: Duration },
}

impl InboundOptionsAnswer {
    /// The dialog-layer policy, reading `draining` for the built-in rule.
    fn dialog_policy(&self, draining: &Arc<AtomicBool>) -> Option<OptionsPolicy> {
        match self {
            Self::Ready => None,
            Self::Policy(policy) => Some(policy.clone()),
            Self::UnavailableWhileDraining { retry_after } => {
                let draining = Arc::clone(draining);
                let retry_after = *retry_after;
                Some(OptionsPolicy::new(move |_, _| {
                    if draining.load(Ordering::Acquire) {
                        OptionsReadiness::unavailable(retry_after)
                    } else {
                        OptionsReadiness::Ready
                    }
                }))
            }
        }
    }
}

impl Config {
    /// Default RTP media port range start.
    pub const DEFAULT_MEDIA_PORT_START: u16 = DEFAULT_RTP_PORT_RANGE_START;

    /// Default RTP media port range end.
    pub const DEFAULT_MEDIA_PORT_END: u16 = DEFAULT_RTP_PORT_RANGE_END;

    /// Default RSS growth threshold for perf soak release gates.
    pub const DEFAULT_PERF_MAX_RSS_GROWTH_MB_PER_HR: f64 = 10.0;

    /// Default app-facing event buffer capacity.
    ///
    /// This is intentionally smaller than the lower-level SIP transport and
    /// transaction defaults so ordinary client/server apps do not reserve a
    /// large broadcast ring unless they opt into a high-CPS profile.
    pub const DEFAULT_APP_EVENT_CHANNEL_CAPACITY: usize = 256;

    /// Largest accepted [`Config::sip_adapter_call_capacity`].
    pub const MAX_SIP_ADAPTER_CALL_CAPACITY: usize = 131_072;

    /// Default per-transaction command channel capacity.
    pub const DEFAULT_SIP_TRANSACTION_COMMAND_CHANNEL_CAPACITY: usize =
        rvoip_sip_dialog::transaction::DEFAULT_TRANSACTION_COMMAND_CHANNEL_CAPACITY;

    /// Default watchdog timeout for setup/teardown states that are waiting on
    /// dialog-core terminal events.
    pub const DEFAULT_SETUP_TEARDOWN_TIMEOUT_SECS: u64 = 120;

    /// Default interval between [`Config::options_keepalive_targets`] pings.
    pub const DEFAULT_OPTIONS_KEEPALIVE_INTERVAL_SECS: u64 = 60;

    /// RFC 4028 `Session-Expires` the deployment profiles advertise: 30
    /// minutes, the value most carriers and SBCs use.
    pub const PROFILE_SESSION_TIMER_SECS: u32 = 1800;

    /// RFC 4028 `Min-SE` the deployment profiles accept: the RFC's 90-second
    /// floor, so a peer may negotiate any interval it is allowed to.
    pub const PROFILE_SESSION_TIMER_MIN_SE: u32 = 90;

    /// Explicitly allow verbatim SIP trace headers and any included bodies for
    /// controlled development/operator diagnostics.
    ///
    /// This disables both the pluggable default policy and the built-in
    /// sensitive-header/body-key redaction. It can expose credentials, PII,
    /// application context, and SDP key material. Do not use it in production.
    pub fn trace_passthrough_for_development(mut self) -> Self {
        self.trace_redaction = Some(std::sync::Arc::new(
            crate::api::trace_redactor::PassthroughRedactor,
        ));
        self.sip_trace = self.sip_trace.verbatim_for_development();
        self
    }

    /// Create a config for local development/testing on 127.0.0.1.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip::Config;
    /// let config = Config::local("alice", 5060);
    /// assert_eq!(config.local_uri, "sip:alice@127.0.0.1:5060");
    /// ```
    pub fn local(name: &str, port: u16) -> Self {
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        Self {
            local_ip: ip,
            sip_port: port,
            media_port_start: Self::DEFAULT_MEDIA_PORT_START,
            media_port_end: Self::DEFAULT_MEDIA_PORT_END,
            media_port_capacity: None,
            // Off by default: forwarding frames exactly as they arrive is
            // what every release before this did, and a caller opting into
            // smoothing should say so.
            playout: None,
            ice: crate::adapters::ice_adapter::SipIcePolicy::Disabled,
            ice_max_peer_reflexive_candidates:
                rvoip_ice_core::DEFAULT_MAX_PEER_REFLEXIVE_CANDIDATES,
            bind_addr: SocketAddr::new(ip, port),
            sip_advertised_addr: None,
            state_table_path: None,
            local_uri: local_sip_uri(name, ip, port),
            use_100rel: RelUsage::default(),
            auto_180_ringing: true,
            auto_100_trying: true,
            fast_auto_accept_incoming_calls: false,
            auto_accept_unanswered_refer: false,
            setup_teardown_timeout_secs: Self::DEFAULT_SETUP_TEARDOWN_TIMEOUT_SECS,
            active_call_no_media_timeout_secs: 0,
            active_call_media_idle_timeout_secs: 0,
            active_call_rtcp_counts_as_media: false,
            session_timer_secs: None,
            session_timer_min_se: 90,
            #[cfg(feature = "test-hooks")]
            session_timer_allow_short_intervals_for_testing: false,
            #[cfg(feature = "test-hooks")]
            dtls_present_unadvertised_rtp_certificate_for_testing: false,
            dialog_peers: None,
            credentials: None,
            auth: None,
            pai_uri: None,
            sip_trace: crate::api::events::SipTraceConfig::default(),
            trace_redaction: Some(crate::api::trace_redactor::default_trace_redactor()),
            outbound_proxy_uri: None,
            sip_outbound_enabled: false,
            sip_instance: None,
            outbound_keepalive_interval_secs: 25,
            websocket_outbound: None,
            options_keepalive_targets: Vec::new(),
            options_keepalive_interval_secs: Self::DEFAULT_OPTIONS_KEEPALIVE_INTERVAL_SECS,
            registration_auto_refresh: true,
            registration_refresh_jitter_percent: 5,
            unregister_on_shutdown_timeout_secs: 3,
            sip_tls_mode: SipTlsMode::Disabled,
            sip_contact_mode: SipContactMode::ReachableContact,
            sip_allow_tls_contact_on_sips: false,
            sip_tls_proxy_flow_policies: Vec::new(),
            sip_retain_outbound_tls_flow: false,
            sip_subscription_policy: SubscriptionPolicy::default(),
            uas_capabilities: UasCapabilities::default(),
            inbound_options: InboundOptionsAnswer::default(),
            tls_bind_addr: None,
            tls_advertised_addr: None,
            contact_uri: None,
            tls_cert_path: None,
            tls_key_path: None,
            tls_client_cert_path: None,
            tls_client_key_path: None,
            tls_extra_ca_path: None,
            tls_server_client_auth:
                rvoip_sip_transport::transport::tls::TlsServerClientAuthConfig::default(),
            sip_tls_flow: rvoip_sip_transport::TlsFlowConfig::default(),
            sip_tcp_flow: rvoip_sip_transport::TcpFlowConfig::default(),
            #[cfg(feature = "sip-policy")]
            sip_ingress_policy: None,
            #[cfg(feature = "dev-insecure-tls")]
            tls_insecure_skip_verify: false,
            offer_srtp: false,
            offer_rtcp_mux: true,
            rtcp_mux_required: false,
            media_quality_interval: None,
            audio_send_timeout: Self::DEFAULT_AUDIO_SEND_TIMEOUT,
            rtcp_non_mux: false,
            rtcp_xr_voip_metrics: false,
            rtcp_reduced_minimum_interval: false,
            srtp_keying: SrtpKeyingMode::Sdes,
            dtls_setup_role: DtlsSetupRole::Actpass,
            dtls_actpass_answer_role: DtlsActpassAnswerRole::Active,
            srtp_required: false,
            amr_dtx: false,
            amr_auto_cmr: false,
            amr_mode_set: None,
            srtp_offered_suites: SrtpSuitePolicy::Default.suites(),
            media_public_addr: None,
            media_mode: MediaMode::Enabled,
            media_session_capacity: None,
            rtp_session_buffer_config: RtpSessionBufferConfig::default(),
            rtp_transport_buffer_config: RtpTransportBufferConfig::default(),
            rtp_tap_provider: None,
            media_session_controller_config: MediaSessionControllerConfig::default(),
            media_runtime: None,
            media_executor: None,
            stun_server: None,
            comfort_noise_enabled: false,
            strict_codec_matching: true,
            offered_codecs: vec![0, 8, 101],
            g729_annex_b: true,
            incoming_call_channel_capacity: 1000,
            state_event_channel_capacity: 1000,
            sip_transport_channel_capacity: 10_000,
            sip_transport_dispatch_workers: None,
            sip_transport_dispatch_queue_capacity: None,
            sip_udp_recv_buffer_size: None,
            sip_udp_send_buffer_size: None,
            sip_udp_parse_workers: None,
            sip_udp_parse_queue_capacity: None,
            sip_udp_parse_dispatch: None,
            transaction_event_channel_capacity: 10_000,
            sip_transaction_dispatch_workers: None,
            sip_transaction_dispatch_queue_capacity: None,
            sip_transaction_command_channel_capacity: None,
            sip_transaction_dispatch_priority_burst_max: None,
            sip_invite_2xx_retransmit_max_due_per_tick: None,
            sip_dialog_dispatch_workers: None,
            sip_dialog_dispatch_queue_capacity: None,
            global_event_channel_capacity: Self::DEFAULT_APP_EVENT_CHANNEL_CAPACITY,
            session_event_dispatcher_workers: default_session_event_dispatcher_workers(),
            session_event_dispatcher_channel_capacity: Self::DEFAULT_APP_EVENT_CHANNEL_CAPACITY,
            server_call_capacity: None,
            sip_adapter_call_capacity: None,
            session_cleanup: SessionCleanupConfig::default(),
            server_retained_lifecycle_capacity: None,
            server_call_admission_limit: None,
            server_call_admission_soft_limit: None,
            server_call_admission_pacing_delay_ms: None,
            server_overload_retry_after_secs: Some(1),
            sip_new_call_admission: rvoip_sip_dialog::transaction::NewCallAdmissionConfig::default(
            ),
            server_call_admission_early_reject: false,
            server_call_admission_lock_free: false,
            inbound_session_history: true,
            session_inline_incoming_call_dispatch: false,
            sip_udp_diagnostics: false,
            sip_transaction_timing_diagnostics: false,
            sip_dialog_timing_diagnostics: false,
            media_setup_diagnostics: false,
            cleanup_diagnostics: false,
            cleanup_diagnostic_events: false,
            #[cfg(feature = "perf-tests")]
            perf_max_rss_growth_mb_per_hr: None,
            srtp_diagnostics: false,
            rtp_diagnostics: false,
            media_sdp_diagnostics: false,
            auto_emit_extra_headers: Vec::new(),
        }
    }

    /// Create a config bound to a specific IP address (e.g. for LAN or production).
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip::Config;
    /// let config = Config::on("alice", "192.168.1.50".parse().unwrap(), 5060);
    /// assert_eq!(config.local_uri, "sip:alice@192.168.1.50:5060");
    /// ```
    pub fn on(name: &str, ip: IpAddr, port: u16) -> Self {
        Self {
            local_ip: ip,
            sip_port: port,
            media_port_start: Self::DEFAULT_MEDIA_PORT_START,
            media_port_end: Self::DEFAULT_MEDIA_PORT_END,
            media_port_capacity: None,
            // Off by default: forwarding frames exactly as they arrive is
            // what every release before this did, and a caller opting into
            // smoothing should say so.
            playout: None,
            ice: crate::adapters::ice_adapter::SipIcePolicy::Disabled,
            ice_max_peer_reflexive_candidates:
                rvoip_ice_core::DEFAULT_MAX_PEER_REFLEXIVE_CANDIDATES,
            bind_addr: SocketAddr::new(ip, port),
            sip_advertised_addr: None,
            state_table_path: None,
            local_uri: local_sip_uri(name, ip, port),
            use_100rel: RelUsage::default(),
            auto_180_ringing: true,
            auto_100_trying: true,
            fast_auto_accept_incoming_calls: false,
            auto_accept_unanswered_refer: false,
            setup_teardown_timeout_secs: Self::DEFAULT_SETUP_TEARDOWN_TIMEOUT_SECS,
            active_call_no_media_timeout_secs: 0,
            active_call_media_idle_timeout_secs: 0,
            active_call_rtcp_counts_as_media: false,
            session_timer_secs: None,
            session_timer_min_se: 90,
            #[cfg(feature = "test-hooks")]
            session_timer_allow_short_intervals_for_testing: false,
            #[cfg(feature = "test-hooks")]
            dtls_present_unadvertised_rtp_certificate_for_testing: false,
            dialog_peers: None,
            credentials: None,
            auth: None,
            pai_uri: None,
            sip_trace: crate::api::events::SipTraceConfig::default(),
            trace_redaction: Some(crate::api::trace_redactor::default_trace_redactor()),
            outbound_proxy_uri: None,
            sip_outbound_enabled: false,
            sip_instance: None,
            outbound_keepalive_interval_secs: 25,
            websocket_outbound: None,
            options_keepalive_targets: Vec::new(),
            options_keepalive_interval_secs: Self::DEFAULT_OPTIONS_KEEPALIVE_INTERVAL_SECS,
            registration_auto_refresh: true,
            registration_refresh_jitter_percent: 5,
            unregister_on_shutdown_timeout_secs: 3,
            sip_tls_mode: SipTlsMode::Disabled,
            sip_contact_mode: SipContactMode::ReachableContact,
            sip_allow_tls_contact_on_sips: false,
            sip_tls_proxy_flow_policies: Vec::new(),
            sip_retain_outbound_tls_flow: false,
            sip_subscription_policy: SubscriptionPolicy::default(),
            uas_capabilities: UasCapabilities::default(),
            inbound_options: InboundOptionsAnswer::default(),
            tls_bind_addr: None,
            tls_advertised_addr: None,
            contact_uri: None,
            tls_cert_path: None,
            tls_key_path: None,
            tls_client_cert_path: None,
            tls_client_key_path: None,
            tls_extra_ca_path: None,
            tls_server_client_auth:
                rvoip_sip_transport::transport::tls::TlsServerClientAuthConfig::default(),
            sip_tls_flow: rvoip_sip_transport::TlsFlowConfig::default(),
            sip_tcp_flow: rvoip_sip_transport::TcpFlowConfig::default(),
            #[cfg(feature = "sip-policy")]
            sip_ingress_policy: None,
            #[cfg(feature = "dev-insecure-tls")]
            tls_insecure_skip_verify: false,
            offer_srtp: false,
            offer_rtcp_mux: true,
            rtcp_mux_required: false,
            media_quality_interval: None,
            audio_send_timeout: Self::DEFAULT_AUDIO_SEND_TIMEOUT,
            rtcp_non_mux: false,
            rtcp_xr_voip_metrics: false,
            rtcp_reduced_minimum_interval: false,
            srtp_keying: SrtpKeyingMode::Sdes,
            dtls_setup_role: DtlsSetupRole::Actpass,
            dtls_actpass_answer_role: DtlsActpassAnswerRole::Active,
            srtp_required: false,
            amr_dtx: false,
            amr_auto_cmr: false,
            amr_mode_set: None,
            srtp_offered_suites: SrtpSuitePolicy::Default.suites(),
            media_public_addr: None,
            media_mode: MediaMode::Enabled,
            media_session_capacity: None,
            rtp_session_buffer_config: RtpSessionBufferConfig::default(),
            rtp_transport_buffer_config: RtpTransportBufferConfig::default(),
            rtp_tap_provider: None,
            media_session_controller_config: MediaSessionControllerConfig::default(),
            media_runtime: None,
            media_executor: None,
            stun_server: None,
            comfort_noise_enabled: false,
            strict_codec_matching: true,
            offered_codecs: vec![0, 8, 101],
            g729_annex_b: true,
            incoming_call_channel_capacity: 1000,
            state_event_channel_capacity: 1000,
            sip_transport_channel_capacity: 10_000,
            sip_transport_dispatch_workers: None,
            sip_transport_dispatch_queue_capacity: None,
            sip_udp_recv_buffer_size: None,
            sip_udp_send_buffer_size: None,
            sip_udp_parse_workers: None,
            sip_udp_parse_queue_capacity: None,
            sip_udp_parse_dispatch: None,
            transaction_event_channel_capacity: 10_000,
            sip_transaction_dispatch_workers: None,
            sip_transaction_dispatch_queue_capacity: None,
            sip_transaction_command_channel_capacity: None,
            sip_transaction_dispatch_priority_burst_max: None,
            sip_invite_2xx_retransmit_max_due_per_tick: None,
            sip_dialog_dispatch_workers: None,
            sip_dialog_dispatch_queue_capacity: None,
            global_event_channel_capacity: Self::DEFAULT_APP_EVENT_CHANNEL_CAPACITY,
            session_event_dispatcher_workers: default_session_event_dispatcher_workers(),
            session_event_dispatcher_channel_capacity: Self::DEFAULT_APP_EVENT_CHANNEL_CAPACITY,
            server_call_capacity: None,
            sip_adapter_call_capacity: None,
            session_cleanup: SessionCleanupConfig::default(),
            server_retained_lifecycle_capacity: None,
            server_call_admission_limit: None,
            server_call_admission_soft_limit: None,
            server_call_admission_pacing_delay_ms: None,
            server_overload_retry_after_secs: Some(1),
            sip_new_call_admission: rvoip_sip_dialog::transaction::NewCallAdmissionConfig::default(
            ),
            server_call_admission_early_reject: false,
            server_call_admission_lock_free: false,
            inbound_session_history: true,
            session_inline_incoming_call_dispatch: false,
            sip_udp_diagnostics: false,
            sip_transaction_timing_diagnostics: false,
            sip_dialog_timing_diagnostics: false,
            media_setup_diagnostics: false,
            cleanup_diagnostics: false,
            cleanup_diagnostic_events: false,
            #[cfg(feature = "perf-tests")]
            perf_max_rss_growth_mb_per_hr: None,
            srtp_diagnostics: false,
            rtp_diagnostics: false,
            media_sdp_diagnostics: false,
            auto_emit_extra_headers: Vec::new(),
        }
    }

    /// Alias of [`Config::local`] for examples and integration tests.
    ///
    /// Sets exactly what [`Config::local`] sets — loopback signaling and
    /// media, no TLS, no SRTP, no session timers, no playout buffer. The name
    /// exists so lab code reads as lab code; prefer [`Config::local`] in new
    /// code.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip::Config;
    /// let mut config = Config::local_lab("alice", 5060);
    /// assert_eq!(config.local_uri, "sip:alice@127.0.0.1:5060");
    /// config.session_timer_secs = Some(90); // every field stays overridable
    /// ```
    pub fn local_lab(name: &str, port: u16) -> Self {
        Self::local(name, port)
    }

    /// Deployment profile for an endpoint on the same LAN as its PBX
    /// (Asterisk, FreeSWITCH, 3CX and similar) where both sides reach each
    /// other directly.
    ///
    /// Use it when signaling and media stay on a switched network. For a
    /// PBX across the internet use [`Config::carrier_trunk_udp`] or
    /// [`Config::public_server`]; for TLS registration to Asterisk use
    /// [`Config::asterisk_tls_registered_flow`].
    ///
    /// Starts from [`Config::on`] and sets:
    ///
    /// | Field | Value |
    /// | --- | --- |
    /// | [`bind_addr`](Config::bind_addr) | `bind_addr` (may be `0.0.0.0`) |
    /// | [`sip_advertised_addr`](Config::sip_advertised_addr) | `Some(advertised_addr)` |
    /// | [`media_public_addr`](Config::media_public_addr) | `Some(advertised_addr.ip():0)` — the allocated RTP port is filled in per call |
    ///
    /// Left at the [`Config::on`] defaults on purpose: no playout buffer (a
    /// LAN has no jitter to smooth), no session timers, no TLS or SRTP,
    /// strict codec matching on, ICE off.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip::Config;
    /// let bind = "0.0.0.0:5060".parse().unwrap();
    /// let advertised = "192.168.1.50:5060".parse().unwrap();
    /// let mut config = Config::lan_pbx("alice", bind, advertised);
    /// assert_eq!(config.sip_advertised_addr, Some(advertised));
    /// // Override afterwards: this PBX's dialplan wants RFC 4028 timers.
    /// config.session_timer_secs = Some(1800);
    /// ```
    pub fn lan_pbx(name: &str, bind_addr: SocketAddr, advertised_addr: SocketAddr) -> Self {
        let mut config = Self::on(name, bind_addr.ip(), bind_addr.port());
        config.bind_addr = bind_addr;
        config.sip_advertised_addr = Some(advertised_addr);
        config.media_public_addr = Some(SocketAddr::new(advertised_addr.ip(), 0));
        config
    }

    /// Deployment profile for Asterisk TLS + SDES-SRTP with registered-flow
    /// reuse over the outbound registration connection.
    ///
    /// Starts from [`Config::on`] and sets:
    ///
    /// | Field | Value |
    /// | --- | --- |
    /// | [`bind_addr`](Config::bind_addr) | `bind_addr` |
    /// | [`sip_tls_mode`](Config::sip_tls_mode) | [`SipTlsMode::ClientOnly`] |
    /// | [`sip_contact_mode`](Config::sip_contact_mode) | [`SipContactMode::RegisteredFlowSymmetric`] |
    /// | [`sip_instance`](Config::sip_instance) | `Some(sip_instance)` |
    /// | [`offer_srtp`](Config::offer_srtp) / [`srtp_required`](Config::srtp_required) | `true` / `true` |
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip::{Config, SipTlsMode};
    /// let bind = "0.0.0.0:5061".parse().unwrap();
    /// let mut config = Config::asterisk_tls_registered_flow(
    ///     "alice",
    ///     bind,
    ///     "urn:uuid:00000000-0000-0000-0000-000000000001",
    /// );
    /// assert_eq!(config.sip_tls_mode, SipTlsMode::ClientOnly);
    /// assert!(config.srtp_required);
    /// config.playout = Some(rvoip_sip::PlayoutConfig::default()); // remote site
    /// ```
    pub fn asterisk_tls_registered_flow(
        name: &str,
        bind_addr: SocketAddr,
        sip_instance: impl Into<String>,
    ) -> Self {
        let mut config = Self::on(name, bind_addr.ip(), bind_addr.port())
            .tls_registered_flow_symmetric(sip_instance);
        config.bind_addr = bind_addr;
        config.offer_srtp = true;
        config.srtp_required = true;
        config
    }

    /// Former FreeSWITCH/Sofia internal-profile constructor.
    ///
    /// It only set [`Config::strict_codec_matching`], which every constructor
    /// already enables, so it is [`Config::on`] with `bind_addr` applied. Use
    /// [`Config::lan_pbx`] (which also advertises a reachable address) for a
    /// LAN PBX endpoint, FreeSWITCH included.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip::Config;
    /// let bind = "0.0.0.0:5060".parse().unwrap();
    /// let advertised = "192.168.1.50:5060".parse().unwrap();
    /// let mut config = Config::lan_pbx("alice", bind, advertised);
    /// assert!(config.strict_codec_matching);
    /// config.strict_codec_matching = false; // still overridable
    /// ```
    #[deprecated(
        since = "0.4.0",
        note = "use Config::lan_pbx; freeswitch_internal only set strict_codec_matching, which every constructor already enables"
    )]
    pub fn freeswitch_internal(name: &str, bind_addr: SocketAddr) -> Self {
        let mut config = Self::on(name, bind_addr.ip(), bind_addr.port());
        config.bind_addr = bind_addr;
        config.strict_codec_matching = true;
        config
    }

    /// Deployment profile for FreeSWITCH TLS + mandatory SDES-SRTP with a
    /// directly reachable TLS Contact.
    ///
    /// The profile enables SIP TLS listener mode, mandatory SRTP, strict codec
    /// matching, and the FreeSWITCH-compatible SDES suite policy. It does not
    /// pin a single crypto suite; SDP offer/answer decides the negotiated
    /// suite.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip::Config;
    /// let udp_bind = "0.0.0.0:5060".parse().unwrap();
    /// let tls_bind = "0.0.0.0:5061".parse().unwrap();
    /// let config = Config::freeswitch_tls_srtp_reachable_contact(
    ///     "alice",
    ///     udp_bind,
    ///     tls_bind,
    ///     "cert.pem",
    ///     "key.pem",
    /// );
    /// assert!(config.offer_srtp);
    /// assert!(config.srtp_required);
    /// ```
    pub fn freeswitch_tls_srtp_reachable_contact(
        name: &str,
        bind_addr: SocketAddr,
        tls_bind_addr: SocketAddr,
        cert_path: impl Into<std::path::PathBuf>,
        key_path: impl Into<std::path::PathBuf>,
    ) -> Self {
        let mut config = Self::on(name, bind_addr.ip(), bind_addr.port())
            .tls_reachable_contact(tls_bind_addr, cert_path, key_path)
            .with_srtp_suite_policy(SrtpSuitePolicy::FreeSwitchCompatible);
        config.bind_addr = bind_addr;
        config.strict_codec_matching = true;
        config.offer_srtp = true;
        config.srtp_required = true;
        config
    }

    /// Turn on RFC 4028 session timers at the profile defaults
    /// ([`Config::PROFILE_SESSION_TIMER_SECS`] /
    /// [`Config::PROFILE_SESSION_TIMER_MIN_SE`]).
    fn with_profile_session_timers(mut self) -> Self {
        self.session_timer_secs = Some(Self::PROFILE_SESSION_TIMER_SECS);
        self.session_timer_min_se = Self::PROFILE_SESSION_TIMER_MIN_SE;
        self
    }

    /// Deployment profile for a carrier or SBC that this endpoint *registers*
    /// with over TLS, using RFC 5626 SIP Outbound so inbound calls arrive on
    /// the registration connection.
    ///
    /// Use it for cloud carriers and hosted SBCs that issue credentials and
    /// expect a TLS REGISTER. For a trunk authenticated by source IP (no
    /// REGISTER, plain UDP) use [`Config::carrier_trunk_udp`].
    ///
    /// Starts from [`Config::on`] and sets:
    ///
    /// | Field | Value |
    /// | --- | --- |
    /// | [`bind_addr`](Config::bind_addr) | `bind_addr` |
    /// | [`sip_tls_mode`](Config::sip_tls_mode) | [`SipTlsMode::ClientOnly`] |
    /// | [`sip_contact_mode`](Config::sip_contact_mode) | [`SipContactMode::RegisteredFlowRfc5626`] |
    /// | [`sip_outbound_enabled`](Config::sip_outbound_enabled) / [`sip_instance`](Config::sip_instance) | `true` / `Some(sip_instance)` — CRLF keep-alives every [`outbound_keepalive_interval_secs`](Config::outbound_keepalive_interval_secs) (25 s) |
    /// | [`sip_advertised_addr`](Config::sip_advertised_addr) / [`tls_advertised_addr`](Config::tls_advertised_addr) | `Some(public_addr)` |
    /// | [`media_public_addr`](Config::media_public_addr) | `Some(public_addr.ip():0)` |
    /// | [`outbound_proxy_uri`](Config::outbound_proxy_uri) | `Some(outbound_proxy_uri)` |
    /// | [`offer_srtp`](Config::offer_srtp) / [`srtp_required`](Config::srtp_required) | `true` / `true` (SDES) |
    /// | [`playout`](Config::playout) | `Some(PlayoutConfig::default())` |
    /// | [`session_timer_secs`](Config::session_timer_secs) / [`session_timer_min_se`](Config::session_timer_min_se) | `Some(1800)` / `90` |
    ///
    /// Session timers make a call whose far end vanished without a BYE end
    /// within 30 minutes instead of holding a carrier channel forever:
    /// rvoip refreshes with UPDATE (re-INVITE fallback) when it is the
    /// refresher, and sends `BYE` with `Reason: SIP;cause=408` when a refresh
    /// fails or the peer's refresh never arrives.
    ///
    /// Not covered here: Service-Route/Path, SRV/NAPTR failover and ICE.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip::{Config, SipContactMode};
    /// let bind = "0.0.0.0:5061".parse().unwrap();
    /// let public = "203.0.113.10:5061".parse().unwrap();
    /// let mut config = Config::carrier_sbc(
    ///     "alice",
    ///     bind,
    ///     public,
    ///     "sips:sbc.example.com:5061;lr",
    ///     "urn:uuid:00000000-0000-0000-0000-000000000001",
    /// );
    /// assert_eq!(config.sip_contact_mode, SipContactMode::RegisteredFlowRfc5626);
    /// assert!(config.srtp_required);
    /// assert_eq!(config.session_timer_secs, Some(1800));
    /// // Override afterwards: this carrier wants 10-minute session timers.
    /// config.session_timer_secs = Some(600);
    /// ```
    pub fn carrier_sbc(
        name: &str,
        bind_addr: SocketAddr,
        public_addr: SocketAddr,
        outbound_proxy_uri: impl Into<String>,
        sip_instance: impl Into<String>,
    ) -> Self {
        let mut config = Self::on(name, bind_addr.ip(), bind_addr.port())
            .tls_registered_flow_rfc5626(sip_instance)
            .with_profile_session_timers();
        config.bind_addr = bind_addr;
        config.sip_advertised_addr = Some(public_addr);
        config.tls_advertised_addr = Some(public_addr);
        config.media_public_addr = Some(SocketAddr::new(public_addr.ip(), 0));
        config.outbound_proxy_uri = Some(outbound_proxy_uri.into());
        config.offer_srtp = true;
        config.srtp_required = true;
        config.playout = Some(crate::PlayoutConfig::default());
        config
    }

    /// Deployment profile for a plain UDP SIP trunk that authenticates this
    /// server by source IP — the classic carrier or SBC interconnect with no
    /// REGISTER and no TLS.
    ///
    /// Every outgoing INVITE is routed through `trunk_proxy_uri` (the
    /// carrier's SBC), so call targets can be plain numbers such as
    /// `sip:+15551234567@carrier.example`. The carrier sends inbound calls to
    /// `public_addr`, which it has allow-listed.
    ///
    /// Starts from [`Config::on`] and sets:
    ///
    /// | Field | Value |
    /// | --- | --- |
    /// | [`bind_addr`](Config::bind_addr) | `bind_addr` (may be a private or `0.0.0.0` address) |
    /// | [`sip_advertised_addr`](Config::sip_advertised_addr) | `Some(public_addr)` — Via and Contact carry the allow-listed address |
    /// | [`media_public_addr`](Config::media_public_addr) | `Some(public_addr.ip():0)` |
    /// | [`outbound_proxy_uri`](Config::outbound_proxy_uri) | `Some(trunk_proxy_uri)`; include `;lr` |
    /// | [`playout`](Config::playout) | `Some(PlayoutConfig::default())` |
    /// | [`session_timer_secs`](Config::session_timer_secs) / [`session_timer_min_se`](Config::session_timer_min_se) | `Some(1800)` / `90` |
    ///
    /// Left at the defaults on purpose: TLS off, SRTP not offered (most IP
    /// trunks are RTP/AVP only), no registration, ICE off, codec list
    /// PCMU/PCMA/telephone-event. To monitor the trunk, add its SBC to
    /// [`Config::options_keepalive_targets`].
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip::Config;
    /// let bind = "10.0.0.5:5060".parse().unwrap();
    /// let public = "203.0.113.10:5060".parse().unwrap();
    /// let mut config = Config::carrier_trunk_udp(
    ///     "pbx",
    ///     bind,
    ///     public,
    ///     "sip:sbc.carrier.example:5060;lr",
    /// );
    /// assert_eq!(config.sip_advertised_addr, Some(public));
    /// assert!(!config.offer_srtp);
    /// // Override afterwards: watch the trunk with OPTIONS pings.
    /// config
    ///     .options_keepalive_targets
    ///     .push("sip:sbc.carrier.example:5060".to_string());
    /// ```
    pub fn carrier_trunk_udp(
        name: &str,
        bind_addr: SocketAddr,
        public_addr: SocketAddr,
        trunk_proxy_uri: impl Into<String>,
    ) -> Self {
        let mut config =
            Self::on(name, bind_addr.ip(), bind_addr.port()).with_profile_session_timers();
        config.bind_addr = bind_addr;
        config.sip_advertised_addr = Some(public_addr);
        config.media_public_addr = Some(SocketAddr::new(public_addr.ip(), 0));
        config.outbound_proxy_uri = Some(trunk_proxy_uri.into());
        config.playout = Some(crate::PlayoutConfig::default());
        config
    }

    /// Deployment profile for a SIP server on a public IP, or behind a 1:1
    /// NAT that forwards its ports — an IVR, voice-bot gateway, conferencing
    /// or contact-centre server that internet peers call directly.
    ///
    /// Starts from [`Config::on`] and sets:
    ///
    /// | Field | Value |
    /// | --- | --- |
    /// | [`bind_addr`](Config::bind_addr) | `bind_addr` (the private address under 1:1 NAT) |
    /// | [`sip_advertised_addr`](Config::sip_advertised_addr) | `Some(public_addr)` |
    /// | [`media_public_addr`](Config::media_public_addr) | `Some(public_addr.ip():0)` |
    /// | [`ice`](Config::ice) | [`SipIcePolicy::Lite`](crate::SipIcePolicy::Lite) — answers ICE checks from WebRTC gateways and ICE-capable SBCs; peers without ICE are unaffected |
    /// | [`playout`](Config::playout) | `Some(PlayoutConfig::default())` |
    /// | [`session_timer_secs`](Config::session_timer_secs) / [`session_timer_min_se`](Config::session_timer_min_se) | `Some(1800)` / `90` |
    ///
    /// For a TLS listener, chain [`Config::tls_reachable_contact`]: with
    /// [`Config::sip_advertised_addr`] already set it advertises the public
    /// IP with the TLS port. Then set [`Config::contact_uri`] if peers must
    /// see an FQDN that matches the certificate.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip::{Config, SipIcePolicy, SipTlsMode};
    /// let bind = "10.0.0.5:5060".parse().unwrap();
    /// let public = "203.0.113.10:5060".parse().unwrap();
    /// let mut config = Config::public_server("ivr", bind, public)
    ///     .tls_reachable_contact("10.0.0.5:5061".parse().unwrap(), "cert.pem", "key.pem");
    /// assert_eq!(config.ice, SipIcePolicy::Lite);
    /// assert_eq!(config.sip_tls_mode, SipTlsMode::ClientAndServer);
    /// assert_eq!(config.tls_advertised_addr, Some("203.0.113.10:5061".parse().unwrap()));
    /// // Override afterwards: require rtcp-mux from every peer.
    /// config.rtcp_mux_required = true;
    /// ```
    pub fn public_server(name: &str, bind_addr: SocketAddr, public_addr: SocketAddr) -> Self {
        let mut config =
            Self::on(name, bind_addr.ip(), bind_addr.port()).with_profile_session_timers();
        config.bind_addr = bind_addr;
        config.sip_advertised_addr = Some(public_addr);
        config.media_public_addr = Some(SocketAddr::new(public_addr.ip(), 0));
        config.ice = crate::adapters::ice_adapter::SipIcePolicy::Lite;
        config.playout = Some(crate::PlayoutConfig::default());
        config
    }

    /// Deployment profile for an endpoint behind a NAT it does not control —
    /// a softphone, a remote agent, a bot running in a home or office
    /// network — that registers with a PBX or carrier over TLS.
    ///
    /// Signaling uses RFC 5626 SIP Outbound over a TLS connection the
    /// endpoint opens, so inbound calls come back on that connection and CRLF
    /// keep-alives hold the NAT binding open. Media uses full ICE with
    /// STUN-discovered server-reflexive candidates.
    ///
    /// Starts from [`Config::on`] and sets:
    ///
    /// | Field | Value |
    /// | --- | --- |
    /// | [`bind_addr`](Config::bind_addr) | `bind_addr` |
    /// | [`sip_tls_mode`](Config::sip_tls_mode) | [`SipTlsMode::ClientOnly`] |
    /// | [`sip_contact_mode`](Config::sip_contact_mode) | [`SipContactMode::RegisteredFlowRfc5626`] |
    /// | [`sip_outbound_enabled`](Config::sip_outbound_enabled) / [`sip_instance`](Config::sip_instance) | `true` / `Some(sip_instance)` |
    /// | [`outbound_keepalive_interval_secs`](Config::outbound_keepalive_interval_secs) | `25` (RFC 5626 CRLF ping on the registration flow) |
    /// | [`stun_server`](Config::stun_server) | `Some(stun_server)` |
    /// | [`ice`](Config::ice) | [`SipIcePolicy::Full`](crate::SipIcePolicy::Full) |
    /// | [`rtcp_mux_required`](Config::rtcp_mux_required) | `true` — one media port to traverse the NAT |
    /// | [`playout`](Config::playout) | `Some(PlayoutConfig::default())` |
    ///
    /// The registered-flow keep-alive needs a connection-oriented transport,
    /// which is why this profile uses TLS; there is no UDP STUN keep-alive
    /// for SIP signaling. Register with [`crate::Registration`] after
    /// startup. Session timers stay off; set
    /// [`Config::session_timer_secs`] if the PBX wants them.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip::{Config, SipIcePolicy, PlayoutConfig};
    /// let bind = "0.0.0.0:5061".parse().unwrap();
    /// let mut config = Config::behind_nat(
    ///     "alice",
    ///     bind,
    ///     "stun.l.google.com:19302",
    ///     "urn:uuid:00000000-0000-0000-0000-000000000001",
    /// );
    /// assert_eq!(config.ice, SipIcePolicy::Full);
    /// assert!(config.rtcp_mux_required);
    /// // Override afterwards: mobile data needs a deeper jitter buffer.
    /// config.playout = Some(PlayoutConfig {
    ///     target_depth_frames: 4,
    ///     ..PlayoutConfig::default()
    /// });
    /// ```
    pub fn behind_nat(
        name: &str,
        bind_addr: SocketAddr,
        stun_server: impl Into<String>,
        sip_instance: impl Into<String>,
    ) -> Self {
        let mut config = Self::on(name, bind_addr.ip(), bind_addr.port())
            .tls_registered_flow_rfc5626(sip_instance);
        config.bind_addr = bind_addr;
        config.outbound_keepalive_interval_secs = 25;
        config.stun_server = Some(stun_server.into());
        config.ice = crate::adapters::ice_adapter::SipIcePolicy::Full;
        config.rtcp_mux_required = true;
        config.playout = Some(crate::PlayoutConfig::default());
        config
    }

    /// Deployment profile for an endpoint behind a SIP proxy (Kamailio,
    /// OpenSIPS) whose media is anchored by an RTPengine relay.
    ///
    /// Every outgoing INVITE is routed through `outbound_proxy_uri`. The
    /// proxy drives RTPengine and rewrites SDP, so this endpoint sees the
    /// relay's address as its peer and needs no RTPengine knowledge.
    /// **rvoip-sip does not speak the RTPengine `ng` control protocol**; if
    /// your design needs the endpoint itself to allocate relay ports, that
    /// control belongs in your application, above rvoip-sip.
    ///
    /// Starts from [`Config::lan_pbx`] and sets:
    ///
    /// | Field | Value |
    /// | --- | --- |
    /// | [`bind_addr`](Config::bind_addr) | `bind_addr` |
    /// | [`sip_advertised_addr`](Config::sip_advertised_addr) | `Some(advertised_addr)` |
    /// | [`media_public_addr`](Config::media_public_addr) | `Some(advertised_addr.ip():0)` |
    /// | [`outbound_proxy_uri`](Config::outbound_proxy_uri) | `Some(outbound_proxy_uri)`; include `;lr` |
    /// | [`playout`](Config::playout) | `Some(PlayoutConfig::default())` — relayed media often crosses the internet |
    /// | [`session_timer_secs`](Config::session_timer_secs) / [`session_timer_min_se`](Config::session_timer_min_se) | `Some(1800)` / `90` — a dead call releases its relay ports |
    ///
    /// RTPengine supports rtcp-mux; set [`Config::rtcp_mux_required`] when
    /// the proxy's `rtpengine_offer` flags enable it.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip::Config;
    /// let bind = "0.0.0.0:5060".parse().unwrap();
    /// let advertised = "192.168.1.50:5060".parse().unwrap();
    /// let mut config = Config::proxy_rtpengine(
    ///     "alice",
    ///     bind,
    ///     advertised,
    ///     "sip:proxy.example.com;lr",
    /// );
    /// assert_eq!(config.outbound_proxy_uri.as_deref(), Some("sip:proxy.example.com;lr"));
    /// // Override afterwards: the relay and the endpoint share a LAN.
    /// config.playout = None;
    /// ```
    pub fn proxy_rtpengine(
        name: &str,
        bind_addr: SocketAddr,
        advertised_addr: SocketAddr,
        outbound_proxy_uri: impl Into<String>,
    ) -> Self {
        let mut config =
            Self::lan_pbx(name, bind_addr, advertised_addr).with_profile_session_timers();
        config.outbound_proxy_uri = Some(outbound_proxy_uri.into());
        config.playout = Some(crate::PlayoutConfig::default());
        config
    }

    /// Deployment profile for an SBC that peers over mutual TLS with a
    /// cloud calling platform: TLS-only signaling addressed by FQDN, SDES-SRTP
    /// media, ICE Lite for media bypass, and OPTIONS keep-alive pings.
    ///
    /// Modelled on Microsoft Teams Direct Routing's SBC requirements; not
    /// certified or tested against Teams. Other platforms with the same
    /// shape (mTLS SIP trunk, FQDN identity, SRTP) can use it too.
    ///
    /// The SBC listens for TLS on `tls_bind_addr`, presents `cert_path` /
    /// `key_path` both as server and as client (the certificate must name
    /// `sbc_fqdn`), requires peers connecting to it to present a certificate
    /// that chains to `client_ca_path`, and pings `peer_uri` with `OPTIONS`.
    ///
    /// Starts from [`Config::on`] and sets:
    ///
    /// | Field | Value |
    /// | --- | --- |
    /// | [`bind_addr`](Config::bind_addr) | `tls_bind_addr.ip():0` — the always-on UDP/TCP listener gets an OS-assigned port; Direct Routing uses TLS only |
    /// | [`local_uri`](Config::local_uri) | `sip:{name}@{sbc_fqdn}` |
    /// | [`contact_uri`](Config::contact_uri) | `Some("sip:{sbc_fqdn}:{tls port};transport=tls")` — on INVITEs, 2xx answers and OPTIONS |
    /// | [`sip_tls_mode`](Config::sip_tls_mode) | [`SipTlsMode::ClientAndServer`] |
    /// | [`sip_contact_mode`](Config::sip_contact_mode) | [`SipContactMode::ReachableContact`] |
    /// | [`tls_bind_addr`](Config::tls_bind_addr) / [`tls_advertised_addr`](Config::tls_advertised_addr) | `Some(tls_bind_addr)` / `Some(public_ip:tls port)` |
    /// | [`tls_cert_path`](Config::tls_cert_path) / [`tls_key_path`](Config::tls_key_path) | `cert_path` / `key_path` |
    /// | [`tls_client_cert_path`](Config::tls_client_cert_path) / [`tls_client_key_path`](Config::tls_client_key_path) | `cert_path` / `key_path` (mutual TLS on connections the SBC opens) |
    /// | [`tls_server_client_auth`](Config::tls_server_client_auth) | required, CA bundle `client_ca_path` |
    /// | [`offer_srtp`](Config::offer_srtp) / [`srtp_required`](Config::srtp_required) | `true` / `true` (SDES, `AES_CM_128_HMAC_SHA1_80` first) |
    /// | [`media_public_addr`](Config::media_public_addr) | `Some(public_ip:0)` |
    /// | [`ice`](Config::ice) | [`SipIcePolicy::Lite`](crate::SipIcePolicy::Lite) (media bypass) |
    /// | [`playout`](Config::playout) | `Some(PlayoutConfig::default())` |
    /// | [`session_timer_secs`](Config::session_timer_secs) / [`session_timer_min_se`](Config::session_timer_min_se) | `Some(1800)` / `90` |
    /// | [`options_keepalive_targets`](Config::options_keepalive_targets) / [`options_keepalive_interval_secs`](Config::options_keepalive_interval_secs) | `[peer_uri]` / `60` |
    ///
    /// No REGISTER is sent: the peer trusts the certificate. rvoip-sip is a
    /// user agent, so it does not insert `Record-Route`; the FQDN travels in
    /// `Contact`. `Via` carries the public IP, not the FQDN. Teams publishes
    /// three SIP proxy FQDNs; push the others onto
    /// [`Config::options_keepalive_targets`].
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip::{Config, SipIcePolicy, SipTlsMode};
    /// let mut config = Config::tls_direct_routing(
    ///     "sbc",
    ///     "sbc1.example.com",
    ///     "10.0.0.5:5061".parse().unwrap(),
    ///     "203.0.113.10".parse().unwrap(),
    ///     "sbc1.example.com.crt",
    ///     "sbc1.example.com.key",
    ///     "trusted-roots.pem",
    ///     "sip:sip.pstnhub.microsoft.com:5061;transport=tls",
    /// );
    /// assert_eq!(config.sip_tls_mode, SipTlsMode::ClientAndServer);
    /// assert_eq!(
    ///     config.contact_uri.as_deref(),
    ///     Some("sip:sbc1.example.com:5061;transport=tls")
    /// );
    /// assert_eq!(config.ice, SipIcePolicy::Lite);
    /// // Override afterwards: ping the backup proxies too.
    /// config.options_keepalive_targets.extend([
    ///     "sip:sip2.pstnhub.microsoft.com:5061;transport=tls".to_string(),
    ///     "sip:sip3.pstnhub.microsoft.com:5061;transport=tls".to_string(),
    /// ]);
    /// ```
    #[allow(clippy::too_many_arguments)]
    pub fn tls_direct_routing(
        name: &str,
        sbc_fqdn: &str,
        tls_bind_addr: SocketAddr,
        public_ip: IpAddr,
        cert_path: impl Into<std::path::PathBuf>,
        key_path: impl Into<std::path::PathBuf>,
        client_ca_path: impl Into<std::path::PathBuf>,
        peer_uri: impl Into<String>,
    ) -> Self {
        let cert_path = cert_path.into();
        let key_path = key_path.into();
        let tls_port = tls_bind_addr.port();
        let mut config = Self::on(name, tls_bind_addr.ip(), 0)
            .with_profile_session_timers()
            .tls_reachable_contact(tls_bind_addr, cert_path.clone(), key_path.clone())
            .require_tls_client_certificate(client_ca_path);
        config.local_uri = format!("sip:{name}@{sbc_fqdn}");
        config.contact_uri = Some(format!("sip:{sbc_fqdn}:{tls_port};transport=tls"));
        config.tls_advertised_addr = Some(SocketAddr::new(public_ip, tls_port));
        config.tls_client_cert_path = Some(cert_path);
        config.tls_client_key_path = Some(key_path);
        config.offer_srtp = true;
        config.srtp_required = true;
        config.media_public_addr = Some(SocketAddr::new(public_ip, 0));
        config.ice = crate::adapters::ice_adapter::SipIcePolicy::Lite;
        config.playout = Some(crate::PlayoutConfig::default());
        config.options_keepalive_targets = vec![peer_uri.into()];
        config.options_keepalive_interval_secs = Self::DEFAULT_OPTIONS_KEEPALIVE_INTERVAL_SECS;
        config
    }

    /// Answer inbound OPTIONS requests (keepalives and health checks from
    /// SBCs, proxies or load balancers) with `policy`: `200 OK` while it
    /// returns [`OptionsReadiness::Ready`], `503 Service Unavailable` (with
    /// `Retry-After` when set) while it returns
    /// [`OptionsReadiness::Unavailable`]. The policy runs on the SIP receive
    /// path, so it must return quickly; reading an atomic flag that the
    /// application flips when it starts to drain is the intended use.
    ///
    /// Without a policy (the default) every inbound OPTIONS is answered
    /// `200 OK`, unchanged.
    ///
    /// ```rust
    /// use std::sync::atomic::{AtomicBool, Ordering};
    /// use std::sync::Arc;
    /// use std::time::Duration;
    /// use rvoip_sip::{Config, OptionsPolicy, OptionsReadiness};
    ///
    /// let draining = Arc::new(AtomicBool::new(false));
    /// let flag = Arc::clone(&draining);
    /// let config = Config::local("edge", 5060).with_options_policy(OptionsPolicy::new(
    ///     move |_request, _source| {
    ///         if flag.load(Ordering::Acquire) {
    ///             OptionsReadiness::unavailable(Duration::from_secs(30))
    ///         } else {
    ///             OptionsReadiness::Ready
    ///         }
    ///     },
    /// ));
    /// # let _ = config;
    /// ```
    pub fn with_options_policy(mut self, policy: OptionsPolicy) -> Self {
        self.inbound_options = InboundOptionsAnswer::Policy(policy);
        self
    }

    /// Answer inbound OPTIONS with `503 Service Unavailable` and
    /// `Retry-After: retry_after` (whole seconds, rounded up) once this
    /// coordinator starts a graceful shutdown or a SIP adapter built on it
    /// starts to drain, and `200 OK` before that.
    pub fn with_options_unavailable_while_draining(mut self, retry_after: Duration) -> Self {
        self.inbound_options = InboundOptionsAnswer::UnavailableWhileDraining { retry_after };
        self
    }

    /// Answer every inbound OPTIONS request with `200 OK`, the default.
    pub fn without_options_policy(mut self) -> Self {
        self.inbound_options = InboundOptionsAnswer::Ready;
        self
    }

    /// Replace the SDES-SRTP offer suite list with a named policy.
    ///
    /// This only changes the advertised suite order/list. Callers still choose
    /// whether SRTP is offered or mandatory with [`Config::offer_srtp`] and
    /// [`Config::srtp_required`].
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip::{Config, SrtpSuitePolicy};
    /// let config = Config::local("alice", 5060)
    ///     .with_srtp_suite_policy(SrtpSuitePolicy::FreeSwitchCompatible);
    /// assert_eq!(config.srtp_offered_suites.len(), 4);
    /// ```
    pub fn with_srtp_suite_policy(mut self, policy: SrtpSuitePolicy) -> Self {
        self.srtp_offered_suites = policy.suites();
        self
    }

    /// Select the SRTP key-agreement mechanism.
    ///
    /// DTLS-SRTP also requires `offer_srtp = true`, enabled media, and the
    /// crate's `dtls-srtp` Cargo feature. [`Config::validate`] rejects an
    /// unavailable or signaling-only combination instead of downgrading.
    pub fn with_srtp_keying(mut self, keying: SrtpKeyingMode) -> Self {
        self.srtp_keying = keying;
        self
    }

    /// Select the DTLS role advertised by outgoing SIP SDP offers.
    pub fn with_dtls_setup_role(mut self, role: DtlsSetupRole) -> Self {
        self.dtls_setup_role = role;
        self
    }

    /// Select the DTLS role answered to an incoming `a=setup:actpass` offer.
    /// See [`Config::dtls_actpass_answer_role`].
    pub fn with_dtls_actpass_answer_role(mut self, role: DtlsActpassAnswerRole) -> Self {
        self.dtls_actpass_answer_role = role;
        self
    }

    /// Set the G.729 Annex B SDP preference used when PT 18 is advertised.
    ///
    /// `true` emits `a=fmtp:18 annexb=yes` for G.729A plus Annex B
    /// VAD/DTX/CNG. `false` emits `a=fmtp:18 annexb=no` for G.729A speech
    /// only.
    pub fn with_g729_annex_b(mut self, enabled: bool) -> Self {
        self.g729_annex_b = enabled;
        self
    }

    /// Enable AMR discontinuous transmission (silence as SID/comfort noise).
    ///
    /// Local sender policy, never negotiated — see the field's documentation
    /// for the RFC 4867 reasoning. Ignored by every codec but AMR.
    pub fn with_amr_dtx(mut self, enabled: bool) -> Self {
        self.amr_dtx = enabled;
        self
    }

    /// The configured AMR DTX policy.
    pub fn amr_dtx(&self) -> bool {
        self.amr_dtx
    }

    /// Let AMR sessions issue automatic damped codec-mode requests.
    ///
    /// Local policy; explicit `request_peer_codec_mode` calls always outrank
    /// it. Ignored by every codec but AMR.
    pub fn with_amr_auto_cmr(mut self, enabled: bool) -> Self {
        self.amr_auto_cmr = enabled;
        self
    }

    /// The configured automatic-CMR policy.
    pub fn amr_auto_cmr(&self) -> bool {
        self.amr_auto_cmr
    }

    /// Restrict AMR to these mode indices, offered as RFC 4867 `mode-set`.
    ///
    /// Bi-directional and negotiated: one active set governs both directions.
    /// An empty slice clears the restriction (no `mode-set` is offered, the
    /// correct shape for an endpoint supporting every mode). Out-of-range
    /// members are dropped at offer time rather than offered; the rendered
    /// list is sorted and deduplicated so an offer and its echo compare byte
    /// for byte. Ignored by every codec but AMR.
    pub fn with_amr_mode_set(mut self, modes: &[u8]) -> Self {
        self.amr_mode_set = if modes.is_empty() {
            None
        } else {
            Some(modes.to_vec())
        };
        self
    }

    /// The configured AMR `mode-set` restriction, if any.
    pub fn amr_mode_set(&self) -> Option<&[u8]> {
        self.amr_mode_set.as_deref()
    }

    /// Set the legacy incoming-call compatibility channel capacity.
    ///
    /// The default is `1000`, which is enough for normal bursty call-arrival
    /// workloads while still bounding memory. Values below `1` are rejected by
    /// [`Config::validate`].
    pub fn with_incoming_call_channel_capacity(mut self, capacity: usize) -> Self {
        self.incoming_call_channel_capacity = capacity;
        self
    }

    /// Set SIP signaling channel capacities from one expected-concurrency knob.
    ///
    /// `capacity` is the expected number of concurrent or burst-arriving calls.
    /// Per-call queues use that value directly; lower-level transport and
    /// transaction event queues use `capacity * 10` because a single call
    /// generates multiple SIP messages and transaction lifecycle events.
    /// Values below `1` are rejected by [`Config::validate`].
    pub fn with_channel_capacity(mut self, capacity: usize) -> Self {
        let event_capacity = capacity.saturating_mul(10);
        self.incoming_call_channel_capacity = capacity;
        self.state_event_channel_capacity = capacity;
        self.sip_transport_channel_capacity = event_capacity;
        self.transaction_event_channel_capacity = event_capacity;
        self.global_event_channel_capacity = event_capacity;
        self.session_event_dispatcher_channel_capacity = event_capacity;
        self
    }

    /// Set a server-side active-call capacity profile.
    ///
    /// This reserves hot lookup indexes for `capacity` active or
    /// burst-arriving calls without changing event queue sizes. Clients should
    /// usually leave this unset and use the defaults.
    pub fn with_server_capacity(mut self, capacity: usize) -> Self {
        self.server_call_capacity = Some(capacity);
        self
    }

    /// Size the `SipAdapter` event handoff for `calls` concurrent calls.
    /// See [`Config::sip_adapter_call_capacity`].
    pub fn with_sip_adapter_call_capacity(mut self, calls: usize) -> Self {
        self.sip_adapter_call_capacity = Some(calls);
        self
    }

    /// Replace the SIP session cleanup bounds. See
    /// [`Config::session_cleanup`].
    pub fn with_session_cleanup(mut self, cleanup: SessionCleanupConfig) -> Self {
        self.session_cleanup = cleanup;
        self
    }

    /// Set the bound for active and retained SIP lifecycle records.
    ///
    /// Configure [`Config::server_call_capacity`] as well. The retained bound
    /// must cover the active capacity and enough completed calls for the
    /// lifecycle anti-reuse horizon.
    pub fn with_server_retained_lifecycle_capacity(mut self, capacity: usize) -> Self {
        self.server_retained_lifecycle_capacity = Some(capacity);
        self
    }

    /// Set the server-side active-call admission limit.
    ///
    /// Unlike [`Config::with_server_capacity`], this is enforced at runtime for
    /// inbound INVITEs. Once the session store reaches `limit`, additional
    /// inbound calls are rejected with SIP `503 Service Unavailable` and the
    /// configured `Retry-After` header.
    pub fn with_server_call_admission_limit(mut self, limit: usize) -> Self {
        self.server_call_admission_limit = Some(limit);
        self
    }

    /// Set the soft threshold where server-side inbound admission starts
    /// pacing instead of immediately admitting new calls.
    pub fn with_server_call_admission_soft_limit(mut self, limit: usize) -> Self {
        self.server_call_admission_soft_limit = Some(limit);
        self
    }

    /// Set the delay used while server-side inbound admission is above the
    /// soft threshold but below the hard limit.
    pub fn with_server_call_admission_pacing_delay_ms(mut self, delay_ms: u64) -> Self {
        self.server_call_admission_pacing_delay_ms = Some(delay_ms);
        self
    }

    /// Remove the server-side active-call admission limit.
    pub fn without_server_call_admission_limit(mut self) -> Self {
        self.server_call_admission_limit = None;
        self
    }

    /// Set the `Retry-After` value used for server overload rejections.
    pub fn with_server_overload_retry_after_secs(mut self, seconds: u32) -> Self {
        self.server_overload_retry_after_secs = Some(seconds);
        self
    }

    /// Omit `Retry-After` from server overload rejections.
    pub fn without_server_overload_retry_after(mut self) -> Self {
        self.server_overload_retry_after_secs = None;
        self
    }

    /// Configure stateless admission for new inbound INVITEs. See
    /// [`Config::sip_new_call_admission`].
    pub fn with_sip_new_call_admission(
        mut self,
        admission: rvoip_sip_dialog::transaction::NewCallAdmissionConfig,
    ) -> Self {
        self.sip_new_call_admission = admission;
        self
    }

    /// Answer new inbound INVITEs at the admission limit with a stateless 503
    /// in the transaction layer. See
    /// [`Config::server_call_admission_early_reject`].
    pub fn with_server_call_admission_early_reject(mut self, enabled: bool) -> Self {
        self.server_call_admission_early_reject = enabled;
        self
    }

    /// Decide server call admission without the admission mutex. See
    /// [`Config::server_call_admission_lock_free`].
    pub fn with_server_call_admission_lock_free(mut self, enabled: bool) -> Self {
        self.server_call_admission_lock_free = enabled;
        self
    }

    /// Record (or skip) per-transition history for inbound sessions. See
    /// [`Config::inbound_session_history`].
    pub fn with_inbound_session_history(mut self, enabled: bool) -> Self {
        self.inbound_session_history = enabled;
        self
    }

    /// Process inbound initial INVITEs on the dialog worker that delivered
    /// them. See [`Config::session_inline_incoming_call_dispatch`].
    pub fn with_inline_incoming_call_dispatch(mut self, enabled: bool) -> Self {
        self.session_inline_incoming_call_dispatch = enabled;
        self
    }

    /// Apply a high-CPS UDP auto-answer profile.
    ///
    /// This keeps media enabled, suppresses automatic provisional responses,
    /// sizes SIP event queues from `capacity`, and configures the UDP receive
    /// path for a single fast parse worker with a queue sized to the same
    /// burst capacity. It disables automatic `100 Trying` because fixed
    /// immediate-answer services should send the final response before Timer
    /// 100 would fire, and avoiding the timer task/message reduces hot-path
    /// work. It does not enable the fused fast-auto-accept path yet; that
    /// remains an explicit opt-in until the 8000 CPS cleanup/retransmit target
    /// is stable. It raises
    /// [`Config::sip_transaction_command_channel_capacity`] to
    /// `(capacity / 8).clamp(128, 1000)` unless an earlier setter already set
    /// an explicit value. It does not enlarge socket buffers and does not set
    /// [`Config::server_call_capacity`]. It also leaves
    /// [`Config::sip_transaction_dispatch_priority_burst_max`] and
    /// [`Config::sip_invite_2xx_retransmit_max_due_per_tick`] unset so load
    /// tests can tune dispatch fairness and retransmit pacing explicitly.
    pub fn with_high_cps_udp_auto_answer(mut self, capacity: usize) -> Self {
        self = self.with_channel_capacity(capacity);
        self.auto_180_ringing = false;
        self.auto_100_trying = false;
        self.sip_udp_parse_workers = Some(1);
        self.sip_udp_parse_queue_capacity = Some(capacity);
        self.sip_transaction_command_channel_capacity
            .get_or_insert_with(|| (capacity / 8).clamp(128, 1000));
        self.media_mode = MediaMode::Enabled;
        self
    }

    /// Apply a YAML-backed performance recipe to this config.
    ///
    /// When [`crate::PerformanceConfig::recipe_path`] is set, that YAML file
    /// is loaded. Otherwise the bundled default recipe book is used.
    pub fn try_with_performance_config(
        self,
        performance: crate::api::performance::PerformanceConfig,
    ) -> Result<Self> {
        let book = if let Some(path) = &performance.recipe_path {
            crate::api::performance::PerformanceRecipeBook::from_path(path)?
        } else {
            crate::api::performance::PerformanceRecipeBook::bundled()?
        };
        book.apply(self, &performance)
    }

    /// Apply the bundled PBX media server performance recipe.
    ///
    /// This convenience helper applies the bundled
    /// `pbx-media-server` YAML recipe. Use
    /// [`Config::try_with_performance_config`] with a custom
    /// [`crate::PerformanceConfig::recipe_path`] when deployments need a
    /// modified recipe book.
    pub fn with_pbx_media_server_performance(self, capacity: usize) -> Self {
        self.try_with_performance_config(
            crate::api::performance::PerformanceConfig::pbx_media_server(capacity),
        )
        .expect("bundled pbx-media-server performance recipe is valid")
    }

    /// Apply the bundled signaling-only high-performance server recipe.
    ///
    /// This convenience helper applies the bundled
    /// `signaling-only-server-high-performance` YAML recipe. Use
    /// [`Config::try_with_performance_config`] with a custom
    /// [`crate::PerformanceConfig::recipe_path`] when deployments need a
    /// modified recipe book.
    pub fn with_signaling_only_server_high_performance(
        self,
        capacity: usize,
        sdp_rtp_port: u16,
    ) -> Self {
        self.try_with_performance_config(
            crate::api::performance::PerformanceConfig::signaling_only_server_high_performance(
                capacity,
            )
            .with_signaling_only_rtp_port(sdp_rtp_port),
        )
        .expect("bundled signaling-only-server-high-performance performance recipe is valid")
    }

    fn dialog_index_capacity_hint(&self) -> usize {
        self.server_call_capacity
            .unwrap_or(self.transaction_event_channel_capacity)
            .max(1)
    }

    fn transaction_index_capacity_hint(&self) -> usize {
        self.server_call_capacity
            // INVITE server transactions, BYE server transactions, ACK
            // indexes, and retransmission caches can remain live beyond the
            // active-call count. Size for the short transaction-retention
            // window, not just simultaneous dialogs.
            .map(|capacity| capacity.saturating_mul(16))
            .unwrap_or(self.transaction_event_channel_capacity)
            .max(1)
    }

    /// Set the RTP media port range.
    ///
    /// The default range is [`Config::DEFAULT_MEDIA_PORT_START`] through
    /// [`Config::DEFAULT_MEDIA_PORT_END`]. Values are checked by
    /// [`Config::validate`].
    pub fn with_media_ports(mut self, start: u16, end: u16) -> Self {
        self.media_port_start = start;
        self.media_port_end = end;
        self.media_port_capacity = None;
        self
    }

    /// Set the RTP media port range by start port and requested capacity.
    ///
    /// Validation rejects capacity `0`, start ports below [`MIN_PORT`], and
    /// requested capacities that do not fit in the `u16` port space.
    pub fn with_media_port_capacity(mut self, start: u16, capacity: usize) -> Self {
        self.media_port_start = start;
        self.media_port_end = capacity
            .checked_sub(1)
            .and_then(|offset| (start as usize).checked_add(offset))
            .and_then(|end| u16::try_from(end).ok())
            .unwrap_or(u16::MAX);
        self.media_port_capacity = Some(capacity);
        self
    }

    /// Advertise a concrete peer-facing SIP address while retaining the configured local
    /// bind address. Useful for containers, 1:1 NAT, and host networking.
    pub fn with_sip_advertised_addr(mut self, address: SocketAddr) -> Self {
        self.sip_advertised_addr = Some(address);
        self
    }

    /// Return to bind-derived SIP Via/Contact generation.
    pub fn without_sip_advertised_addr(mut self) -> Self {
        self.sip_advertised_addr = None;
        self
    }

    /// Advertise a routable RTP address in SDP. Port `0` means retain each
    /// session's allocated local RTP port while replacing only the IP.
    pub fn with_media_public_addr(mut self, address: SocketAddr) -> Self {
        self.media_public_addr = Some(address);
        self
    }

    /// Return to local-address or STUN-derived RTP advertisement.
    pub fn without_media_public_addr(mut self) -> Self {
        self.media_public_addr = None;
        self
    }

    /// Enable or disable automatic `180 Ringing` on inbound INVITEs.
    ///
    /// `true` is the PBX-friendly default. `false` is useful for IVR,
    /// call-center, and benchmark listeners that answer immediately with a
    /// final response.
    pub fn with_auto_180_ringing(mut self, enabled: bool) -> Self {
        self.auto_180_ringing = enabled;
        self
    }

    /// Enable or disable the automatic RFC 3261 `100 Trying` timer.
    ///
    /// The default is `true`. High-CPS immediate-answer services can set this
    /// to `false` to avoid spawning a timer task for every INVITE when a final
    /// response is expected well before Timer 100 would fire.
    pub fn with_auto_100_trying(mut self, enabled: bool) -> Self {
        self.auto_100_trying = enabled;
        self
    }

    /// Enable or disable immediate session-path accept for inbound INVITEs.
    ///
    /// This is intentionally separate from [`Config::auto_180_ringing`]:
    /// disabling 180 only removes the provisional response, while enabling
    /// this option sends the final answer before app callbacks run.
    pub fn with_fast_auto_accept_incoming_calls(mut self, enabled: bool) -> Self {
        self.fast_auto_accept_incoming_calls = enabled;
        self
    }

    /// Answer an inbound REFER that the application leaves undecided with
    /// `202 Accepted` (`true`) or `603 Decline` (`false`, the default). See
    /// [`Config::auto_accept_unanswered_refer`].
    pub fn with_auto_accept_unanswered_refer(mut self, enabled: bool) -> Self {
        self.auto_accept_unanswered_refer = enabled;
        self
    }

    /// Set the watchdog timeout for setup teardown states.
    ///
    /// The watchdog only fires if a session is still in the same setup state
    /// after the timeout. It then drives the existing state-table
    /// `DialogTimeout` transition so cleanup and terminal event publication
    /// use the normal path. Use `0` to disable the watchdog.
    pub fn with_setup_teardown_timeout_secs(mut self, seconds: u64) -> Self {
        self.setup_teardown_timeout_secs = seconds;
        self
    }

    /// Set the watchdog timeout for answered inbound calls with no RTP.
    ///
    /// The watchdog is disabled when set to `0`. When enabled, it only arms
    /// for UAS calls that have reached `Active` with a media session and
    /// releases the call if the media session's RTP receive counter has not
    /// advanced by the timeout.
    pub fn with_active_call_no_media_timeout_secs(mut self, seconds: u64) -> Self {
        self.active_call_no_media_timeout_secs = seconds;
        self
    }

    /// Set the watchdog timeout for answered inbound calls whose RTP stops.
    ///
    /// The watchdog is disabled when set to `0`. When enabled, it only arms
    /// for UAS calls that have reached `Active` with a media session. The
    /// watchdog disarms while RTP packet counts advance and releases the call
    /// if the packet count stops advancing for the configured interval.
    pub fn with_active_call_media_idle_timeout_secs(mut self, seconds: u64) -> Self {
        self.active_call_media_idle_timeout_secs = seconds;
        self
    }

    /// Count RTCP from the call's peer as media activity for the active-call
    /// media watchdogs. See [`Config::active_call_rtcp_counts_as_media`].
    pub fn with_active_call_rtcp_counts_as_media(mut self, enabled: bool) -> Self {
        self.active_call_rtcp_counts_as_media = enabled;
        self
    }

    /// Send RTCP on a separate port (RTP + 1) to peers that decline
    /// rtcp-mux. See [`Config::rtcp_non_mux`].
    pub fn with_rtcp_non_mux(mut self, enabled: bool) -> Self {
        self.rtcp_non_mux = enabled;
        self
    }

    /// Send RFC 3611 VoIP-metrics RTCP XR to peers whose SDP asks for it.
    /// See [`Config::rtcp_xr_voip_metrics`].
    pub fn with_rtcp_xr_voip_metrics(mut self, enabled: bool) -> Self {
        self.rtcp_xr_voip_metrics = enabled;
        self
    }

    /// Use the RFC 3550 §6.2 reduced minimum RTCP interval. See
    /// [`Config::rtcp_reduced_minimum_interval`].
    pub fn with_rtcp_reduced_minimum_interval(mut self, enabled: bool) -> Self {
        self.rtcp_reduced_minimum_interval = enabled;
        self
    }

    /// Set media allocation behavior.
    pub fn with_media_mode(mut self, mode: MediaMode) -> Self {
        self.media_mode = mode;
        self
    }

    /// Publish [`Event::MediaQualityChanged`](crate::Event::MediaQualityChanged)
    /// for every call with media, every `interval`. See
    /// [`Config::media_quality_interval`].
    pub fn with_media_quality_interval(mut self, interval: Duration) -> Self {
        self.media_quality_interval = Some(interval);
        self
    }

    /// Default for [`Config::audio_send_timeout`]: three 20 ms frame periods.
    pub const DEFAULT_AUDIO_SEND_TIMEOUT: Duration = Duration::from_millis(60);

    /// Set how long an audio send waits for room in a full outbound queue.
    /// See [`Config::audio_send_timeout`].
    pub fn with_audio_send_timeout(mut self, timeout: Duration) -> Self {
        self.audio_send_timeout = timeout;
        self
    }

    /// Set the media-core session and RTP allocator capacity hint.
    pub fn with_media_session_capacity(mut self, capacity: usize) -> Self {
        self.media_session_capacity = Some(capacity);
        self
    }

    /// Set RTP session queue sizing for SIP media calls.
    pub fn with_rtp_session_buffer_config(mut self, config: RtpSessionBufferConfig) -> Self {
        self.rtp_session_buffer_config = config;
        self
    }

    /// Set RTP transport event and receive buffer sizing for SIP media calls.
    pub fn with_rtp_transport_buffer_config(mut self, config: RtpTransportBufferConfig) -> Self {
        self.rtp_transport_buffer_config = config;
        self
    }

    /// Give each call per-packet RTP taps: `provider` is asked once per
    /// call, when its media session is created and before media flows (see
    /// [`crate::api::rtp_tap`]). The receive tap sees every received RTP
    /// packet once, after SRTP decryption; the send interceptor sees every
    /// sent RTP packet once, before SRTP encryption, and can drop, delay,
    /// reorder or duplicate it. Off by default; calls without taps pay
    /// nothing for them.
    pub fn with_rtp_tap_provider(
        mut self,
        provider: impl crate::api::rtp_tap::RtpTapProvider,
    ) -> Self {
        self.rtp_tap_provider = Some(Arc::new(provider));
        self
    }

    /// Set media-core controller pool and capacity tuning for SIP media calls.
    pub fn with_media_session_controller_config(
        mut self,
        config: MediaSessionControllerConfig,
    ) -> Self {
        self.rtp_session_buffer_config = config.rtp_session_buffer_config;
        self.rtp_transport_buffer_config = config.rtp_transport_buffer_config;
        self.media_session_controller_config = config;
        self
    }

    /// Lay out the process-wide media executor, for example to split its
    /// worker threads into several independent lanes on a large host, or to
    /// run one single-threaded lane per core.
    ///
    /// ```
    /// use rvoip_sip::{Config, MediaLanes, MediaRuntimeConfig};
    ///
    /// let config = Config::local("alice", 5060).with_media_runtime(MediaRuntimeConfig::new(
    ///     MediaLanes::Shared {
    ///         worker_threads: Some(16),
    ///         lanes: 4,
    ///     },
    /// ));
    /// config.validate().unwrap();
    ///
    /// // One dedicated lane on each of CPUs 1 to 7.
    /// let config = Config::local("alice", 5060)
    ///     .with_media_runtime(MediaRuntimeConfig::new(MediaLanes::pinned(1..8)));
    /// config.validate().unwrap();
    /// ```
    ///
    /// `rvoip_rtp_core::host_plan::ExecutorPlan::media_runtime_config` derives
    /// a dedicated layout from the cores of the host.
    pub fn with_media_runtime(mut self, config: MediaRuntimeConfig) -> Self {
        self.media_runtime = Some(config);
        self
    }

    /// Select the process-wide media executor.
    ///
    /// ```
    /// use rvoip_sip::{Config, MediaExecutorConfig, MediaLanes, MediaRuntimeConfig};
    ///
    /// // Inline receive, lane pollers, the lane clock and synchronous sends,
    /// // on one dedicated lane per core.
    /// let config = Config::local("alice", 5060)
    ///     .with_media_runtime(MediaRuntimeConfig::new(MediaLanes::pinned(1..8)))
    ///     .with_media_executor(MediaExecutorConfig::v2());
    /// config.validate().unwrap();
    ///
    /// // The same with receive loops on their own tasks.
    /// let config = Config::local("alice", 5060)
    ///     .with_media_executor(MediaExecutorConfig::v2().with_lane_poller(false));
    /// config.validate().unwrap();
    /// ```
    pub fn with_media_executor(mut self, config: MediaExecutorConfig) -> Self {
        self.media_executor = Some(config);
        self
    }

    /// Enable or disable real media-core RTP allocation.
    ///
    /// Disabling media switches to [`MediaMode::SignalingOnly`] with SDP port
    /// `9`, the discard port convention used for signaling-only tests.
    pub fn with_media_enabled(mut self, enabled: bool) -> Self {
        self.media_mode = if enabled {
            MediaMode::Enabled
        } else {
            MediaMode::SignalingOnly { sdp_rtp_port: 9 }
        };
        self
    }

    /// Skip media-core RTP allocation while still generating SDP.
    pub fn with_signaling_only_media(mut self, sdp_rtp_port: u16) -> Self {
        self.media_mode = MediaMode::SignalingOnly { sdp_rtp_port };
        self
    }

    /// Set the internal state-machine event channel capacity.
    ///
    /// The default is `1000`. Values below `1` are rejected by
    /// [`Config::validate`].
    pub fn with_state_event_channel_capacity(mut self, capacity: usize) -> Self {
        self.state_event_channel_capacity = capacity;
        self
    }

    /// Set the SIP transport event channel capacity.
    ///
    /// The default is `10000`. Values below `1` are rejected by
    /// [`Config::validate`].
    pub fn with_sip_transport_channel_capacity(mut self, capacity: usize) -> Self {
        self.sip_transport_channel_capacity = capacity;
        self
    }

    /// Set the SIP transport-manager forwarding worker count.
    ///
    /// Values above `1` enable keyed sharding between transport receive/parse
    /// and transaction-manager ingress. Values below `1` are rejected by
    /// [`Config::validate`].
    pub fn with_sip_transport_dispatch_workers(mut self, workers: usize) -> Self {
        self.sip_transport_dispatch_workers = Some(workers);
        self
    }

    /// Set the SIP transport-manager forwarding queue capacity.
    ///
    /// `None` uses [`Config::sip_transport_channel_capacity`]. Values below
    /// `1` are rejected by [`Config::validate`].
    pub fn with_sip_transport_dispatch_queue_capacity(mut self, capacity: usize) -> Self {
        self.sip_transport_dispatch_queue_capacity = Some(capacity);
        self
    }

    /// Set SIP transport-manager forwarding worker and queue overrides
    /// together.
    pub fn with_sip_transport_dispatch_config(
        mut self,
        workers: Option<usize>,
        queue_capacity: Option<usize>,
    ) -> Self {
        self.sip_transport_dispatch_workers = workers;
        self.sip_transport_dispatch_queue_capacity = queue_capacity;
        self
    }

    /// Set SIP UDP socket receive/send buffer sizes in bytes.
    ///
    /// Use this for high-CPS server profiles where the kernel UDP queue must
    /// absorb bursts while application queues drain. Pass `None` for either
    /// side to keep that side at the OS default.
    pub fn with_sip_udp_socket_buffers(
        mut self,
        recv_buffer_size: Option<usize>,
        send_buffer_size: Option<usize>,
    ) -> Self {
        self.sip_udp_recv_buffer_size = recv_buffer_size;
        self.sip_udp_send_buffer_size = send_buffer_size;
        self
    }

    /// Set the SIP UDP receive socket buffer size (`SO_RCVBUF`) in bytes.
    pub fn with_sip_udp_recv_buffer_size(mut self, size: usize) -> Self {
        self.sip_udp_recv_buffer_size = Some(size);
        self
    }

    /// Set the SIP UDP send socket buffer size (`SO_SNDBUF`) in bytes.
    pub fn with_sip_udp_send_buffer_size(mut self, size: usize) -> Self {
        self.sip_udp_send_buffer_size = Some(size);
        self
    }

    /// Set the UDP parse worker count.
    pub fn with_sip_udp_parse_workers(mut self, workers: usize) -> Self {
        self.sip_udp_parse_workers = Some(workers);
        self
    }

    /// Set the per-worker UDP parse queue capacity.
    pub fn with_sip_udp_parse_queue_capacity(mut self, capacity: usize) -> Self {
        self.sip_udp_parse_queue_capacity = Some(capacity);
        self
    }

    /// Set the UDP parse worker dispatch strategy.
    pub fn with_sip_udp_parse_dispatch(
        mut self,
        dispatch: rvoip_sip_transport::UdpParseDispatch,
    ) -> Self {
        self.sip_udp_parse_dispatch = Some(dispatch);
        self
    }

    /// Set UDP parse worker and queue overrides together.
    pub fn with_sip_udp_parse_config(
        mut self,
        workers: Option<usize>,
        queue_capacity: Option<usize>,
    ) -> Self {
        self.sip_udp_parse_workers = workers;
        self.sip_udp_parse_queue_capacity = queue_capacity;
        self
    }

    /// Set the transaction-manager event channel capacity.
    ///
    /// The default is `10000`. Values below `1` are rejected by
    /// [`Config::validate`].
    pub fn with_transaction_event_channel_capacity(mut self, capacity: usize) -> Self {
        self.transaction_event_channel_capacity = capacity;
        self
    }

    /// Set the transaction-manager ingress dispatch worker count.
    ///
    /// Values above `1` enable keyed sharding of incoming transport events.
    /// Values below `1` are rejected by [`Config::validate`].
    pub fn with_sip_transaction_dispatch_workers(mut self, workers: usize) -> Self {
        self.sip_transaction_dispatch_workers = Some(workers);
        self
    }

    /// Set the transaction-manager ingress dispatch queue capacity.
    ///
    /// `None` uses [`Config::transaction_event_channel_capacity`]. Values below
    /// `1` are rejected by [`Config::validate`].
    pub fn with_sip_transaction_dispatch_queue_capacity(mut self, capacity: usize) -> Self {
        self.sip_transaction_dispatch_queue_capacity = Some(capacity);
        self
    }

    /// Set the per-transaction command channel capacity.
    ///
    /// Values below `1` are rejected by [`Config::validate`]. This should be
    /// tuned only for measured high-CPS profiles because it is allocated per
    /// live transaction, not once per endpoint.
    pub fn with_sip_transaction_command_channel_capacity(mut self, capacity: usize) -> Self {
        self.sip_transaction_command_channel_capacity = Some(capacity);
        self
    }

    /// Set the transaction-manager ACK/BYE priority burst limit.
    ///
    /// This only affects multi-worker transaction dispatch. After this many
    /// consecutive priority-lane ACK/BYE events, a worker processes one ready
    /// normal-lane item before resuming priority work. Use lower values when
    /// INVITE/CANCEL/response work is being starved; use higher values when
    /// BYE/ACK latency is the bottleneck. Values below `1` are rejected by
    /// [`Config::validate`].
    pub fn with_sip_transaction_dispatch_priority_burst_max(mut self, max_burst: usize) -> Self {
        self.sip_transaction_dispatch_priority_burst_max = Some(max_burst);
        self
    }

    /// Set the cached INVITE `2xx` retransmission maintenance budget.
    ///
    /// The value is the maximum number of cached INVITE `2xx` responses the
    /// transaction manager may proactively resend per 100 ms tick. Lower values
    /// pace UDP send bursts; higher values clear retransmission backlog faster
    /// when the host send path has capacity. Values below `1` are rejected by
    /// [`Config::validate`].
    pub fn with_sip_invite_2xx_retransmit_max_due_per_tick(
        mut self,
        max_due_per_tick: usize,
    ) -> Self {
        self.sip_invite_2xx_retransmit_max_due_per_tick = Some(max_due_per_tick);
        self
    }

    /// Set transaction-manager ingress worker and queue overrides together.
    pub fn with_sip_transaction_dispatch_config(
        mut self,
        workers: Option<usize>,
        queue_capacity: Option<usize>,
    ) -> Self {
        self.sip_transaction_dispatch_workers = workers;
        self.sip_transaction_dispatch_queue_capacity = queue_capacity;
        self
    }

    /// Set the rvoip-sip-dialog transaction-event dispatch worker count.
    ///
    /// Values above `1` enable keyed sharding of transaction events before
    /// dialog protocol handling. Values below `1` are rejected by
    /// [`Config::validate`].
    pub fn with_sip_dialog_dispatch_workers(mut self, workers: usize) -> Self {
        self.sip_dialog_dispatch_workers = Some(workers);
        self
    }

    /// Set the rvoip-sip-dialog transaction-event dispatch queue capacity.
    ///
    /// `None` uses the dialog max-dialog capacity hint. Values below `1` are
    /// rejected by [`Config::validate`].
    pub fn with_sip_dialog_dispatch_queue_capacity(mut self, capacity: usize) -> Self {
        self.sip_dialog_dispatch_queue_capacity = Some(capacity);
        self
    }

    /// Set rvoip-sip-dialog transaction-event dispatch worker and queue overrides
    /// together.
    pub fn with_sip_dialog_dispatch_config(
        mut self,
        workers: Option<usize>,
        queue_capacity: Option<usize>,
    ) -> Self {
        self.sip_dialog_dispatch_workers = workers;
        self.sip_dialog_dispatch_queue_capacity = queue_capacity;
        self
    }

    /// Set the infra-common global event bus channel capacity.
    ///
    /// The default is `256` ([`Config::DEFAULT_APP_EVENT_CHANNEL_CAPACITY`]); the
    /// `EventCoordinatorConfig` native default of `10000` is overridden by the
    /// unified layer. Values below `1` are rejected by [`Config::validate`].
    pub fn with_global_event_channel_capacity(mut self, capacity: usize) -> Self {
        self.global_event_channel_capacity = capacity;
        self
    }

    /// Set the app-facing event buffering capacity as one knob.
    ///
    /// This sets both [`Config::global_event_channel_capacity`] and
    /// [`Config::session_event_dispatcher_channel_capacity`]. Use the lower
    /// level setters when a deployment needs different capacities for the
    /// global cross-crate broadcast ring and the app-session publish queue.
    pub fn with_app_event_channel_capacity(mut self, capacity: usize) -> Self {
        self.global_event_channel_capacity = capacity;
        self.session_event_dispatcher_channel_capacity = capacity;
        self
    }

    /// Set the app-session event dispatcher worker count.
    ///
    /// Values below `1` are rejected by [`Config::validate`].
    pub fn with_session_event_dispatcher_workers(mut self, workers: usize) -> Self {
        self.session_event_dispatcher_workers = workers;
        self
    }

    /// Set the per-worker app-session event dispatcher queue capacity.
    ///
    /// Values below `1` are rejected by [`Config::validate`].
    pub fn with_session_event_dispatcher_channel_capacity(mut self, capacity: usize) -> Self {
        self.session_event_dispatcher_channel_capacity = capacity;
        self
    }

    /// Enable or disable SIP UDP transport and duplicate-recovery diagnostics.
    pub fn with_sip_udp_diagnostics(mut self, enabled: bool) -> Self {
        self.sip_udp_diagnostics = enabled;
        self
    }

    /// Enable or disable high-cardinality transaction timing diagnostics.
    pub fn with_sip_transaction_timing_diagnostics(mut self, enabled: bool) -> Self {
        self.sip_transaction_timing_diagnostics = enabled;
        self
    }

    /// Enable or disable high-cardinality dialog timing diagnostics.
    pub fn with_sip_dialog_timing_diagnostics(mut self, enabled: bool) -> Self {
        self.sip_dialog_timing_diagnostics = enabled;
        self
    }

    /// Enable or disable media setup/teardown timing diagnostics.
    pub fn with_media_setup_diagnostics(mut self, enabled: bool) -> Self {
        self.media_setup_diagnostics = enabled;
        self
    }

    /// Enable or disable cleanup-stage timing diagnostics.
    pub fn with_cleanup_diagnostics(mut self, enabled: bool) -> Self {
        self.cleanup_diagnostics = enabled;
        self
    }

    /// Enable or disable per-operation cleanup diagnostic event logs.
    pub fn with_cleanup_diagnostic_events(mut self, enabled: bool) -> Self {
        self.cleanup_diagnostic_events = enabled;
        self
    }

    /// Set the RSS growth threshold used by perf soak release gates.
    ///
    /// Compiled only with `perf-tests`; ordinary application builds do not
    /// expose benchmark gate controls.
    #[cfg(feature = "perf-tests")]
    pub fn with_perf_max_rss_growth_mb_per_hr(mut self, limit: f64) -> Self {
        self.perf_max_rss_growth_mb_per_hr = Some(limit);
        self
    }

    /// Enable or disable SRTP negotiation diagnostic log lines.
    pub fn with_srtp_diagnostics(mut self, enabled: bool) -> Self {
        self.srtp_diagnostics = enabled;
        self
    }

    /// Enable or disable RTP packet diagnostic log lines.
    pub fn with_rtp_diagnostics(mut self, enabled: bool) -> Self {
        self.rtp_diagnostics = enabled;
        self
    }

    /// Enable or disable SDP media diagnostic log lines.
    pub fn with_media_sdp_diagnostics(mut self, enabled: bool) -> Self {
        self.media_sdp_diagnostics = enabled;
        self
    }

    /// Configure SIP TLS as a directly reachable Contact listener.
    ///
    /// The UA will both dial outbound TLS and listen on `tls_bind_addr` for
    /// inbound TLS requests sent to its advertised Contact.
    ///
    /// When [`Config::tls_advertised_addr`] is unset it is filled in: with
    /// [`Config::sip_advertised_addr`] set (a public or NAT-mapped address)
    /// the TLS listener is advertised on that IP with `tls_bind_addr`'s
    /// port; otherwise a concrete `tls_bind_addr` is advertised as-is.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip::{Config, SipContactMode, SipTlsMode};
    /// let tls_addr = "0.0.0.0:5061".parse().unwrap();
    /// let config = Config::local("alice", 5060)
    ///     .tls_reachable_contact(tls_addr, "cert.pem", "key.pem");
    /// assert_eq!(config.sip_tls_mode, SipTlsMode::ClientAndServer);
    /// assert_eq!(config.sip_contact_mode, SipContactMode::ReachableContact);
    /// ```
    pub fn tls_reachable_contact(
        mut self,
        tls_bind_addr: SocketAddr,
        cert_path: impl Into<std::path::PathBuf>,
        key_path: impl Into<std::path::PathBuf>,
    ) -> Self {
        self.sip_tls_mode = SipTlsMode::ClientAndServer;
        self.sip_contact_mode = SipContactMode::ReachableContact;
        self.tls_bind_addr = Some(tls_bind_addr);
        if self.tls_advertised_addr.is_none() {
            self.tls_advertised_addr = match self.sip_advertised_addr {
                Some(advertised) if tls_bind_addr.port() != 0 => {
                    Some(SocketAddr::new(advertised.ip(), tls_bind_addr.port()))
                }
                _ if !tls_bind_addr.ip().is_unspecified() => Some(tls_bind_addr),
                _ => None,
            };
        }
        self.tls_cert_path = Some(cert_path.into());
        self.tls_key_path = Some(key_path.into());
        self
    }

    /// Configure how the inbound SIP TLS listener verifies client
    /// certificates.
    ///
    /// `Optional` and `Required` policies must name a PEM client-CA bundle;
    /// [`Config::validate`] rejects incomplete configurations. Use this with
    /// a tenant-bound [`crate::SipListenerAuthPolicy`] mTLS fingerprint map.
    pub fn with_tls_server_client_auth(
        mut self,
        policy: rvoip_sip_transport::transport::tls::TlsServerClientAuthConfig,
    ) -> Self {
        self.tls_server_client_auth = policy;
        self
    }

    /// Configure SIP TLS flow behaviour: receive backpressure, `TCP_NODELAY`
    /// and an optional ingress admission hook. See [`Config::sip_tls_flow`].
    pub fn with_sip_tls_flow(mut self, flow: rvoip_sip_transport::TlsFlowConfig) -> Self {
        self.sip_tls_flow = flow;
        self
    }

    /// Configure the SIP TCP transport's outbound behaviour. See
    /// [`Config::sip_tcp_flow`].
    pub fn with_sip_tcp_flow(mut self, flow: rvoip_sip_transport::TcpFlowConfig) -> Self {
        self.sip_tcp_flow = flow;
        self
    }

    /// Apply one early SIP policy to the coordinator's UDP, TCP and TLS
    /// receive paths. The receiving adapters share its listener ID and counters.
    /// This policy takes precedence over policies supplied in individual stream
    /// flow configs. The other flow settings still apply.
    #[cfg(feature = "sip-policy")]
    pub fn with_sip_ingress_policy(mut self, policy: rvoip_sip_transport::IngressPolicy) -> Self {
        self.sip_ingress_policy = Some(policy);
        self
    }

    /// Bind every SIP TCP and TLS connection this endpoint dials to the
    /// local IP address of the transport that dials it, instead of letting
    /// the kernel pick the source address. TCP uses the IP of
    /// [`Config::bind_addr`]; TLS uses the IP of the TLS listener
    /// ([`Config::tls_bind_addr`], or `bind_addr` when it is unset). Has no
    /// effect for an unspecified address (`0.0.0.0` / `::`). Sets
    /// `bind_outbound_to_local_ip` on both [`Config::sip_tcp_flow`] and
    /// [`Config::sip_tls_flow`], keeping their other settings. Default:
    /// off.
    pub fn with_sip_bind_outbound_to_local_ip(mut self, enabled: bool) -> Self {
        self.sip_tcp_flow = self.sip_tcp_flow.with_bind_outbound_to_local_ip(enabled);
        self.sip_tls_flow = self.sip_tls_flow.with_bind_outbound_to_local_ip(enabled);
        self
    }

    /// Set the largest inbound SIP message, in bytes (start line, headers
    /// and body), that one SIP TCP or TLS connection buffers while waiting
    /// for it to arrive in full. A connection whose next message is
    /// declared or found to be larger is closed and its receive buffer
    /// released. Sets `max_message_bytes` on both [`Config::sip_tcp_flow`]
    /// and [`Config::sip_tls_flow`], keeping their other settings. Default:
    /// [`DEFAULT_MAX_STREAM_MESSAGE_BYTES`](rvoip_sip_transport::DEFAULT_MAX_STREAM_MESSAGE_BYTES)
    /// (1 MiB); pass
    /// [`MAX_SIP_MESSAGE_BYTES`](rvoip_sip_core::framing::MAX_SIP_MESSAGE_BYTES)
    /// for the earlier framing-only ceiling. UDP datagrams and WebSocket
    /// messages keep their own 64 KiB limits and are not affected.
    pub fn with_sip_stream_max_message_bytes(mut self, max_message_bytes: usize) -> Self {
        self.sip_tcp_flow = self.sip_tcp_flow.with_max_message_bytes(max_message_bytes);
        self.sip_tls_flow = self.sip_tls_flow.with_max_message_bytes(max_message_bytes);
        self
    }

    /// Set the trusted record-routing TLS proxies whose accepted connection
    /// carries in-dialog requests. See [`Config::sip_tls_proxy_flow_policies`].
    pub fn with_sip_tls_proxy_flow_policies(
        mut self,
        policies: impl IntoIterator<Item = SipTlsProxyFlowPolicy>,
    ) -> Self {
        self.sip_tls_proxy_flow_policies = policies.into_iter().collect();
        self
    }

    /// Keep in-dialog requests of calls placed over SIP TLS on the INVITE's
    /// verified connection. See [`Config::sip_retain_outbound_tls_flow`].
    pub fn with_sip_retain_outbound_tls_flow(mut self, retain: bool) -> Self {
        self.sip_retain_outbound_tls_flow = retain;
        self
    }

    /// Set the inbound SUBSCRIBE admission and resource policy. See
    /// [`Config::sip_subscription_policy`].
    pub fn with_sip_subscription_policy(mut self, policy: SubscriptionPolicy) -> Self {
        self.sip_subscription_policy = policy;
        self
    }

    /// Require every inbound SIP TLS peer to present a certificate chaining
    /// to `client_ca_path`.
    pub fn require_tls_client_certificate(
        self,
        client_ca_path: impl Into<std::path::PathBuf>,
    ) -> Self {
        self.with_tls_server_client_auth(
            rvoip_sip_transport::transport::tls::TlsServerClientAuthConfig::required(
                client_ca_path,
            ),
        )
    }

    /// Verify an inbound SIP TLS client certificate when one is presented,
    /// while allowing peers without a certificate to use another configured
    /// listener authentication mechanism.
    pub fn verify_optional_tls_client_certificate(
        self,
        client_ca_path: impl Into<std::path::PathBuf>,
    ) -> Self {
        self.with_tls_server_client_auth(
            rvoip_sip_transport::transport::tls::TlsServerClientAuthConfig::optional(
                client_ca_path,
            ),
        )
    }

    /// Configure SIP TLS for RFC 5626 registered-flow reuse.
    ///
    /// No TLS listener certificate/key is required because inbound requests
    /// are expected on the outbound registration flow.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip::{Config, SipContactMode};
    /// let config = Config::local("alice", 5060)
    ///     .tls_registered_flow_rfc5626("urn:uuid:00000000-0000-0000-0000-000000000001");
    /// assert_eq!(config.sip_contact_mode, SipContactMode::RegisteredFlowRfc5626);
    /// assert!(config.sip_outbound_enabled);
    /// ```
    pub fn tls_registered_flow_rfc5626(mut self, sip_instance: impl Into<String>) -> Self {
        self.sip_tls_mode = SipTlsMode::ClientOnly;
        self.sip_contact_mode = SipContactMode::RegisteredFlowRfc5626;
        self.sip_outbound_enabled = true;
        self.sip_instance = Some(sip_instance.into());
        self
    }

    /// Send SIP over WebSocket (RFC 7118) through the server at
    /// `outbound`'s `ws://` or `wss://` URL.
    ///
    /// The WebSocket server is the outbound proxy: registrar, AoR and
    /// request URIs stay SIP URIs. This sets
    /// [`Config::outbound_proxy_uri`] to the URL's route
    /// ([`WebSocketOutbound::proxy_route_uri`](crate::WebSocketOutbound::proxy_route_uri)),
    /// so REGISTER, initial INVITEs and other out-of-dialog requests take the
    /// WebSocket flow; an outbound-only WebSocket transport (no listener) is
    /// added at startup and every request routed to WebSocket reuses one
    /// connection to the URL.
    ///
    /// Per RFC 7118 §5 the client uses a random `<token>.invalid` host,
    /// generated once per coordinator: it is the Via sent-by (no port) of
    /// every request on the WebSocket flow and, unless
    /// [`Config::contact_uri`] is set, the Contact
    /// `sip:<user>@<token>.invalid;transport=ws` (RFC 7118 §5.2 defines only
    /// `transport=ws` for SIP URIs, so `wss://` uses it too). The local bind
    /// address never appears in Via or Contact on that path, and nothing
    /// resolves the `.invalid` host: requests from the server arrive over
    /// the connection.
    ///
    /// Incoming requests arrive over the same connection, so a
    /// [`SipContactMode::ReachableContact`] configuration switches to
    /// [`SipContactMode::RegisteredFlowSymmetric`]; an RFC 5626
    /// configuration (stable [`Config::sip_instance`]) keeps its mode. The
    /// keep-alive interval replaces
    /// [`Config::outbound_keepalive_interval_secs`] (`0` when disabled).
    /// UDP and TCP listeners are unchanged.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip::{Config, SipContactMode, WebSocketOutbound};
    /// let config = Config::local("alice", 5060)
    ///     .with_websocket_outbound(WebSocketOutbound::new("wss://pbx.example.com/ws")?);
    /// assert_eq!(
    ///     config.outbound_proxy_uri.as_deref(),
    ///     Some("sip:pbx.example.com:443;transport=wss;lr")
    /// );
    /// assert_eq!(config.sip_contact_mode, SipContactMode::RegisteredFlowSymmetric);
    /// # Ok::<(), rvoip_sip::SessionError>(())
    /// ```
    pub fn with_websocket_outbound(
        mut self,
        outbound: crate::api::websocket_outbound::WebSocketOutbound,
    ) -> Self {
        self.outbound_proxy_uri = Some(outbound.proxy_route_uri());
        if self.sip_contact_mode == SipContactMode::ReachableContact {
            self.sip_contact_mode = SipContactMode::RegisteredFlowSymmetric;
        }
        self.outbound_keepalive_interval_secs = outbound
            .keepalive()
            .map_or(0, |interval| interval.as_secs().max(1));
        self.websocket_outbound = Some(outbound);
        self
    }

    /// Configure SIP TLS for PBX symmetric-transport registered-flow reuse.
    ///
    /// This mode keeps the registration flow alive but does not require the
    /// registrar to echo RFC 5626 Contact parameters.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip::{Config, SipContactMode};
    /// let config = Config::local("alice", 5060)
    ///     .tls_registered_flow_symmetric("urn:uuid:00000000-0000-0000-0000-000000000001");
    /// assert_eq!(config.sip_contact_mode, SipContactMode::RegisteredFlowSymmetric);
    /// ```
    pub fn tls_registered_flow_symmetric(mut self, sip_instance: impl Into<String>) -> Self {
        self.sip_tls_mode = SipTlsMode::ClientOnly;
        self.sip_contact_mode = SipContactMode::RegisteredFlowSymmetric;
        self.sip_instance = Some(sip_instance.into());
        self
    }

    /// Reject address settings this release cannot honour: mixed address
    /// families and IPv6 zone identifiers.
    ///
    /// Every SIP and media address of one endpoint must belong to one
    /// family. The SIP and RTP sockets are bound to one address each, and a
    /// socket of one family cannot reach the other, so a Via sent-by, a
    /// Contact, or an SDP `c=` of the other family would advertise an
    /// address the endpoint does not listen on. Dual-stack operation
    /// (separate IPv4 and IPv6 listeners) is not supported yet.
    ///
    /// A `SocketAddrV6` with a nonzero scope id (a link-local zone such as
    /// `fe80::1%eth0`) is rejected: the SIP `host` grammar (RFC 3261 §25.1,
    /// RFC 5118) has no zone-identifier syntax — RFC 6874 extends only the
    /// generic URI grammar — so the zone could not be advertised in a Via,
    /// Contact or SIP URI, and SDP (RFC 8866 §5.7) cannot carry it either.
    fn validate_address_family(&self) -> Result<()> {
        let addresses = [
            ("bind_addr", Some(self.bind_addr)),
            ("sip_advertised_addr", self.sip_advertised_addr),
            ("tls_bind_addr", self.tls_bind_addr),
            ("tls_advertised_addr", self.tls_advertised_addr),
            ("media_public_addr", self.media_public_addr),
        ];
        let family_name = |ip: IpAddr| if ip.is_ipv4() { "IPv4" } else { "IPv6" };
        let local_family = family_name(self.local_ip);
        for (name, address) in addresses {
            let Some(address) = address else {
                continue;
            };
            if matches!(address, SocketAddr::V6(v6) if v6.scope_id() != 0) {
                return Err(SessionError::ConfigError(format!(
                    "{name} must not carry an IPv6 zone identifier: SIP hosts (RFC 3261 §25.1, RFC 5118) and SDP addresses (RFC 8866 §5.7) have no zone syntax"
                )));
            }
            let family = family_name(address.ip());
            if family != local_family {
                return Err(SessionError::ConfigError(format!(
                    "{name} is {family} but local_ip is {local_family}: every SIP and media address of an endpoint must use one address family (dual-stack is not supported)"
                )));
            }
        }
        Ok(())
    }

    /// [`Config::uas_capabilities`] as the dialog layer applies it: without
    /// `100rel` when [`Config::use_100rel`] is [`RelUsage::NotSupported`], so
    /// a request that requires it gets 420 (RFC 3262 §4).
    pub(crate) fn effective_uas_capabilities(&self) -> UasCapabilities {
        let mut capabilities = self.uas_capabilities.clone();
        if matches!(self.use_100rel, RelUsage::NotSupported) {
            capabilities
                .supported_extensions
                .retain(|tag| !tag.eq_ignore_ascii_case("100rel"));
        }
        capabilities
    }

    /// Validate the SIP TLS/contact-mode configuration.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip::Config;
    /// let config = Config::local("alice", 5060);
    /// config.validate().unwrap();
    /// ```
    pub fn validate(&self) -> Result<()> {
        let effective_tls_mode = self.effective_tls_mode();

        self.validate_address_family()?;

        if let Some(outbound) = &self.websocket_outbound {
            // The WebSocket client transport only carries requests routed
            // to a `transport=ws|wss` next hop; any other proxy would send
            // them over a transport this endpoint did not open.
            let expected = outbound.transport_param();
            let routed_over_websocket = self.outbound_proxy_uri.as_deref().is_some_and(|uri| {
                let uri = uri.trim().trim_start_matches('<');
                let uri = uri.split(['>', '?']).next().unwrap_or_default();
                uri.split(';').skip(1).any(|param| {
                    param.split_once('=').is_some_and(|(name, value)| {
                        name.trim().eq_ignore_ascii_case("transport")
                            && value.trim().eq_ignore_ascii_case(expected)
                    })
                })
            });
            if !routed_over_websocket {
                return Err(SessionError::ConfigError(format!(
                    "websocket_outbound requires outbound_proxy_uri with transport={expected}; \
                     set it with Config::with_websocket_outbound"
                )));
            }
        }

        if self.sip_tls_proxy_flow_policies.len()
            > rvoip_sip_dialog::api::config::MAX_TLS_PROXY_FLOW_POLICIES
        {
            return Err(SessionError::ConfigError(format!(
                "sip_tls_proxy_flow_policies accepts at most {} entries",
                rvoip_sip_dialog::api::config::MAX_TLS_PROXY_FLOW_POLICIES
            )));
        }
        for policy in &self.sip_tls_proxy_flow_policies {
            policy.validate().map_err(SessionError::ConfigError)?;
        }

        // A peer policy judges the addresses in `c=` and `a=rtcp:`. With ICE
        // the candidates of an SDP would be used too, and nobody judges them.
        if self.dialog_peers.is_some()
            && !matches!(
                self.ice,
                crate::adapters::ice_adapter::SipIcePolicy::Disabled
            )
        {
            return Err(SessionError::ConfigError(
                "dialog_peers can't be combined with ICE: ICE candidates are not held to the peer policy"
                    .to_string(),
            ));
        }

        if let Some(address) = self.sip_advertised_addr {
            if address.ip().is_unspecified() || address.port() == 0 {
                return Err(SessionError::ConfigError(
                    "sip_advertised_addr must have a non-unspecified IP and nonzero port"
                        .to_string(),
                ));
            }
        }
        if let Some(address) = self.tls_advertised_addr {
            if address.ip().is_unspecified() || address.port() == 0 {
                return Err(SessionError::ConfigError(
                    "tls_advertised_addr must have a non-unspecified IP and nonzero port"
                        .to_string(),
                ));
            }
        }
        if self
            .media_quality_interval
            .is_some_and(|every| every.is_zero())
        {
            return Err(SessionError::ConfigError(
                "media_quality_interval must be nonzero; use None to disable it".to_string(),
            ));
        }
        if self
            .media_public_addr
            .is_some_and(|address| address.ip().is_unspecified())
        {
            return Err(SessionError::ConfigError(
                "media_public_addr must not use an unspecified IP".to_string(),
            ));
        }

        let tls_client_auth_enabled = self.tls_server_client_auth.mode
            != rvoip_sip_transport::transport::tls::TlsClientAuthMode::Disabled;
        if tls_client_auth_enabled {
            if !matches!(
                effective_tls_mode,
                SipTlsMode::ServerOnly | SipTlsMode::ClientAndServer
            ) {
                return Err(SessionError::ConfigError(
                    "inbound TLS client-certificate authentication requires a SIP TLS listener"
                        .to_string(),
                ));
            }
            if self
                .tls_server_client_auth
                .client_ca_path
                .as_deref()
                .is_none_or(|path| path.as_os_str().is_empty())
            {
                return Err(SessionError::ConfigError(
                    "inbound TLS client-certificate authentication requires an explicit client CA bundle"
                        .to_string(),
                ));
            }
        }

        if self.tls_cert_path.is_some() ^ self.tls_key_path.is_some() {
            return Err(SessionError::ConfigError(
                "TLS listener certificate and key must be provided together".to_string(),
            ));
        }
        if self.tls_client_cert_path.is_some() ^ self.tls_client_key_path.is_some() {
            return Err(SessionError::ConfigError(
                "TLS client certificate and key must be provided together".to_string(),
            ));
        }
        // RFC 4028 §5: Min-SE MUST NOT be less than 90 seconds, and the
        // interval we propose can be no shorter than the Min-SE we demand.
        #[cfg(feature = "test-hooks")]
        let enforce_floor = !self.session_timer_allow_short_intervals_for_testing;
        #[cfg(not(feature = "test-hooks"))]
        let enforce_floor = true;
        if enforce_floor {
            if self.session_timer_min_se < RFC4028_MIN_SE_FLOOR_SECS {
                return Err(SessionError::ConfigError(format!(
                    "session_timer_min_se must be at least {RFC4028_MIN_SE_FLOOR_SECS} seconds (RFC 4028 §5)"
                )));
            }
            if self
                .session_timer_secs
                .is_some_and(|secs| secs < RFC4028_MIN_SE_FLOOR_SECS)
            {
                return Err(SessionError::ConfigError(format!(
                    "session_timer_secs must be at least {RFC4028_MIN_SE_FLOOR_SECS} seconds (RFC 4028 §5); use None to disable session timers"
                )));
            }
        }
        if self
            .session_timer_secs
            .is_some_and(|secs| secs == 0 || secs < self.session_timer_min_se)
        {
            return Err(SessionError::ConfigError(
                "session_timer_secs must be nonzero and at least session_timer_min_se".to_string(),
            ));
        }
        for target in &self.options_keepalive_targets {
            if target.parse::<rvoip_sip_core::Uri>().is_err() {
                return Err(SessionError::ConfigError(
                    "options_keepalive_targets entries must be valid SIP URIs".to_string(),
                ));
            }
        }
        if self.registration_refresh_jitter_percent > 50 {
            return Err(SessionError::ConfigError(
                "registration_refresh_jitter_percent must be <= 50".to_string(),
            ));
        }
        if self.incoming_call_channel_capacity == 0 {
            return Err(SessionError::ConfigError(
                "incoming_call_channel_capacity must be at least 1".to_string(),
            ));
        }
        if self.state_event_channel_capacity == 0 {
            return Err(SessionError::ConfigError(
                "state_event_channel_capacity must be at least 1".to_string(),
            ));
        }
        if self.sip_transport_channel_capacity == 0 {
            return Err(SessionError::ConfigError(
                "sip_transport_channel_capacity must be at least 1".to_string(),
            ));
        }
        if matches!(self.sip_transport_dispatch_workers, Some(0)) {
            return Err(SessionError::ConfigError(
                "sip_transport_dispatch_workers must be at least 1 when set".to_string(),
            ));
        }
        if let Some(workers) = self.sip_transport_dispatch_workers {
            if workers
                > rvoip_sip_dialog::transaction::transport::MAX_TRANSPORT_EVENT_DISPATCH_WORKERS
            {
                return Err(SessionError::ConfigError(format!(
                    "sip_transport_dispatch_workers must be <= {} when set",
                    rvoip_sip_dialog::transaction::transport::MAX_TRANSPORT_EVENT_DISPATCH_WORKERS
                )));
            }
        }
        if matches!(self.sip_transport_dispatch_queue_capacity, Some(0)) {
            return Err(SessionError::ConfigError(
                "sip_transport_dispatch_queue_capacity must be at least 1 when set".to_string(),
            ));
        }
        if matches!(self.sip_udp_recv_buffer_size, Some(0)) {
            return Err(SessionError::ConfigError(
                "sip_udp_recv_buffer_size must be at least 1 when set".to_string(),
            ));
        }
        if matches!(self.sip_udp_send_buffer_size, Some(0)) {
            return Err(SessionError::ConfigError(
                "sip_udp_send_buffer_size must be at least 1 when set".to_string(),
            ));
        }
        if matches!(self.sip_udp_parse_workers, Some(0)) {
            return Err(SessionError::ConfigError(
                "sip_udp_parse_workers must be at least 1 when set".to_string(),
            ));
        }
        if let Some(workers) = self.sip_udp_parse_workers {
            if workers > rvoip_sip_transport::UdpParseConfig::MAX_WORKERS {
                return Err(SessionError::ConfigError(format!(
                    "sip_udp_parse_workers must be <= {} when set",
                    rvoip_sip_transport::UdpParseConfig::MAX_WORKERS
                )));
            }
        }
        if matches!(self.sip_udp_parse_queue_capacity, Some(0)) {
            return Err(SessionError::ConfigError(
                "sip_udp_parse_queue_capacity must be at least 1 when set".to_string(),
            ));
        }
        if self.transaction_event_channel_capacity == 0 {
            return Err(SessionError::ConfigError(
                "transaction_event_channel_capacity must be at least 1".to_string(),
            ));
        }
        if matches!(self.sip_transaction_dispatch_workers, Some(0)) {
            return Err(SessionError::ConfigError(
                "sip_transaction_dispatch_workers must be at least 1 when set".to_string(),
            ));
        }
        if let Some(workers) = self.sip_transaction_dispatch_workers {
            if workers > rvoip_sip_dialog::transaction::MAX_TRANSACTION_DISPATCH_WORKERS {
                return Err(SessionError::ConfigError(format!(
                    "sip_transaction_dispatch_workers must be <= {} when set",
                    rvoip_sip_dialog::transaction::MAX_TRANSACTION_DISPATCH_WORKERS
                )));
            }
        }
        if matches!(self.sip_transaction_dispatch_queue_capacity, Some(0)) {
            return Err(SessionError::ConfigError(
                "sip_transaction_dispatch_queue_capacity must be at least 1 when set".to_string(),
            ));
        }
        if matches!(self.sip_transaction_command_channel_capacity, Some(0)) {
            return Err(SessionError::ConfigError(
                "sip_transaction_command_channel_capacity must be at least 1 when set".to_string(),
            ));
        }
        if matches!(self.sip_transaction_dispatch_priority_burst_max, Some(0)) {
            return Err(SessionError::ConfigError(
                "sip_transaction_dispatch_priority_burst_max must be at least 1 when set"
                    .to_string(),
            ));
        }
        if matches!(self.sip_invite_2xx_retransmit_max_due_per_tick, Some(0)) {
            return Err(SessionError::ConfigError(
                "sip_invite_2xx_retransmit_max_due_per_tick must be at least 1 when set"
                    .to_string(),
            ));
        }
        if matches!(self.sip_dialog_dispatch_workers, Some(0)) {
            return Err(SessionError::ConfigError(
                "sip_dialog_dispatch_workers must be at least 1 when set".to_string(),
            ));
        }
        if let Some(workers) = self.sip_dialog_dispatch_workers {
            if workers > rvoip_sip_dialog::manager::MAX_DIALOG_EVENT_DISPATCH_WORKERS {
                return Err(SessionError::ConfigError(format!(
                    "sip_dialog_dispatch_workers must be <= {} when set",
                    rvoip_sip_dialog::manager::MAX_DIALOG_EVENT_DISPATCH_WORKERS
                )));
            }
        }
        if matches!(self.sip_dialog_dispatch_queue_capacity, Some(0)) {
            return Err(SessionError::ConfigError(
                "sip_dialog_dispatch_queue_capacity must be at least 1 when set".to_string(),
            ));
        }
        if self.global_event_channel_capacity == 0 {
            return Err(SessionError::ConfigError(
                "global_event_channel_capacity must be at least 1".to_string(),
            ));
        }
        if self.session_event_dispatcher_workers == 0 {
            return Err(SessionError::ConfigError(
                "session_event_dispatcher_workers must be at least 1".to_string(),
            ));
        }
        if self.session_event_dispatcher_channel_capacity == 0 {
            return Err(SessionError::ConfigError(
                "session_event_dispatcher_channel_capacity must be at least 1".to_string(),
            ));
        }
        if matches!(self.server_call_capacity, Some(0)) {
            return Err(SessionError::ConfigError(
                "server_call_capacity must be at least 1 when set".to_string(),
            ));
        }
        self.session_cleanup.validate()?;
        if let Some(calls) = self.sip_adapter_call_capacity {
            if calls == 0 || calls > Self::MAX_SIP_ADAPTER_CALL_CAPACITY {
                return Err(SessionError::ConfigError(format!(
                    "sip_adapter_call_capacity must be between 1 and {} when set",
                    Self::MAX_SIP_ADAPTER_CALL_CAPACITY
                )));
            }
        }
        if matches!(self.server_retained_lifecycle_capacity, Some(0)) {
            return Err(SessionError::ConfigError(
                "server_retained_lifecycle_capacity must be at least 1 when set".to_string(),
            ));
        }
        match (
            self.server_call_capacity,
            self.server_retained_lifecycle_capacity,
        ) {
            (None, Some(_)) => {
                return Err(SessionError::ConfigError(
                    "server_retained_lifecycle_capacity requires server_call_capacity".to_string(),
                ));
            }
            (Some(active), Some(retained)) if retained < active => {
                return Err(SessionError::ConfigError(format!(
                    "server_retained_lifecycle_capacity ({retained}) must be >= server_call_capacity ({active})"
                )));
            }
            (None, None) | (Some(_), None) | (Some(_), Some(_)) => {}
        }
        if matches!(self.server_call_admission_limit, Some(0)) {
            return Err(SessionError::ConfigError(
                "server_call_admission_limit must be at least 1 when set".to_string(),
            ));
        }
        if matches!(self.server_call_admission_soft_limit, Some(0)) {
            return Err(SessionError::ConfigError(
                "server_call_admission_soft_limit must be at least 1 when set".to_string(),
            ));
        }
        if let (Some(soft), Some(hard)) = (
            self.server_call_admission_soft_limit,
            self.server_call_admission_limit,
        ) {
            if soft > hard {
                return Err(SessionError::ConfigError(format!(
                    "server_call_admission_soft_limit ({soft}) must be <= server_call_admission_limit ({hard})"
                )));
            }
        }
        if matches!(self.server_call_admission_pacing_delay_ms, Some(0)) {
            return Err(SessionError::ConfigError(
                "server_call_admission_pacing_delay_ms must be at least 1 when set".to_string(),
            ));
        }
        if matches!(self.server_overload_retry_after_secs, Some(0)) {
            return Err(SessionError::ConfigError(
                "server_overload_retry_after_secs must be at least 1 when set".to_string(),
            ));
        }
        if matches!(self.media_session_capacity, Some(0)) {
            return Err(SessionError::ConfigError(
                "media_session_capacity must be at least 1 when set".to_string(),
            ));
        }
        if matches!(self.media_port_capacity, Some(0)) {
            return Err(SessionError::ConfigError(
                "media_port_capacity must be at least 1 when set".to_string(),
            ));
        }
        if self.rtp_session_buffer_config.sender_channel_capacity == 0 {
            return Err(SessionError::ConfigError(
                "rtp_session_buffer_config.sender_channel_capacity must be at least 1".to_string(),
            ));
        }
        if self.rtp_session_buffer_config.receiver_channel_capacity == 0 {
            return Err(SessionError::ConfigError(
                "rtp_session_buffer_config.receiver_channel_capacity must be at least 1"
                    .to_string(),
            ));
        }
        if self.rtp_session_buffer_config.event_channel_capacity == 0 {
            return Err(SessionError::ConfigError(
                "rtp_session_buffer_config.event_channel_capacity must be at least 1".to_string(),
            ));
        }
        if let Some(media_runtime) = &self.media_runtime {
            media_runtime
                .validate()
                .map_err(|error| SessionError::ConfigError(format!("media_runtime: {error}")))?;
        }
        if let Some(media_executor) = &self.media_executor {
            media_executor
                .validate()
                .map_err(|error| SessionError::ConfigError(format!("media_executor: {error}")))?;
        }
        if self.rtp_transport_buffer_config.event_channel_capacity == 0 {
            return Err(SessionError::ConfigError(
                "rtp_transport_buffer_config.event_channel_capacity must be at least 1".to_string(),
            ));
        }
        if self.rtp_transport_buffer_config.recv_buffer_size == 0 {
            return Err(SessionError::ConfigError(
                "rtp_transport_buffer_config.recv_buffer_size must be at least 1".to_string(),
            ));
        }
        if self.rtp_transport_buffer_config.rtcp_recv_buffer_size == 0 {
            return Err(SessionError::ConfigError(
                "rtp_transport_buffer_config.rtcp_recv_buffer_size must be at least 1".to_string(),
            ));
        }
        if self
            .media_session_controller_config
            .audio_frame_pool
            .sample_rate
            == 0
        {
            return Err(SessionError::ConfigError(
                "media_session_controller_config.audio_frame_pool.sample_rate must be at least 1"
                    .to_string(),
            ));
        }
        if self
            .media_session_controller_config
            .audio_frame_pool
            .channels
            == 0
        {
            return Err(SessionError::ConfigError(
                "media_session_controller_config.audio_frame_pool.channels must be at least 1"
                    .to_string(),
            ));
        }
        if self
            .media_session_controller_config
            .audio_frame_pool
            .samples_per_frame
            == 0
        {
            return Err(SessionError::ConfigError(
                "media_session_controller_config.audio_frame_pool.samples_per_frame must be at least 1"
                    .to_string(),
            ));
        }
        if self.media_session_controller_config.rtp_buffer_size == 0 {
            return Err(SessionError::ConfigError(
                "media_session_controller_config.rtp_buffer_size must be at least 1".to_string(),
            ));
        }
        if self.media_session_controller_config.rtp_buffer_max_count == 0 {
            return Err(SessionError::ConfigError(
                "media_session_controller_config.rtp_buffer_max_count must be at least 1"
                    .to_string(),
            ));
        }
        if self
            .media_session_controller_config
            .rtp_buffer_initial_count
            > self.media_session_controller_config.rtp_buffer_max_count
        {
            return Err(SessionError::ConfigError(
                "media_session_controller_config.rtp_buffer_initial_count must be <= rtp_buffer_max_count"
                    .to_string(),
            ));
        }
        #[cfg(feature = "perf-tests")]
        if let Some(limit) = self.perf_max_rss_growth_mb_per_hr {
            if !limit.is_finite() || limit <= 0.0 {
                return Err(SessionError::ConfigError(
                    "perf_max_rss_growth_mb_per_hr must be finite and greater than 0".to_string(),
                ));
            }
        }
        if self.media_port_start < MIN_PORT {
            return Err(SessionError::ConfigError(format!(
                "media_port_start must be >= {}",
                MIN_PORT
            )));
        }
        if self.media_port_start > self.media_port_end {
            return Err(SessionError::ConfigError(
                "media_port_start must be <= media_port_end".to_string(),
            ));
        }
        if let Some(capacity) = self.media_port_capacity {
            let available = self.media_port_end as usize - self.media_port_start as usize + 1;
            if available < capacity {
                return Err(SessionError::ConfigError(format!(
                    "media port range {}-{} provides {} ports, below requested media_port_capacity {}",
                    self.media_port_start, self.media_port_end, available, capacity
                )));
            }
        }
        if let MediaMode::SignalingOnly { sdp_rtp_port: 0 } = self.media_mode {
            return Err(SessionError::ConfigError(
                "signaling-only media SDP RTP port must be at least 1".to_string(),
            ));
        }
        validate_beta_media_codecs(&self.offered_codecs, self.comfort_noise_enabled)?;
        if self.srtp_required && !self.offer_srtp {
            return Err(SessionError::ConfigError(
                "srtp_required=true requires offer_srtp=true".to_string(),
            ));
        }
        if self.offer_srtp
            && self.srtp_keying == SrtpKeyingMode::DtlsSrtp
            && !cfg!(feature = "dtls-srtp")
        {
            return Err(SessionError::ConfigError(
                "DTLS-SRTP requires the rvoip-sip dtls-srtp Cargo feature".to_string(),
            ));
        }
        if self.offer_srtp
            && self.srtp_keying == SrtpKeyingMode::DtlsSrtp
            && matches!(self.media_mode, MediaMode::SignalingOnly { .. })
        {
            return Err(SessionError::ConfigError(
                "DTLS-SRTP requires enabled media so the handshake and fingerprint check remain owned by RVoIP"
                    .to_string(),
            ));
        }
        if self.offer_srtp && self.srtp_offered_suites.is_empty() {
            return Err(SessionError::ConfigError(
                "offer_srtp=true requires at least one srtp_offered_suites entry".to_string(),
            ));
        }
        if self.offer_srtp
            && self.srtp_keying == SrtpKeyingMode::DtlsSrtp
            && self.srtp_offered_suites.iter().any(|suite| {
                !matches!(
                    suite,
                    CryptoSuite::AesCm128HmacSha1_80 | CryptoSuite::AesCm128HmacSha1_32
                )
            })
        {
            return Err(SessionError::ConfigError(
                "DTLS-SRTP supports only AES_CM_128_HMAC_SHA1_80 and AES_CM_128_HMAC_SHA1_32"
                    .to_string(),
            ));
        }
        if matches!(
            effective_tls_mode,
            SipTlsMode::ServerOnly | SipTlsMode::ClientAndServer
        ) && (self.tls_cert_path.is_none() || self.tls_key_path.is_none())
        {
            return Err(SessionError::ConfigError(
                "SIP TLS listener modes require tls_cert_path and tls_key_path".to_string(),
            ));
        }

        match self.sip_contact_mode {
            SipContactMode::ReachableContact => match effective_tls_mode {
                SipTlsMode::Disabled => {}
                SipTlsMode::ClientOnly => {
                    if self.contact_uri.is_none() {
                        return Err(SessionError::ConfigError(
                            "reachable TLS Contact mode with ClientOnly requires an explicit external contact_uri".to_string(),
                        ));
                    }
                }
                SipTlsMode::ServerOnly | SipTlsMode::ClientAndServer => {
                    if self.tls_bind_addr.is_none() {
                        return Err(SessionError::ConfigError(
                            "reachable TLS Contact mode requires tls_bind_addr".to_string(),
                        ));
                    }
                    if self.tls_cert_path.is_none() || self.tls_key_path.is_none() {
                        return Err(SessionError::ConfigError(
                            "reachable TLS Contact mode requires tls_cert_path and tls_key_path"
                                .to_string(),
                        ));
                    }
                }
            },
            SipContactMode::RegisteredFlowRfc5626 => {
                if self.websocket_outbound.is_none()
                    && !matches!(
                        effective_tls_mode,
                        SipTlsMode::ClientOnly | SipTlsMode::ClientAndServer
                    )
                {
                    return Err(SessionError::ConfigError(
                        "RFC 5626 registered-flow mode requires SIP TLS ClientOnly or ClientAndServer".to_string(),
                    ));
                }
                if !self.sip_outbound_enabled {
                    return Err(SessionError::ConfigError(
                        "RFC 5626 registered-flow mode requires sip_outbound_enabled=true"
                            .to_string(),
                    ));
                }
                if self
                    .sip_instance
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .is_none()
                {
                    return Err(SessionError::ConfigError(
                        "RFC 5626 registered-flow mode requires a stable sip_instance URN"
                            .to_string(),
                    ));
                }
            }
            SipContactMode::RegisteredFlowSymmetric => {
                if self.websocket_outbound.is_none()
                    && !matches!(
                        effective_tls_mode,
                        SipTlsMode::ClientOnly | SipTlsMode::ClientAndServer
                    )
                {
                    return Err(SessionError::ConfigError(
                        "symmetric registered-flow mode requires SIP TLS ClientOnly or ClientAndServer".to_string(),
                    ));
                }
            }
        }

        // SIP_API_DESIGN_2 §7.4 — auto_emit_extra_headers stack-managed
        // rejection. The state machine's auto-emit paths can't route
        // through `HeaderPolicy::validate_outbound` (there's no
        // builder), so we hard-fail at Config-construction time when
        // an application stages a name that would desync the dialog
        // or transaction.
        for header in &self.auto_emit_extra_headers {
            if crate::api::headers::policy::forbidden_for_carry_through(&header.name()) {
                return Err(SessionError::ConfigError(format!(
                    "Config.auto_emit_extra_headers contains stack-managed header {:?} \
                     (Call-ID / CSeq / Via / Max-Forwards / Content-Length / Record-Route / \
                     Route are owned by the dialog/transaction layer)",
                    header.name()
                )));
            }
        }

        Ok(())
    }

    fn effective_tls_mode(&self) -> SipTlsMode {
        if self.sip_tls_mode == SipTlsMode::Disabled
            && self.tls_cert_path.is_some()
            && self.tls_key_path.is_some()
        {
            SipTlsMode::ClientAndServer
        } else {
            self.sip_tls_mode
        }
    }
}

fn validate_beta_media_codecs(offered_codecs: &[u8], comfort_noise_enabled: bool) -> Result<()> {
    if offered_codecs.is_empty() {
        return Err(SessionError::ConfigError(
            "offered_codecs must include at least one beta-supported audio codec".to_string(),
        ));
    }

    let base_payloads = match (cfg!(feature = "g729"), cfg!(feature = "opus")) {
        (true, true) => "0, 8, 18, 111, 101, and 13 when comfort_noise_enabled=true",
        (true, false) => "0, 8, 18, 101, and 13 when comfort_noise_enabled=true",
        (false, true) => "0, 8, 111, 101, and 13 when comfort_noise_enabled=true",
        (false, false) => "0, 8, 101, and 13 when comfort_noise_enabled=true",
    };
    let supported_payloads = match (cfg!(feature = "amr-wb"), cfg!(feature = "amr-nb")) {
        (true, true) => format!("{base_payloads}, plus 104/105 (AMR-WB) and 106/107 (AMR-NB)"),
        (true, false) => format!("{base_payloads}, plus 104/105 (AMR-WB)"),
        (false, true) => format!("{base_payloads}, plus 106/107 (AMR-NB)"),
        (false, false) => base_payloads.to_string(),
    };
    let supported_payloads =
        format!("{supported_payloads}, plus 120/121 (wideband G.711 PCMA/PCMU at 16 kHz)");
    let mut has_audio = false;
    let mut seen = std::collections::BTreeSet::new();
    for &pt in offered_codecs {
        if !seen.insert(pt) {
            return Err(SessionError::ConfigError(format!(
                "offered_codecs contains duplicate payload type {}",
                pt
            )));
        }

        match pt {
            0 | 8 => has_audio = true,
            // Wideband G.711; see `adapters/media_adapter.rs`.
            120 | 121 => has_audio = true,
            18 => {
                #[cfg(feature = "g729")]
                {
                    has_audio = true;
                }
                #[cfg(not(feature = "g729"))]
                {
                    return Err(SessionError::ConfigError(
                        "payload type 18 requires the rvoip-sip `g729` feature".to_string(),
                    ));
                }
            }
            111 => {
                #[cfg(feature = "opus")]
                {
                    has_audio = true;
                }
                #[cfg(not(feature = "opus"))]
                {
                    return Err(SessionError::ConfigError(
                        "payload type 111 requires the rvoip-sip `opus` feature".to_string(),
                    ));
                }
            }
            // AMR, on the payload types this stack assigns in
            // `adapters/media_adapter.rs`: 104/105 are AMR-WB
            // (bandwidth-efficient / octet-aligned) and 106/107 are AMR-NB.
            //
            // Everything below this validation already handled them — the
            // offer builder emits their rtpmap and fmtp, the answerer
            // resolves them from `a=rtpmap`, and media-core builds an
            // `AmrAdapter` for each — but the gate here had no arm for
            // them, so the whole path was unreachable from `Config` and
            // every AMR offer was rejected before a socket was opened.
            104 | 105 => {
                #[cfg(feature = "amr-wb")]
                {
                    has_audio = true;
                }
                #[cfg(not(feature = "amr-wb"))]
                {
                    return Err(SessionError::ConfigError(
                        "payload types 104/105 require the rvoip-sip `amr-wb` feature".to_string(),
                    ));
                }
            }
            106 | 107 => {
                #[cfg(feature = "amr-nb")]
                {
                    has_audio = true;
                }
                #[cfg(not(feature = "amr-nb"))]
                {
                    return Err(SessionError::ConfigError(
                        "payload types 106/107 require the rvoip-sip `amr-nb` feature".to_string(),
                    ));
                }
            }
            101 => {}
            13 if comfort_noise_enabled => {}
            13 => {
                return Err(SessionError::ConfigError(
                    "payload type 13 requires comfort_noise_enabled=true".to_string(),
                ));
            }
            unsupported => {
                return Err(SessionError::ConfigError(format!(
                    "payload type {} is not beta-supported for full media; supported payloads are {}",
                    unsupported, supported_payloads
                )));
            }
        }
    }

    if !has_audio {
        return Err(SessionError::ConfigError(
            match (cfg!(feature = "g729"), cfg!(feature = "opus")) {
                (true, true) => "offered_codecs must include PCMU (0), PCMA (8), G.729 (18), or Opus (111) for beta full-media support",
                (true, false) => "offered_codecs must include PCMU (0), PCMA (8), or G.729 (18) for beta full-media support",
                (false, true) => "offered_codecs must include PCMU (0), PCMA (8), or Opus (111) for beta full-media support",
                (false, false) => "offered_codecs must include PCMU (0) or PCMA (8) for beta full-media support",
            }
            .to_string(),
        ));
    }

    Ok(())
}

impl Default for Config {
    fn default() -> Self {
        Config::local("user", 5060)
    }
}

#[cfg(test)]
mod config_tests {
    use super::{
        complete_established_bye_dispatch, exact_terminal_completion_result,
        run_bounded_exact_response_batch, Config, ExactResponseRegistration,
        ExactResponseRetryCause, OobAuthRetry, PendingExactResponseRegistry, Registration,
        RegistrationHandle, RegistrationInfo, RegistrationStatus, SetupTeardownDeadline,
        SetupTeardownDeadlineQueue, SetupTeardownDeadlineScheduler, SetupTeardownWatchdogKind,
        UnifiedCoordinator, EXACT_RESPONSE_MAX_RETRIES, EXACT_RESPONSE_RETRY_DELAY,
        EXACT_RESPONSE_SLOW_RETRY_DELAY, SETUP_TEARDOWN_TIMEOUT_CONCURRENCY,
    };
    use crate::api::events::Event;
    use crate::api::handle::CallId;
    use crate::api::incoming::ExactResponseObligation;
    use crate::api::lifecycle::{ExactTerminalClaim, ExactTerminalCompletion};
    use crate::api::trace_redactor::{RedactionDecision, TraceRedactor};
    use crate::errors::SessionError;
    use crate::session_store::SessionStore;
    use crate::state_table::types::{Role, SessionId};
    use crate::types::CallState;
    use rvoip_infra_common::events::coordinator::CrossCrateEventHandler;
    use rvoip_infra_common::events::cross_crate::{DialogToSessionEvent, RvoipCrossCrateEvent};
    use rvoip_sip_core::types::headers::HeaderName;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    struct CanaryTracePolicy(&'static str);

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn production_registration_start_receives_one_typed_request_without_bus_copy() {
        let coordinator = UnifiedCoordinator::new(Config::local("registration-ingress", 0))
            .await
            .expect("start registration ingress coordinator");
        let mut observer = coordinator
            .global_coordinator
            .subscribe("dialog_to_session")
            .await
            .unwrap();
        let mut events = coordinator.events().await.unwrap();
        let subscriptions_before = coordinator
            .global_coordinator
            .stats()
            .await
            .active_subscriptions;
        let registrar = coordinator
            .start_registration_server("registrar.example", std::collections::HashMap::new())
            .await
            .expect("install registration adapter");
        assert_eq!(
            coordinator
                .global_coordinator
                .stats()
                .await
                .active_subscriptions,
            subscriptions_before,
            "production registration start subscribed to dialog_to_session"
        );

        let event = RvoipCrossCrateEvent::DialogToSession(DialogToSessionEvent::IncomingRegister {
            transaction_id: "registration-ingress:REGISTER:server".to_string(),
            from_uri: "sip:alice@registrar.example".to_string(),
            to_uri: "sip:alice@registrar.example".to_string(),
            contact_uri: "sip:alice@127.0.0.1:5060".to_string(),
            expires: 300,
            authorization: None,
            call_id: "registration-ingress@example.invalid".to_string(),
            raw_request: None,
            transport: None,
        });
        let dispatched = coordinator
            .global_coordinator
            .dispatch_authoritative_handler(Arc::new(event))
            .await
            .unwrap_or(false);
        // The built-in registrar may reject an unauthenticated synthetic
        // request, but the typed observation must still be projected exactly
        // once through the installed handler.
        let _ = dispatched;
        let projected = tokio::time::timeout(Duration::from_secs(1), events.next())
            .await
            .expect("installed registrar did not process the typed request")
            .expect("registration observation stream closed unexpectedly");
        match projected {
            crate::api::events::Event::IncomingRegister { register } => {
                assert_eq!(
                    register.transaction_id,
                    "registration-ingress:REGISTER:server"
                );
                assert_eq!(register.from_uri, "sip:alice@registrar.example");
            }
            other => panic!("unexpected registration observation: {other:?}"),
        }
        assert!(matches!(
            observer.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));

        registrar.shutdown().await.unwrap();
        coordinator
            .shutdown_gracefully(Some(Duration::ZERO))
            .await
            .unwrap();
        coordinator.global_coordinator.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn configured_ice_prflx_cap_reaches_the_media_adapter() {
        let mut config = Config::local("ice-prflx-cap", 0);
        assert_eq!(
            config.ice_max_peer_reflexive_candidates,
            rvoip_ice_core::DEFAULT_MAX_PEER_REFLEXIVE_CANDIDATES
        );
        config.ice = crate::adapters::ice_adapter::SipIcePolicy::Full;
        config.ice_max_peer_reflexive_candidates = 7;
        let coordinator = UnifiedCoordinator::new(config)
            .await
            .expect("start ice prflx cap fixture");
        assert_eq!(
            coordinator
                .media_adapter
                .ice_max_peer_reflexive_candidates(),
            7
        );
        coordinator
            .shutdown_gracefully(Some(Duration::ZERO))
            .await
            .expect("shutdown ice prflx cap fixture");
        coordinator.global_coordinator.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn standalone_terminal_handler_releases_without_coordinator_backreference() {
        let coordinator = UnifiedCoordinator::new(Config::local("standalone-terminal-owner", 0))
            .await
            .expect("start standalone terminal fixture");
        let store = Arc::clone(&coordinator.helpers.state_machine.store);
        let session_id = SessionId::from("standalone-terminal-session");
        let created = store
            .create_session(session_id.clone(), Role::UAC, false)
            .await
            .expect("create standalone terminal session");
        let handle = created
            .lifecycle_handle
            .expect("capture standalone terminal lifetime");
        store
            .update_session_exact_with(&handle, None, |session| {
                session.call_state = CallState::Active;
            })
            .expect("place standalone terminal session in Active");
        let mut events = coordinator.events().await.expect("subscribe app events");

        let handler = crate::adapters::SessionCrossCrateEventHandler::new(
            Arc::clone(&coordinator.helpers.state_machine),
            Arc::clone(&coordinator.global_coordinator),
            Arc::clone(&coordinator.dialog_adapter),
            Arc::clone(&coordinator.media_adapter),
            Arc::clone(&coordinator.session_registry),
        );
        handler
            .handle(Arc::new(RvoipCrossCrateEvent::DialogToSession(
                DialogToSessionEvent::CallStateChanged {
                    session_id: session_id.0.clone(),
                    new_state: rvoip_infra_common::events::cross_crate::CallState::Terminated,
                    reason: Some("lower dialog observation".to_string()),
                },
            )))
            .await
            .expect("observational terminal state was accepted");
        assert_eq!(
            store
                .get_session_snapshot_exact(&handle)
                .expect("observation retained exact session")
                .call_state,
            CallState::Active,
            "observational terminal state committed the lifecycle"
        );
        let premature = tokio::time::timeout(Duration::from_millis(75), async {
            loop {
                match events.next().await {
                    Some(Event::CallEnded { call_id, .. } | Event::CallCancelled { call_id })
                        if call_id == session_id =>
                    {
                        return Some(());
                    }
                    Some(_) => {}
                    None => return None,
                }
            }
        })
        .await;
        assert!(
            !matches!(premature, Ok(Some(_))),
            "observational terminal state projected an app terminal event"
        );
        handler
            .handle(Arc::new(RvoipCrossCrateEvent::DialogToSession(
                DialogToSessionEvent::CallTerminated {
                    session_id: session_id.0.clone(),
                    reason:
                        rvoip_infra_common::events::cross_crate::TerminationReason::RemoteHangup,
                },
            )))
            .await
            .expect("standalone handler accepted terminal event");

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match events.next().await {
                    Some(Event::CallEnded { call_id, .. }) if call_id == session_id => break,
                    Some(Event::CallCancelled { call_id }) if call_id == session_id => {
                        panic!("ordinary DialogTerminated projected CallCancelled")
                    }
                    Some(_) => {}
                    None => panic!("app event stream closed before CallEnded"),
                }
            }
        })
        .await
        .expect("committed termination did not publish CallEnded");

        tokio::time::timeout(Duration::from_secs(2), async {
            while store.lifecycle_handle(&session_id).is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("standalone terminal task released exact session");

        let duplicate = tokio::time::timeout(Duration::from_millis(150), async {
            loop {
                match events.next().await {
                    Some(Event::CallEnded { call_id, .. } | Event::CallCancelled { call_id })
                        if call_id == session_id =>
                    {
                        return Some(());
                    }
                    Some(_) => {}
                    None => return None,
                }
            }
        })
        .await;
        assert!(
            !matches!(duplicate, Ok(Some(_))),
            "committed termination projected more than one terminal app event"
        );
        drop(handler);

        coordinator
            .shutdown_gracefully(Some(Duration::ZERO))
            .await
            .expect("shutdown standalone terminal fixture");
        coordinator.global_coordinator.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn invalid_dialog_termination_retains_exact_session_without_app_terminal() {
        let coordinator = UnifiedCoordinator::new(Config::local("invalid-terminal-owner", 0))
            .await
            .expect("start invalid terminal fixture");
        let store = Arc::clone(&coordinator.helpers.state_machine.store);
        let session_id = SessionId::from("invalid-terminal-session");
        let created = store
            .create_session(session_id.clone(), Role::UAC, false)
            .await
            .expect("create invalid terminal session");
        let handle = created
            .lifecycle_handle
            .expect("capture invalid terminal lifetime");
        let mut events = coordinator.events().await.expect("subscribe app events");
        let handler = crate::adapters::SessionCrossCrateEventHandler::new(
            Arc::clone(&coordinator.helpers.state_machine),
            Arc::clone(&coordinator.global_coordinator),
            Arc::clone(&coordinator.dialog_adapter),
            Arc::clone(&coordinator.media_adapter),
            Arc::clone(&coordinator.session_registry),
        );

        let error = handler
            .handle(Arc::new(RvoipCrossCrateEvent::DialogToSession(
                DialogToSessionEvent::CallTerminated {
                    session_id: session_id.0.clone(),
                    reason:
                        rvoip_infra_common::events::cross_crate::TerminationReason::RemoteHangup,
                },
            )))
            .await
            .expect_err("Idle has no DialogTerminated YAML transition");
        assert!(matches!(
            error.downcast_ref::<SessionError>(),
            Some(SessionError::InvalidTransition(detail))
                if detail.contains("had no YAML transition")
        ));
        assert!(
            store.get_session_snapshot_exact(&handle).is_ok(),
            "invalid termination released the exact session"
        );

        let terminal = tokio::time::timeout(Duration::from_millis(150), async {
            loop {
                match events.next().await {
                    Some(Event::CallEnded { call_id, .. } | Event::CallCancelled { call_id })
                        if call_id == session_id =>
                    {
                        return Some(());
                    }
                    Some(_) => {}
                    None => return None,
                }
            }
        })
        .await;
        assert!(
            !matches!(terminal, Ok(Some(_))),
            "invalid termination projected an app terminal event"
        );
        drop(handler);
        store
            .remove_session_exact(&handle)
            .await
            .expect("clean up retained invalid terminal fixture");

        coordinator
            .shutdown_gracefully(Some(Duration::ZERO))
            .await
            .expect("shutdown invalid terminal fixture");
        coordinator.global_coordinator.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn late_answer_cancellation_requires_committed_uac_yaml_outcome() {
        let coordinator = UnifiedCoordinator::new(Config::local("cancel-terminal-owner", 0))
            .await
            .expect("start cancellation terminal fixture");
        let store = Arc::clone(&coordinator.helpers.state_machine.store);
        let handler = crate::adapters::SessionCrossCrateEventHandler::new(
            Arc::clone(&coordinator.helpers.state_machine),
            Arc::clone(&coordinator.global_coordinator),
            Arc::clone(&coordinator.dialog_adapter),
            Arc::clone(&coordinator.media_adapter),
            Arc::clone(&coordinator.session_registry),
        );
        let mut events = coordinator.events().await.expect("subscribe app events");

        let cancelled_id = SessionId::from("committed-cancel-terminal");
        let cancelled = store
            .create_session(cancelled_id.clone(), Role::UAC, false)
            .await
            .expect("create committed cancellation session");
        let cancelled_handle = cancelled
            .lifecycle_handle
            .expect("capture committed cancellation lifetime");
        store
            .update_session_exact_with(&cancelled_handle, None, |session| {
                session.call_state = CallState::Cancelling;
            })
            .expect("place UAC cancellation in Cancelling");
        handler
            .handle(Arc::new(RvoipCrossCrateEvent::DialogToSession(
                DialogToSessionEvent::CallTerminated {
                    session_id: cancelled_id.0.clone(),
                    reason: rvoip_infra_common::events::cross_crate::TerminationReason::LocalHangup,
                },
            )))
            .await
            .expect("UAC Cancelling committed its terminal YAML outcome");

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match events.next().await {
                    Some(Event::CallCancelled { call_id }) if call_id == cancelled_id => break,
                    Some(Event::CallEnded { call_id, .. }) if call_id == cancelled_id => {
                        panic!("committed cancellation projected CallEnded")
                    }
                    Some(_) => {}
                    None => panic!("app event stream closed before CallCancelled"),
                }
            }
        })
        .await
        .expect("committed cancellation did not publish CallCancelled");
        tokio::time::timeout(Duration::from_secs(2), async {
            while store.lifecycle_handle(&cancelled_id).is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("committed cancellation did not release its exact session");

        let rejected_id = SessionId::from("rejected-uas-cancel-terminal");
        let rejected = store
            .create_session(rejected_id.clone(), Role::UAS, false)
            .await
            .expect("create rejected cancellation session");
        let rejected_handle = rejected
            .lifecycle_handle
            .expect("capture rejected cancellation lifetime");
        store
            .update_session_exact_with(&rejected_handle, None, |session| {
                session.call_state = CallState::Cancelling;
            })
            .expect("place UAS cancellation in Cancelling");
        handler
            .handle(Arc::new(RvoipCrossCrateEvent::DialogToSession(
                DialogToSessionEvent::CallTerminated {
                    session_id: rejected_id.0.clone(),
                    reason: rvoip_infra_common::events::cross_crate::TerminationReason::LocalHangup,
                },
            )))
            .await
            .expect_err("UAS Cancelling has no late-answer cancellation YAML row");
        assert!(
            store.get_session_snapshot_exact(&rejected_handle).is_ok(),
            "uncommitted cancellation released its exact session"
        );

        let terminal = tokio::time::timeout(Duration::from_millis(150), async {
            loop {
                match events.next().await {
                    Some(Event::CallEnded { call_id, .. } | Event::CallCancelled { call_id })
                        if call_id == rejected_id =>
                    {
                        return Some(());
                    }
                    Some(_) => {}
                    None => return None,
                }
            }
        })
        .await;
        assert!(
            !matches!(terminal, Ok(Some(_))),
            "uncommitted cancellation projected an app terminal event"
        );
        drop(handler);
        store
            .remove_session_exact(&rejected_handle)
            .await
            .expect("clean up retained rejected cancellation fixture");

        coordinator
            .shutdown_gracefully(Some(Duration::ZERO))
            .await
            .expect("shutdown cancellation terminal fixture");
        coordinator.global_coordinator.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn graceful_shutdown_drains_terminal_child_admitted_by_retained_parent() {
        let coordinator = UnifiedCoordinator::new(Config::local("terminal-child-drain", 0))
            .await
            .expect("start terminal child drain coordinator");
        let retained = Arc::clone(&coordinator.setup_teardown_scheduler.tasks);
        let (parent_started_tx, parent_started_rx) = tokio::sync::oneshot::channel();
        let (allow_child_tx, allow_child_rx) = tokio::sync::oneshot::channel();
        let (child_started_tx, child_started_rx) = tokio::sync::oneshot::channel();
        let (release_child_tx, release_child_rx) = tokio::sync::oneshot::channel();
        let parent_retained = Arc::clone(&retained);
        assert!(retained.spawn(async move {
            let _ = parent_started_tx.send(());
            let _ = allow_child_rx.await;
            assert!(parent_retained.spawn_or_child(async move {
                let _ = child_started_tx.send(());
                let _ = release_child_rx.await;
            }));
        }));
        parent_started_rx.await.expect("retained parent started");

        let shutdown_coordinator = Arc::clone(&coordinator);
        let shutdown = tokio::spawn(async move {
            shutdown_coordinator
                .shutdown_gracefully(Some(Duration::ZERO))
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while coordinator.setup_teardown_scheduler.is_accepting_for_test() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("shutdown closed retained admission");

        let _ = allow_child_tx.send(());
        child_started_rx
            .await
            .expect("terminal child admitted after close");
        tokio::task::yield_now().await;
        assert!(
            !shutdown.is_finished(),
            "shutdown passed the retained terminal child"
        );

        let _ = release_child_tx.send(());
        tokio::time::timeout(Duration::from_secs(2), shutdown)
            .await
            .expect("shutdown drained terminal child")
            .expect("shutdown driver joined")
            .expect("shutdown succeeded after terminal child");
        coordinator.global_coordinator.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn graceful_shutdown_drains_all_retained_session_event_loops() {
        let coordinator = UnifiedCoordinator::new(Config::local("session-event-loop-drain", 0))
            .await
            .expect("start retained session-event loop coordinator");
        let retained = Arc::clone(&coordinator.setup_teardown_scheduler.tasks);
        let minimum_expected =
            crate::adapters::session_event_handler::dialog_dispatch_worker_count() + 6;
        assert!(
            retained.count() >= minimum_expected,
            "retained registry is missing a scheduler, shard, or session-event loop: count={}, expected_at_least={minimum_expected}",
            retained.count()
        );
        let active_diagnostics = coordinator
            .setup_teardown_scheduler
            .perf_diagnostic_counts();
        assert_eq!(
            active_diagnostics["retained_tasks"],
            retained.count(),
            "runtime diagnostics must expose every retained coordinator task"
        );

        coordinator
            .shutdown_gracefully(Some(Duration::ZERO))
            .await
            .expect("shutdown drained retained session-event loops");
        assert_eq!(retained.count(), 0);
        assert!(!retained.panicked());
        let drained_scheduler = coordinator
            .setup_teardown_scheduler
            .perf_diagnostic_counts();
        assert_eq!(drained_scheduler["pending_deadlines"], 0);
        assert_eq!(drained_scheduler["fire_in_flight"], 0);
        assert_eq!(drained_scheduler["retained_tasks"], 0);
        assert_eq!(drained_scheduler["retained_task_panicked"], false);
        assert_eq!(drained_scheduler["accepting"], false);
        let drained_responses = coordinator.pending_exact_responses.perf_diagnostic_counts();
        assert_eq!(drained_responses["pending_obligations"], 0);
        assert_eq!(drained_responses["indexed_lifetimes"], 0);
        assert_eq!(drained_responses["pending_deadlines"], 0);
        assert_eq!(drained_responses["fire_in_flight"], 0);
        assert_eq!(drained_responses["accepting"], false);
        coordinator.global_coordinator.shutdown().await.unwrap();
    }

    #[test]
    fn shutdown_drains_retained_tasks_before_dialog_and_publisher_stop() {
        fn section<'a>(source: &'a str, start: &str, end: &str) -> &'a str {
            source
                .split(start)
                .nth(1)
                .and_then(|tail| tail.split(end).next())
                .expect("shutdown function source")
        }

        fn assert_ordered(section: &str) {
            let signal = section
                .find("self.shutdown_tx.send(true)")
                .expect("shutdown signal");
            let retained_drain = section
                .find("close_and_wait(SETUP_TEARDOWN_SCHEDULER_DRAIN_TIMEOUT)")
                .expect("retained task drain");
            let dialog_stop = section
                .find("self.dialog_adapter.stop().await")
                .expect("dialog stop");
            let publisher_stop = section
                .find("self.app_event_publisher.shutdown().await")
                .expect("publisher stop");
            assert!(signal < retained_drain);
            assert!(retained_drain < dialog_stop);
            assert!(dialog_stop < publisher_stop);
        }

        let source = include_str!("unified.rs");
        assert_ordered(section(
            source,
            concat!("async fn cleanup_failed_", "construction"),
            concat!("/// Shut down this ", "coordinator"),
        ));
        assert_ordered(section(
            source,
            concat!("async fn run_shutdown_", "sequence"),
            concat!("async fn unregister_registered_", "sessions"),
        ));
    }

    #[test]
    fn watchdog_exact_release_is_independent_of_observational_publication() {
        fn section<'a>(source: &'a str, start: &str, end: &str) -> &'a str {
            source
                .split(start)
                .nth(1)
                .and_then(|tail| tail.split(end).next())
                .unwrap_or_else(|| panic!("missing watchdog source section after {start}"))
        }

        fn assert_nonblocking_observation_before_release(body: &str, label: &str) {
            let observation = body
                .find("publish_terminal_best_effort")
                .unwrap_or_else(|| panic!("{label} lost terminal observation"));
            let release = body
                .find("release_exact_local_resources(")
                .unwrap_or_else(|| panic!("{label} lost exact release"));
            assert!(
                observation < release,
                "{label} must record the committed observation before exact release"
            );
            assert!(
                !body[observation..release].contains(".await"),
                "{label} must not await observational publication"
            );
        }

        let source = include_str!("unified.rs");
        assert!(
            !source.contains(concat!("publish_terminal_then_", "release")),
            "terminal release must not be combined with observational publication"
        );
        let active_media_watchdog = section(
            source,
            concat!(
                "pub(crate) async fn schedule_active_call_",
                "media_timeout_if_current"
            ),
            concat!("pub(crate) fn setup_teardown_", "timeout_duration"),
        );
        assert!(
            active_media_watchdog.contains("hangup_exact_with_reason(&handle, reason)"),
            "active-media watchdog must delegate observation and release to exact hangup"
        );
        assert!(
            !active_media_watchdog.contains("publish_terminal_best_effort")
                && !active_media_watchdog.contains("release_exact_local_resources("),
            "active-media watchdog must not retain its former publication/release bypass"
        );
        assert_nonblocking_observation_before_release(
            section(
                source,
                concat!("async fn fire_setup_", "teardown_deadline"),
                concat!("/// Complete local ", "BYE teardown"),
            ),
            "setup/teardown watchdog",
        );
    }

    #[test]
    fn exact_response_registry_retains_one_owner_and_rejects_key_collision() {
        let registry = PendingExactResponseRegistry::default();
        let transaction = rvoip_sip_dialog::transaction::TransactionKey::new(
            "z9hG4bK-registry-owner".into(),
            rvoip_sip_core::Method::Info,
            true,
        );
        let owner = Arc::new(ExactResponseObligation::new_standalone(
            transaction.clone(),
            503,
        ));
        assert!(matches!(
            registry.register(Arc::clone(&owner)),
            ExactResponseRegistration::Registered
        ));
        drop(owner);
        assert_eq!(registry.len(), 1, "registry did not retain exact owner");
        let retained = registry.perf_diagnostic_counts();
        assert_eq!(retained["pending_obligations"], 1);
        assert_eq!(retained["pending_deadlines"], 1);
        assert_eq!(retained["retry_attempts"], 0);
        assert_eq!(retained["fire_in_flight"], 0);
        let fire = registry.begin_fire();
        assert_eq!(registry.perf_diagnostic_counts()["fire_in_flight"], 1);
        drop(fire);
        assert_eq!(registry.perf_diagnostic_counts()["fire_in_flight"], 0);

        let collision = Arc::new(ExactResponseObligation::new_standalone(transaction, 503));
        assert!(matches!(
            registry.register(collision),
            ExactResponseRegistration::Collision
        ));
        registry.begin_close();
        registry.clear();
        assert_eq!(registry.len(), 0);
        let drained = registry.perf_diagnostic_counts();
        assert_eq!(drained["pending_obligations"], 0);
        assert_eq!(drained["pending_deadlines"], 0);
        assert_eq!(drained["retry_attempts"], 0);
        assert_eq!(drained["fire_in_flight"], 0);
        assert_eq!(drained["accepting"], false);
    }

    #[tokio::test]
    async fn exact_response_lifetime_close_fences_only_that_generation() {
        let store = Arc::new(SessionStore::new());
        let session_id = SessionId("exact-response-close-owner".to_string());
        store
            .create_session(session_id.clone(), Role::UAS, false)
            .await
            .expect("create exact response owner");
        let handle = store
            .lifecycle_handle(&session_id)
            .expect("capture exact response owner");
        let registry = PendingExactResponseRegistry::default();
        registry.attach_session_store(&store);
        let transaction = |label: &str| {
            rvoip_sip_dialog::transaction::TransactionKey::new(
                label.to_string(),
                rvoip_sip_core::Method::Info,
                true,
            )
        };

        let unbound = Arc::new(ExactResponseObligation::new(
            session_id.clone(),
            transaction("z9hG4bK-unbound-owner"),
        ));
        assert!(matches!(
            registry.register(unbound),
            ExactResponseRegistration::Collision
        ));

        let owner = Arc::new(ExactResponseObligation::new(
            session_id.clone(),
            transaction("z9hG4bK-bound-owner"),
        ));
        assert!(owner.bind_lifecycle_handle(&handle));
        assert!(matches!(
            registry.register(owner),
            ExactResponseRegistration::Registered
        ));
        registry.begin_lifetime_close(&handle);
        assert_eq!(registry.snapshot_lifetime(&handle).len(), 1);
        assert_eq!(registry.perf_diagnostic_counts()["closing_lifetimes"], 1);

        let late = Arc::new(ExactResponseObligation::new(
            session_id.clone(),
            transaction("z9hG4bK-late-owner"),
        ));
        assert!(late.bind_lifecycle_handle(&handle));
        assert!(matches!(
            registry.register(late),
            ExactResponseRegistration::Closed
        ));

        let standalone = Arc::new(ExactResponseObligation::new_standalone(
            transaction("z9hG4bK-standalone-owner"),
            503,
        ));
        assert!(matches!(
            registry.register(standalone),
            ExactResponseRegistration::Registered
        ));
        store
            .remove_session_exact(&handle)
            .await
            .expect("retire exact response owner");
        registry.finish_lifetime_close(&handle);

        let stale = Arc::new(ExactResponseObligation::new(
            session_id,
            transaction("z9hG4bK-stale-owner"),
        ));
        assert!(stale.bind_lifecycle_handle(&handle));
        assert!(matches!(
            registry.register(stale),
            ExactResponseRegistration::Closed
        ));
    }

    fn exact_response_transaction(label: &str) -> rvoip_sip_dialog::transaction::TransactionKey {
        rvoip_sip_dialog::transaction::TransactionKey::new(
            label.to_string(),
            rvoip_sip_core::Method::Info,
            true,
        )
    }

    /// Reference answer: the full scan of `entries` the index replaces.
    fn scanned_lifetime(
        registry: &PendingExactResponseRegistry,
        handle: &crate::session_registry::SessionRegistryHandle,
    ) -> Vec<usize> {
        let mut owners = registry
            .entries
            .iter()
            .filter(|entry| entry.value().lifecycle_handle() == Some(handle))
            .map(|entry| Arc::as_ptr(entry.value()) as usize)
            .collect::<Vec<_>>();
        owners.sort_unstable();
        owners
    }

    fn indexed_lifetime(
        registry: &PendingExactResponseRegistry,
        handle: &crate::session_registry::SessionRegistryHandle,
    ) -> Vec<usize> {
        let mut owners = registry
            .snapshot_lifetime(handle)
            .iter()
            .map(|owner| Arc::as_ptr(owner) as usize)
            .collect::<Vec<_>>();
        owners.sort_unstable();
        owners
    }

    /// `snapshot_lifetime` equals the scan for every lifetime, and
    /// `by_lifetime` holds exactly the session-scoped transactions of
    /// `entries`, each under its own lifetime, with no empty sets.
    fn assert_lifetime_index_matches_scan(
        registry: &PendingExactResponseRegistry,
        handles: &[crate::session_registry::SessionRegistryHandle],
    ) {
        for handle in handles {
            assert_eq!(
                indexed_lifetime(registry, handle),
                scanned_lifetime(registry, handle)
            );
        }
        let mut indexed = std::collections::HashSet::new();
        for entry in registry.by_lifetime.iter() {
            assert!(!entry.value().is_empty(), "empty lifetime sets are removed");
            for transaction in entry.value() {
                let owner = registry.entries.get(transaction).expect("indexed entry");
                assert_eq!(owner.lifecycle_handle(), Some(entry.key()));
                assert!(indexed.insert(transaction.clone()));
            }
        }
        let session_scoped = registry
            .entries
            .iter()
            .filter(|entry| entry.value().lifecycle_handle().is_some())
            .map(|entry| entry.key().clone())
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(indexed, session_scoped);
    }

    #[tokio::test]
    async fn exact_response_by_lifetime_index_follows_register_remove_rekey_and_clear() {
        let store = Arc::new(SessionStore::new());
        let registry = PendingExactResponseRegistry::default();
        registry.attach_session_store(&store);
        let mut handles = Vec::new();
        for name in ["by-lifetime-a", "by-lifetime-b"] {
            let session_id = SessionId(name.to_string());
            store
                .create_session(session_id.clone(), Role::UAS, false)
                .await
                .expect("create exact response owner");
            handles.push(
                store
                    .lifecycle_handle(&session_id)
                    .expect("capture exact response owner"),
            );
        }
        let register = |handle: &crate::session_registry::SessionRegistryHandle, label: &str| {
            let owner = Arc::new(ExactResponseObligation::new(
                handle.session_id().clone(),
                exact_response_transaction(label),
            ));
            assert!(owner.bind_lifecycle_handle(handle));
            assert!(matches!(
                registry.register(Arc::clone(&owner)),
                ExactResponseRegistration::Registered
            ));
            owner
        };

        let a1 = register(&handles[0], "z9hG4bK-by-lifetime-a1");
        let a2 = register(&handles[0], "z9hG4bK-by-lifetime-a2");
        let b1 = register(&handles[1], "z9hG4bK-by-lifetime-b1");
        let standalone = Arc::new(ExactResponseObligation::new_standalone(
            exact_response_transaction("z9hG4bK-by-lifetime-standalone"),
            503,
        ));
        assert!(matches!(
            registry.register(Arc::clone(&standalone)),
            ExactResponseRegistration::Registered
        ));
        assert_lifetime_index_matches_scan(&registry, &handles);
        assert_eq!(registry.snapshot_lifetime(&handles[0]).len(), 2);
        assert_eq!(registry.snapshot_lifetime(&handles[1]).len(), 1);
        assert_eq!(
            registry.by_lifetime.len(),
            2,
            "standalone owners are not indexed"
        );

        // Re-registering the same owner is idempotent; a different owner for
        // a registered transaction collides and leaves the index alone.
        assert!(matches!(
            registry.register(Arc::clone(&a1)),
            ExactResponseRegistration::Registered
        ));
        let impostor = Arc::new(ExactResponseObligation::new(
            handles[0].session_id().clone(),
            a1.transaction().clone(),
        ));
        assert!(impostor.bind_lifecycle_handle(&handles[0]));
        assert!(matches!(
            registry.register(Arc::clone(&impostor)),
            ExactResponseRegistration::Collision
        ));
        registry.remove_owner(impostor.as_ref());
        assert_lifetime_index_matches_scan(&registry, &handles);
        assert_eq!(registry.snapshot_lifetime(&handles[0]).len(), 2);

        // Removing one owner leaves its lifetime's others indexed.
        registry.remove_owner(a1.as_ref());
        assert_lifetime_index_matches_scan(&registry, &handles);
        assert_eq!(registry.snapshot_lifetime(&handles[0]).len(), 1);

        // Re-key: a new owner for a removed transaction is indexed again.
        let a1_again = register(&handles[0], "z9hG4bK-by-lifetime-a1");
        assert_lifetime_index_matches_scan(&registry, &handles);
        assert_eq!(registry.snapshot_lifetime(&handles[0]).len(), 2);

        // The same transaction re-registered under another lifetime moves
        // to that lifetime's index entry.
        registry.remove_owner(a1_again.as_ref());
        registry.remove_owner(a2.as_ref());
        assert!(registry.by_lifetime.get(&handles[0]).is_none());
        let moved = register(&handles[1], "z9hG4bK-by-lifetime-a1");
        assert_lifetime_index_matches_scan(&registry, &handles);
        assert!(registry.snapshot_lifetime(&handles[0]).is_empty());
        assert_eq!(registry.snapshot_lifetime(&handles[1]).len(), 2);

        registry.remove_owner(moved.as_ref());
        registry.remove_owner(b1.as_ref());
        assert_lifetime_index_matches_scan(&registry, &handles);
        assert!(
            registry.by_lifetime.is_empty(),
            "the index empties with its entries"
        );
        assert_eq!(registry.len(), 1, "only the standalone owner remains");

        // Teardown clears the index with the entries.
        let b2 = register(&handles[1], "z9hG4bK-by-lifetime-b2");
        assert_eq!(registry.snapshot_lifetime(&handles[1]).len(), 1);
        registry.clear();
        assert!(registry.by_lifetime.is_empty());
        assert!(registry.snapshot_lifetime(&handles[1]).is_empty());
        registry.remove_owner(b2.as_ref());
        registry.remove_owner(standalone.as_ref());
        assert!(registry.by_lifetime.is_empty());
    }

    #[tokio::test]
    async fn exact_response_lifetime_snapshot_visits_only_that_lifetimes_obligations() {
        let store = Arc::new(SessionStore::new());
        let registry = PendingExactResponseRegistry::default();
        registry.attach_session_store(&store);
        let mut handles = Vec::new();
        for index in 0..256 {
            let session_id = SessionId(format!("by-lifetime-scale-{index}"));
            store
                .create_session(session_id.clone(), Role::UAS, false)
                .await
                .expect("create exact response owner");
            let handle = store
                .lifecycle_handle(&session_id)
                .expect("capture exact response owner");
            let owner = Arc::new(ExactResponseObligation::new(
                session_id,
                exact_response_transaction(&format!("z9hG4bK-by-lifetime-scale-{index}")),
            ));
            assert!(owner.bind_lifecycle_handle(&handle));
            assert!(matches!(
                registry.register(owner),
                ExactResponseRegistration::Registered
            ));
            handles.push(handle);
        }

        // One lifetime's snapshot walks its own index entry (one transaction)
        // regardless of the 256 pending obligations.
        assert_eq!(registry.len(), 256);
        for handle in [&handles[0], &handles[255]] {
            assert_eq!(registry.by_lifetime.get(handle).expect("indexed").len(), 1);
            assert_eq!(registry.snapshot_lifetime(handle).len(), 1);
        }
        assert_lifetime_index_matches_scan(&registry, &handles);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn exact_response_lifetime_index_survives_concurrent_register_and_remove() {
        let store = Arc::new(SessionStore::new());
        let registry = Arc::new(PendingExactResponseRegistry::default());
        registry.attach_session_store(&store);
        let mut handles = Vec::new();
        for name in ["by-lifetime-race-a", "by-lifetime-race-b"] {
            let session_id = SessionId(name.to_string());
            store
                .create_session(session_id.clone(), Role::UAS, false)
                .await
                .expect("create exact response owner");
            handles.push(
                store
                    .lifecycle_handle(&session_id)
                    .expect("capture exact response owner"),
            );
        }
        // Workers share two transactions across both lifetimes, so a removal
        // races re-registration of its transaction by the same and by the
        // other lifetime.
        let mut workers = Vec::new();
        for worker in 0..8usize {
            let registry = Arc::clone(&registry);
            let handle = handles[(worker / 2) % 2].clone();
            workers.push(tokio::spawn(async move {
                let transaction =
                    exact_response_transaction(&format!("z9hG4bK-by-lifetime-race-{}", worker % 2));
                for _ in 0..500 {
                    let owner = Arc::new(ExactResponseObligation::new(
                        handle.session_id().clone(),
                        transaction.clone(),
                    ));
                    assert!(owner.bind_lifecycle_handle(&handle));
                    if matches!(
                        registry.register(Arc::clone(&owner)),
                        ExactResponseRegistration::Registered
                    ) {
                        tokio::task::yield_now().await;
                        registry.remove_owner(owner.as_ref());
                    }
                    tokio::task::yield_now().await;
                }
            }));
        }
        for worker in workers {
            worker.await.expect("worker");
        }
        assert_lifetime_index_matches_scan(&registry, &handles);
        assert_eq!(registry.len(), 0);
        assert!(registry.by_lifetime.is_empty());
    }

    /// Only `AnsweringHangupPending` needs the accepted-call watchdog after a
    /// local hangup, and turning the watchdog off restores the cancellation
    /// watchdog.
    #[test]
    fn local_hangup_watchdog_kind_covers_pending_hangup() {
        use super::local_hangup_watchdog_kind;
        assert_eq!(
            local_hangup_watchdog_kind(Some(CallState::AnsweringHangupPending), true),
            SetupTeardownWatchdogKind::AcceptedCall
        );
        assert!(SetupTeardownWatchdogKind::AcceptedCall
            .watched_states()
            .contains(&CallState::AnsweringHangupPending));
        assert!(!SetupTeardownWatchdogKind::Cancellation
            .watched_states()
            .contains(&CallState::AnsweringHangupPending));
        assert_eq!(
            local_hangup_watchdog_kind(Some(CallState::AnsweringHangupPending), false),
            SetupTeardownWatchdogKind::Cancellation
        );
        for state in [
            Some(CallState::CancelPending),
            Some(CallState::Ringing),
            Some(CallState::Terminating),
            None,
        ] {
            assert_eq!(
                local_hangup_watchdog_kind(state, true),
                SetupTeardownWatchdogKind::Cancellation,
                "{state:?}"
            );
        }
    }

    /// A setup abandoned after 200 OK: the local hangup moves the session to
    /// `AnsweringHangupPending` and the ACK never comes. The accept watchdog
    /// armed for `Answering` is stale after that transition, so the hangup's
    /// own watchdog must end the call and return the session slot and its
    /// media port.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pending_hangup_after_answer_is_released_with_its_media_port() {
        let coordinator = UnifiedCoordinator::new(
            Config::local("pending-hangup-watchdog", 0)
                .with_setup_teardown_timeout_secs(1)
                .with_media_ports(31_000, 31_400),
        )
        .await
        .expect("start pending-hangup coordinator");
        let store = Arc::clone(&coordinator.helpers.state_machine.store);
        let ports_before = coordinator.allocated_media_port_count().await;
        let session_id = SessionId("pending-hangup-watchdog".into());
        store
            .create_session(session_id.clone(), Role::UAS, false)
            .await
            .expect("admit inbound lifetime");
        coordinator
            .allocate_media_for_test(&session_id)
            .await
            .expect("allocate inbound media");
        let handle = store
            .lifecycle_handle(&session_id)
            .expect("exact inbound lifetime");
        store
            .update_session_exact_with(&handle, None, |session| {
                session.call_state = CallState::Answering;
                session.entered_state_at = Instant::now();
            })
            .expect("place the lifetime in Answering");
        assert!(coordinator.allocated_media_port_count().await > ports_before);
        // What accepting the call arms after sending 200 OK.
        coordinator
            .schedule_setup_teardown_timeout_exact_if_current(
                &handle,
                SetupTeardownWatchdogKind::AcceptedCall,
            )
            .await;
        let armed_before =
            crate::cleanup_diag::session_cleanup_counters().pending_hangup_watchdogs_armed;

        coordinator
            .hangup_exact(&handle)
            .await
            .expect("local hangup before ACK is accepted");
        assert_eq!(
            store
                .get_session_snapshot_exact(&handle)
                .expect("lifetime waits for ACK")
                .call_state,
            CallState::AnsweringHangupPending
        );
        assert!(
            crate::cleanup_diag::session_cleanup_counters().pending_hangup_watchdogs_armed
                > armed_before
        );

        tokio::time::timeout(Duration::from_secs(5), async {
            while store.get_session_retained_snapshot_exact(&handle).is_ok() {
                tokio::time::sleep(Duration::from_millis(20)).await;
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
        coordinator
            .shutdown_gracefully(Some(Duration::ZERO))
            .await
            .expect("pending-hangup coordinator shut down");
    }

    /// Every state a failed or abandoned setup can be left in is reclaimed
    /// with its media port by the orphan reclaim, and a repeat is a no-op.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn orphan_reclaim_releases_failed_setups_with_their_media_ports() {
        use crate::cleanup_diag::OrphanSessionReclaimOutcome;
        let coordinator = UnifiedCoordinator::new(
            Config::local("orphan-reclaim", 0)
                .with_setup_teardown_timeout_secs(1)
                .with_media_ports(32_000, 32_400),
        )
        .await
        .expect("start orphan-reclaim coordinator");
        let store = Arc::clone(&coordinator.helpers.state_machine.store);
        let ports_before = coordinator.allocated_media_port_count().await;
        let states = [
            CallState::Ringing,
            CallState::Answering,
            CallState::AnsweringHangupPending,
            CallState::EarlyMedia,
            CallState::Terminating,
            CallState::Terminated,
        ];
        let mut handles = Vec::new();
        for (index, state) in states.into_iter().enumerate() {
            let session_id = SessionId(format!("orphan-reclaim-{index}"));
            store
                .create_session(session_id.clone(), Role::UAS, false)
                .await
                .expect("admit inbound lifetime");
            coordinator
                .allocate_media_for_test(&session_id)
                .await
                .expect("allocate inbound media");
            let handle = store
                .lifecycle_handle(&session_id)
                .expect("exact inbound lifetime");
            store
                .update_session_exact_with(&handle, None, |session| {
                    session.call_state = state;
                    session.entered_state_at = Instant::now();
                })
                .expect("move inbound lifetime");
            handles.push(handle);
        }
        assert_eq!(coordinator.list_sessions().await.len(), states.len());
        assert!(coordinator.allocated_media_port_count().await > ports_before);

        for (index, handle) in handles.iter().enumerate() {
            let outcome = coordinator.reclaim_orphan_session_exact(handle).await;
            assert!(
                matches!(
                    outcome,
                    OrphanSessionReclaimOutcome::Forced
                        | OrphanSessionReclaimOutcome::AlreadyReleased
                ),
                "session {index}: {outcome:?}"
            );
        }
        assert!(coordinator.list_sessions().await.is_empty());
        assert_eq!(coordinator.allocated_media_port_count().await, ports_before);
        assert_eq!(
            coordinator.reclaim_orphan_session_exact(&handles[0]).await,
            OrphanSessionReclaimOutcome::AlreadyReleased
        );
        coordinator
            .shutdown_gracefully(Some(Duration::ZERO))
            .await
            .expect("orphan-reclaim coordinator shut down");
    }

    #[test]
    fn session_cleanup_bounds_default_on_and_are_validated() {
        use super::SessionCleanupConfig;
        let defaults = Config::local("session-cleanup-defaults", 0).session_cleanup;
        assert_eq!(defaults, SessionCleanupConfig::default());
        assert_eq!(
            defaults.inline_hangup_deadline,
            Some(Duration::from_secs(5))
        );
        assert_eq!(defaults.inbound_end_backstop, Some(Duration::from_secs(10)));
        assert!(defaults.pending_hangup_watchdog);
        assert!(
            !defaults
                .with_pending_hangup_watchdog(false)
                .pending_hangup_watchdog
        );
        assert_eq!(defaults.orphan_session_ttl, Some(Duration::from_secs(60)));
        assert_eq!(Config::default().session_cleanup, defaults);

        let validate = |cleanup: SessionCleanupConfig| {
            Config::local("session-cleanup-validation", 0)
                .with_session_cleanup(cleanup)
                .validate()
        };
        assert!(validate(defaults).is_ok());
        assert!(validate(
            defaults
                .with_inline_hangup_deadline(None)
                .with_inbound_end_backstop(None)
        )
        .is_ok());
        for backstop in [Duration::from_secs(1), Duration::from_secs(600)] {
            assert!(validate(defaults.with_inbound_end_backstop(Some(backstop))).is_ok());
        }
        for backstop in [
            Duration::ZERO,
            Duration::from_millis(999),
            Duration::from_millis(600_001),
        ] {
            assert!(
                validate(defaults.with_inbound_end_backstop(Some(backstop))).is_err(),
                "{backstop:?}"
            );
        }
        assert!(validate(defaults.with_inline_hangup_deadline(Some(Duration::ZERO))).is_err());
        assert!(validate(defaults.with_orphan_session_ttl(None)).is_ok());
        for ttl in [Duration::from_secs(5), Duration::from_secs(3_600)] {
            assert!(validate(defaults.with_orphan_session_ttl(Some(ttl))).is_ok());
        }
        for ttl in [
            Duration::ZERO,
            Duration::from_millis(4_999),
            Duration::from_millis(3_600_001),
        ] {
            assert!(
                validate(defaults.with_orphan_session_ttl(Some(ttl))).is_err(),
                "{ttl:?}"
            );
        }
        assert!(
            validate(defaults.with_inline_hangup_deadline(Some(Duration::from_millis(1)))).is_ok()
        );
    }

    /// Ended lifetimes whose lower dialog/media cleanup never succeeded still
    /// give their session-store slots back through the counted forced
    /// release, and a repeat on an already-released lifetime is a no-op.
    #[tokio::test]
    async fn forced_slot_release_returns_store_to_zero_after_failed_cleanups() {
        const BURST: usize = 32;
        let store = Arc::new(SessionStore::new());
        let mut handles = Vec::with_capacity(BURST);
        for index in 0..BURST {
            let session_id = SessionId(format!("forced-release-{index}"));
            store
                .create_session(session_id.clone(), Role::UAS, false)
                .await
                .expect("create ended lifetime");
            handles.push(
                store
                    .lifecycle_handle(&session_id)
                    .expect("capture exact lifetime"),
            );
        }
        assert_eq!(store.sessions.len(), BURST);
        let forced_before = crate::cleanup_diag::session_cleanup_counters().forced_session_releases;

        for handle in &handles {
            super::force_release_exact_session_slot(&store, None, None, handle, "test")
                .await
                .expect("an ended lifetime's slot must be released");
        }
        assert_eq!(
            store.sessions.len(),
            0,
            "every slot returns after failed cleanups"
        );
        assert!(
            crate::cleanup_diag::session_cleanup_counters().forced_session_releases
                >= forced_before + BURST as u64
        );

        super::force_release_exact_session_slot(&store, None, None, &handles[0], "test")
            .await
            .expect("an already-released lifetime is idempotent success");
        assert_eq!(store.sessions.len(), 0);
    }

    #[test]
    fn exact_terminal_release_drains_generation_before_dialog_cleanup() {
        let source = include_str!("unified.rs");
        let release = source
            .rsplit("pub(crate) async fn release_exact_local_resources(")
            .next()
            .and_then(|tail| {
                tail.split("pub(crate) async fn release_exact_local_resources_with_retry(")
                    .next()
            })
            .expect("exact terminal release helper source");
        let close = release
            .find("deadlines.begin_lifetime_close(&handle)")
            .expect("generation close fence");
        let drain = release
            .find("drain_lifetime(&handle")
            .expect("generation response drain");
        let dialog_cleanup = release
            .find("dialog_adapter.cleanup_session_exact(&handle)")
            .expect("dialog cleanup");
        assert!(close < drain);
        assert!(drain < dialog_cleanup);
        assert!(release.contains("if removal.is_ok()"));
        assert!(release.contains("finish_lifetime_close(&handle)"));
    }

    #[test]
    fn exact_response_busy_and_timeout_do_not_consume_zero_wire_retry_budget() {
        let registry = PendingExactResponseRegistry::default();
        let transaction = rvoip_sip_dialog::transaction::TransactionKey::new(
            "z9hG4bK-registry-retry-budget".into(),
            rvoip_sip_core::Method::Info,
            true,
        );
        let owner = Arc::new(ExactResponseObligation::new_standalone(
            transaction.clone(),
            503,
        ));
        assert!(matches!(
            registry.register(owner),
            ExactResponseRegistration::Registered
        ));

        for _ in 0..(usize::from(EXACT_RESPONSE_MAX_RETRIES) * 2) {
            let plan = registry.retry_plan(&transaction, ExactResponseRetryCause::BusyOrTimeout);
            assert_eq!(plan.delay, EXACT_RESPONSE_RETRY_DELAY);
            assert!(!plan.slow_path);
        }
        assert!(
            !registry.retry_attempts.contains_key(&transaction),
            "busy/timeout consumed the zero-wire retry budget"
        );

        for _ in 0..EXACT_RESPONSE_MAX_RETRIES {
            let plan = registry.retry_plan(&transaction, ExactResponseRetryCause::ZeroWire);
            assert_eq!(plan.delay, EXACT_RESPONSE_RETRY_DELAY);
            assert!(!plan.slow_path);
        }
        let slow = registry.retry_plan(&transaction, ExactResponseRetryCause::ZeroWire);
        assert_eq!(slow.delay, EXACT_RESPONSE_SLOW_RETRY_DELAY);
        assert!(slow.slow_path);
        assert_eq!(registry.len(), 1, "slow retry removed the obligation");
    }

    #[tokio::test]
    async fn exact_response_due_batch_uses_bounded_parallelism() {
        const ITEMS: usize = 96;
        const CONCURRENCY: usize = 24;

        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let batch = {
            let active = Arc::clone(&active);
            let peak = Arc::clone(&peak);
            let gate = Arc::clone(&gate);
            tokio::spawn(async move {
                run_bounded_exact_response_batch((0..ITEMS).collect(), CONCURRENCY, move |_| {
                    let active = Arc::clone(&active);
                    let peak = Arc::clone(&peak);
                    let gate = Arc::clone(&gate);
                    async move {
                        let current = active.fetch_add(1, Ordering::AcqRel) + 1;
                        peak.fetch_max(current, Ordering::AcqRel);
                        let permit = gate.acquire().await.expect("batch gate open");
                        permit.forget();
                        active.fetch_sub(1, Ordering::AcqRel);
                    }
                })
                .await;
            })
        };

        tokio::time::timeout(Duration::from_secs(1), async {
            while active.load(Ordering::Acquire) != CONCURRENCY {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("bounded batch did not fill its concurrency window");
        assert_eq!(peak.load(Ordering::Acquire), CONCURRENCY);

        gate.add_permits(ITEMS);
        tokio::time::timeout(Duration::from_secs(1), batch)
            .await
            .expect("bounded batch did not drain")
            .expect("bounded batch task panicked");
        assert_eq!(active.load(Ordering::Acquire), 0);
        assert_eq!(peak.load(Ordering::Acquire), CONCURRENCY);
    }

    #[test]
    fn terminal_completion_depends_only_on_exact_release() {
        assert!(exact_terminal_completion_result(ExactTerminalCompletion::Released).is_ok());
        assert!(exact_terminal_completion_result(ExactTerminalCompletion::ReleaseFailed).is_err());
        assert!(exact_terminal_completion_result(ExactTerminalCompletion::OwnerDropped).is_err());
    }

    #[tokio::test]
    async fn post_send_bye_dispatch_race_joins_exact_success_confirmation() {
        let result = complete_established_bye_dispatch(
            Err(SessionError::Other(
                "lower-layer operation failed (class=opaque-erased)".to_string(),
            )),
            true,
            std::future::ready(Ok(())),
        )
        .await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn post_send_bye_dispatch_race_does_not_swallow_wire_failure() {
        let result = complete_established_bye_dispatch(
            Err(SessionError::Other(
                "lower-layer operation failed (class=opaque-erased)".to_string(),
            )),
            true,
            std::future::ready(Err(SessionError::ProtocolError(
                "SIP BYE received a non-success final response".to_string(),
            ))),
        )
        .await;

        assert!(matches!(result, Err(SessionError::ProtocolError(_))));
    }

    #[tokio::test]
    async fn pre_send_bye_dispatch_failure_preserves_original_error() {
        let confirmation_polled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let confirmation_probe = Arc::clone(&confirmation_polled);
        let confirmation = async move {
            confirmation_probe.store(true, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        };
        let result = complete_established_bye_dispatch(
            Err(SessionError::InvalidTransition(
                "BYE was not dispatched".to_string(),
            )),
            false,
            confirmation,
        )
        .await;

        assert!(matches!(result, Err(SessionError::InvalidTransition(_))));
        assert!(!confirmation_polled.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[tokio::test]
    async fn setup_teardown_deadlines_are_compact_ordered_and_bounded() {
        let store = SessionStore::with_capacity(4);
        let mut handles = Vec::new();
        for _ in 0..3 {
            let session_id = SessionId::new();
            store
                .create_session(session_id.clone(), Role::UAC, false)
                .await
                .expect("create exact timeout fixture");
            handles.push(
                store
                    .lifecycle_handle(&session_id)
                    .expect("fixture lifecycle handle"),
            );
        }

        let now = Instant::now();
        let entered_state_at = now;
        let mut queue = SetupTeardownDeadlineQueue::default();
        assert!(queue.push(
            now + Duration::from_secs(3),
            handles[0].clone(),
            entered_state_at,
            SetupTeardownWatchdogKind::OutboundSetup,
        ));
        assert!(queue.push(
            now + Duration::from_secs(1),
            handles[1].clone(),
            entered_state_at,
            SetupTeardownWatchdogKind::InboundSetup,
        ));
        assert!(!queue.push(
            now + Duration::from_secs(2),
            handles[2].clone(),
            entered_state_at,
            SetupTeardownWatchdogKind::Cancellation,
        ));

        assert_eq!(queue.next_deadline(), Some(now + Duration::from_secs(1)));
        let first = queue.take_due(now + Duration::from_secs(2), 1);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].kind, SetupTeardownWatchdogKind::InboundSetup);
        let second = queue.take_due(now + Duration::from_secs(2), 8);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].kind, SetupTeardownWatchdogKind::Cancellation);
        assert_eq!(queue.drain().len(), 1);

        assert!(
            std::mem::size_of::<SetupTeardownDeadline>() <= 128,
            "deadline records must stay compact"
        );
        let scheduler = SetupTeardownDeadlineScheduler::default();
        assert_eq!(
            scheduler.fire_slots.available_permits(),
            SETUP_TEARDOWN_TIMEOUT_CONCURRENCY
        );
    }

    #[tokio::test]
    async fn live_deadline_count_follows_push_close_fire_and_drain() {
        let store = SessionStore::with_capacity(8);
        let mut handles = Vec::new();
        for _ in 0..4 {
            let session_id = SessionId::new();
            store
                .create_session(session_id.clone(), Role::UAS, false)
                .await
                .expect("create exact timeout fixture");
            handles.push(
                store
                    .lifecycle_handle(&session_id)
                    .expect("fixture lifecycle handle"),
            );
        }
        let now = Instant::now();
        let mut queue = SetupTeardownDeadlineQueue::default();
        let sum = |queue: &SetupTeardownDeadlineQueue| {
            queue
                .live_sequences_by_lifetime
                .values()
                .map(Vec::len)
                .sum::<usize>()
        };
        // Two deadlines on the first lifetime, one on each of the others.
        for (index, handle) in handles.iter().enumerate() {
            queue.push(
                now + Duration::from_secs(1 + index as u64),
                handle.clone(),
                now,
                SetupTeardownWatchdogKind::InboundSetup,
            );
        }
        queue.push(
            now + Duration::from_secs(10),
            handles[0].clone(),
            now,
            SetupTeardownWatchdogKind::AcceptedCall,
        );
        assert_eq!(queue.live_count, 5);
        assert_eq!(queue.live_count, sum(&queue));

        // Closing a lifetime cancels both of its deadlines at once.
        assert_eq!(queue.begin_lifetime_close(&handles[0]), 2);
        assert_eq!(queue.live_count, 3);
        assert_eq!(queue.live_count, sum(&queue));
        // Closing it again, or closing a lifetime with none, cancels nothing.
        assert_eq!(queue.begin_lifetime_close(&handles[0]), 0);
        assert_eq!(queue.live_count, 3);

        // A fired deadline leaves the live count; a cancelled one is skipped.
        let due = queue.take_due(now + Duration::from_secs(2), 8);
        assert_eq!(due.len(), 1);
        assert_eq!(queue.live_count, 2);
        assert_eq!(queue.live_count, sum(&queue));

        let drained = queue.drain();
        assert_eq!(drained.len(), 2);
        assert_eq!(queue.live_count, 0);
        assert_eq!(queue.live_deadline_count(), 0);
    }

    #[tokio::test]
    async fn retained_media_watchdog_sleep_wakes_and_joins_on_close() {
        let scheduler = Arc::new(SetupTeardownDeadlineScheduler::default());
        let task_scheduler = Arc::clone(&scheduler);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        assert!(scheduler.spawn_lifecycle_task(async move {
            let _ = started_tx.send(());
            let expired = task_scheduler
                .sleep_or_closed(Duration::from_secs(60))
                .await;
            let _ = result_tx.send(expired);
        }));
        started_rx.await.expect("media watchdog sleep started");

        scheduler
            .close_and_wait(Duration::from_secs(1))
            .await
            .expect("close woke and joined retained media watchdog");
        assert!(!result_rx.await.expect("watchdog returned close outcome"));
        assert_eq!(scheduler.tasks.count(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn exact_terminal_release_cancels_future_deadline_without_crossing_reuse() {
        let coordinator = UnifiedCoordinator::new(
            Config::local("terminal-release-deadline-cancel", 0)
                .with_setup_teardown_timeout_secs(120),
        )
        .await
        .expect("start deadline-cancellation coordinator");
        let store = Arc::clone(&coordinator.helpers.state_machine.store);
        let session_id = SessionId::from("terminal-release-reused-deadline-id");

        store
            .create_session(session_id.clone(), Role::UAC, false)
            .await
            .expect("create deadline generation A");
        let generation_a = store
            .lifecycle_handle(&session_id)
            .expect("capture deadline generation A");
        let entered_a = Instant::now();
        store
            .update_session_exact_with(&generation_a, None, |session| {
                session.call_state = CallState::Initiating;
                session.entered_state_at = entered_a;
            })
            .expect("arm deadline generation A");
        let original_deadline = Instant::now() + Duration::from_secs(120);
        assert!(coordinator.setup_teardown_scheduler.schedule(
            original_deadline,
            generation_a.clone(),
            entered_a,
            SetupTeardownWatchdogKind::OutboundSetup,
        ));
        assert_eq!(
            coordinator.setup_teardown_scheduler.len(),
            1,
            "generation A owns one future deadline"
        );

        coordinator
            .release_after_observed_terminal_exact(&generation_a)
            .await;
        assert!(
            Instant::now() < original_deadline,
            "release must cancel instead of waiting for the original deadline"
        );
        assert_eq!(
            coordinator.setup_teardown_scheduler.len(),
            0,
            "exact terminal release must immediately drain pending_deadlines"
        );
        assert!(store.lifecycle_handle(&session_id).is_none());

        assert!(
            store.authority().elapse_reuse_horizon_for_test(&session_id),
            "expire the generation-A raw-ID reuse fence"
        );
        store
            .create_session(session_id.clone(), Role::UAC, false)
            .await
            .expect("create deadline generation B");
        let generation_b = store
            .lifecycle_handle(&session_id)
            .expect("capture deadline generation B");
        assert_ne!(generation_a, generation_b);
        let entered_b = Instant::now();
        store
            .update_session_exact_with(&generation_b, None, |session| {
                session.call_state = CallState::Initiating;
                session.entered_state_at = entered_b;
            })
            .expect("arm deadline generation B");
        assert!(coordinator.setup_teardown_scheduler.schedule(
            Instant::now() + Duration::from_secs(120),
            generation_b.clone(),
            entered_b,
            SetupTeardownWatchdogKind::OutboundSetup,
        ));

        let stale_generation_a = coordinator.setup_teardown_deadline_cancellation();
        stale_generation_a.begin_lifetime_close(&generation_a);
        stale_generation_a.finish_lifetime_close(&generation_a);
        assert_eq!(
            coordinator.setup_teardown_scheduler.len(),
            1,
            "stale generation-A cancellation must not remove generation B"
        );
        assert_eq!(
            store.lifecycle_handle(&session_id),
            Some(generation_b.clone())
        );

        coordinator
            .release_after_observed_terminal_exact(&generation_b)
            .await;
        assert_eq!(coordinator.setup_teardown_scheduler.len(), 0);
        coordinator
            .shutdown_gracefully(Some(Duration::ZERO))
            .await
            .expect("deadline-cancellation coordinator shut down");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn setup_deadline_paused_before_dispatch_rejects_raw_id_reuse() {
        let coordinator = UnifiedCoordinator::new(Config::local("setup-timeout-exact", 0))
            .await
            .expect("start setup-timeout exact coordinator");
        let store = Arc::clone(&coordinator.helpers.state_machine.store);
        let session_id = SessionId::from("setup-timeout-reused-id");
        store
            .create_session(session_id.clone(), Role::UAC, false)
            .await
            .expect("create original setup-timeout lifetime");
        let original = store
            .lifecycle_handle(&session_id)
            .expect("original setup-timeout handle");
        let entered_state_at = Instant::now();
        store
            .update_session_exact_with(&original, None, |session| {
                session.call_state = crate::types::CallState::Initiating;
                session.entered_state_at = entered_state_at;
            })
            .expect("arm original setup-timeout lifetime");

        coordinator
            .setup_teardown_scheduler
            .pause_next_fire_for_test();
        let firing_coordinator = Arc::clone(&coordinator);
        let stale_deadline = SetupTeardownDeadline {
            deadline: Instant::now(),
            sequence: 0,
            handle: original.clone(),
            entered_state_at,
            kind: SetupTeardownWatchdogKind::OutboundSetup,
        };
        let fire = tokio::spawn(async move {
            firing_coordinator
                .fire_setup_teardown_deadline(stale_deadline)
                .await;
        });
        tokio::time::timeout(
            Duration::from_secs(2),
            coordinator
                .setup_teardown_scheduler
                .wait_for_paused_fire_for_test(),
        )
        .await
        .expect("setup timeout reached its pre-dispatch pause");

        store
            .remove_session_exact(&original)
            .await
            .expect("retire original setup-timeout lifetime while fire is paused");
        assert!(
            store.authority().elapse_reuse_horizon_for_test(&session_id),
            "expire the setup-timeout raw-ID reuse fence"
        );
        store
            .create_session(session_id.clone(), Role::UAC, false)
            .await
            .expect("reuse setup-timeout raw identifier");
        let replacement = store
            .lifecycle_handle(&session_id)
            .expect("replacement setup-timeout handle");
        assert_ne!(original, replacement);
        store
            .update_session_exact_with(&replacement, None, |session| {
                session.call_state = crate::types::CallState::Initiating;
                session.entered_state_at = Instant::now();
            })
            .expect("arm replacement setup-timeout lifetime");

        coordinator
            .setup_teardown_scheduler
            .resume_paused_fire_for_test();
        tokio::time::timeout(Duration::from_secs(2), fire)
            .await
            .expect("stale setup-timeout fire completed")
            .expect("stale setup-timeout fire task joined");

        assert_eq!(
            store.lifecycle_handle(&session_id),
            Some(replacement.clone())
        );
        assert_eq!(
            store
                .get_session_exact(&replacement)
                .await
                .expect("replacement setup-timeout lifetime remains live")
                .call_state,
            crate::types::CallState::Initiating,
            "stale setup timeout crossed raw-ID reuse"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn active_media_timeout_paused_before_dispatch_rejects_raw_id_reuse() {
        let coordinator = UnifiedCoordinator::new(Config::local("media-timeout-exact", 0))
            .await
            .expect("start active-media exact coordinator");
        let store = Arc::clone(&coordinator.helpers.state_machine.store);
        let session_id = SessionId::from("media-timeout-reused-id");
        store
            .create_session(session_id.clone(), Role::UAS, false)
            .await
            .expect("create original active-media lifetime");
        let original = store
            .lifecycle_handle(&session_id)
            .expect("original active-media handle");
        store
            .update_session_exact_with(&original, None, |session| {
                session.call_state = crate::types::CallState::Active;
                session.entered_state_at = Instant::now();
            })
            .expect("arm original active-media lifetime");
        assert!(
            store.get_session_snapshot_exact(&original).is_ok(),
            "active-media preflight must accept the original exact lifetime"
        );

        let retained_coordinator = Arc::clone(&coordinator);
        let stale_handle = original.clone();
        let (paused_tx, paused_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
        let fire = tokio::spawn(async move {
            let _ = paused_tx.send(());
            let _ = resume_rx.await;
            retained_coordinator
                .hangup_exact_with_reason(&stale_handle, "Active call released after media timeout")
                .await
        });
        paused_rx
            .await
            .expect("active-media timeout reached its pre-dispatch pause");

        store
            .remove_session_exact(&original)
            .await
            .expect("retire original active-media lifetime while fire is paused");
        assert!(
            store.authority().elapse_reuse_horizon_for_test(&session_id),
            "expire the active-media raw-ID reuse fence"
        );
        store
            .create_session(session_id.clone(), Role::UAS, false)
            .await
            .expect("reuse active-media raw identifier");
        let replacement = store
            .lifecycle_handle(&session_id)
            .expect("replacement active-media handle");
        assert_ne!(original, replacement);
        store
            .update_session_exact_with(&replacement, None, |session| {
                session.call_state = crate::types::CallState::Active;
                session.entered_state_at = Instant::now();
            })
            .expect("arm replacement active-media lifetime");

        let _ = resume_tx.send(());
        let dispatch_error = tokio::time::timeout(Duration::from_secs(2), fire)
            .await
            .expect("stale active-media fire completed")
            .expect("stale active-media fire task joined")
            .expect_err("stale active-media handle must fail closed");
        assert!(
            dispatch_error.to_string().contains("not current")
                || dispatch_error.to_string().contains("not found")
                || dispatch_error.to_string().contains("stale"),
            "unexpected stale active-media error: {dispatch_error}"
        );
        assert_eq!(
            store.lifecycle_handle(&session_id),
            Some(replacement.clone())
        );
        assert_eq!(
            store
                .get_session_exact(&replacement)
                .await
                .expect("replacement active-media lifetime remains live")
                .call_state,
            crate::types::CallState::Active,
            "stale active-media timeout crossed raw-ID reuse"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn earlier_deadline_wakes_runner_without_waking_media_waiter() {
        let coordinator = UnifiedCoordinator::new(Config::local("split-watchdog-notifies", 0))
            .await
            .expect("start split-notify coordinator");
        let store = &coordinator.helpers.state_machine.store;

        let late = SessionId::new();
        store
            .create_session(late.clone(), Role::UAC, false)
            .await
            .expect("create late-deadline session");
        let late_entered_at = Instant::now();
        store
            .update_session_with(&late, |session| {
                session.call_state = crate::types::CallState::Initiating;
                session.entered_state_at = late_entered_at;
            })
            .await
            .expect("arm late-deadline state");
        let late_handle = store
            .lifecycle_handle(&late)
            .expect("late-deadline exact handle");
        let late_deadline = Instant::now() + Duration::from_secs(60);
        assert!(coordinator.setup_teardown_scheduler.schedule(
            late_deadline,
            late_handle,
            late_entered_at,
            SetupTeardownWatchdogKind::OutboundSetup,
        ));
        tokio::time::timeout(
            Duration::from_secs(2),
            coordinator
                .setup_teardown_scheduler
                .wait_for_runner_deadline_for_test(late_deadline),
        )
        .await
        .expect("runner began sleeping on late deadline");

        let media_scheduler = Arc::clone(&coordinator.setup_teardown_scheduler);
        let task_scheduler = Arc::clone(&media_scheduler);
        let (media_started_tx, media_started_rx) = tokio::sync::oneshot::channel();
        let (media_result_tx, mut media_result_rx) = tokio::sync::oneshot::channel();
        assert!(media_scheduler.spawn_lifecycle_task(async move {
            let _ = media_started_tx.send(());
            let expired = task_scheduler
                .sleep_or_closed(Duration::from_secs(60))
                .await;
            let _ = media_result_tx.send(expired);
        }));
        media_started_rx.await.expect("media waiter started");

        let early = SessionId::new();
        store
            .create_session(early.clone(), Role::UAC, false)
            .await
            .expect("create early-deadline session");
        let early_entered_at = Instant::now();
        store
            .update_session_with(&early, |session| {
                session.call_state = crate::types::CallState::Initiating;
                session.entered_state_at = early_entered_at;
            })
            .await
            .expect("arm early-deadline state");
        let early_handle = store
            .lifecycle_handle(&early)
            .expect("early-deadline exact handle");
        let mut early_lifecycle = coordinator.lifecycle_watcher_exact(&early_handle);
        assert!(coordinator.setup_teardown_scheduler.schedule(
            Instant::now() + Duration::from_millis(50),
            early_handle.clone(),
            early_entered_at,
            SetupTeardownWatchdogKind::OutboundSetup,
        ));

        tokio::time::timeout(Duration::from_secs(2), early_lifecycle.changed())
            .await
            .expect("earlier deadline fired while runner had a later timer")
            .expect("early lifecycle remained observable");
        let completion = match coordinator
            .app_event_publisher
            .claim_exact_terminal(&early_handle)
        {
            ExactTerminalClaim::Observer(observer) => observer.wait().await,
            ExactTerminalClaim::Owner(_) => {
                panic!("earlier deadline must already own exact terminal release")
            }
        };
        exact_terminal_completion_result(completion)
            .expect("earlier deadline exact release completed");
        assert!(matches!(
            media_result_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));

        coordinator
            .shutdown_gracefully(Some(Duration::ZERO))
            .await
            .expect("split-notify coordinator shut down");
        assert!(!media_result_rx.await.expect("media waiter observed close"));
        assert!(
            store.lifecycle_handle(&late).is_some(),
            "later deadline must be drained rather than fired"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shared_setup_teardown_scheduler_fires_disarms_and_drains_exactly() {
        let coordinator = UnifiedCoordinator::new(
            Config::local("shared-watchdog-scheduler", 0).with_setup_teardown_timeout_secs(1),
        )
        .await
        .expect("start watchdog test coordinator");
        let store = &coordinator.helpers.state_machine.store;

        let firing = SessionId::new();
        store
            .create_session(firing.clone(), Role::UAC, false)
            .await
            .expect("create firing session");
        store
            .update_session_with(&firing, |session| {
                session.call_state = crate::types::CallState::Initiating;
                session.entered_state_at = Instant::now();
            })
            .await
            .expect("arm firing state");
        let firing_handle = store
            .lifecycle_handle(&firing)
            .expect("firing fixture handle");
        let mut firing_lifecycle = coordinator.lifecycle_watcher_exact(&firing_handle);
        coordinator
            .schedule_setup_teardown_timeout_if_current(
                &firing,
                SetupTeardownWatchdogKind::OutboundSetup,
            )
            .await;

        let changed = SessionId::new();
        store
            .create_session(changed.clone(), Role::UAC, false)
            .await
            .expect("create changed-state session");
        store
            .update_session_with(&changed, |session| {
                session.call_state = crate::types::CallState::Initiating;
                session.entered_state_at = Instant::now();
            })
            .await
            .expect("arm changed-state session");
        coordinator
            .schedule_setup_teardown_timeout_if_current(
                &changed,
                SetupTeardownWatchdogKind::OutboundSetup,
            )
            .await;
        store
            .update_session_with(&changed, |session| {
                session.call_state = crate::types::CallState::Active;
                session.entered_state_at = Instant::now();
            })
            .await
            .expect("advance changed-state session");

        let stale = SessionId::new();
        store
            .create_session(stale.clone(), Role::UAC, false)
            .await
            .expect("create stale-handle session");
        let stale_handle = store
            .lifecycle_handle(&stale)
            .expect("stale fixture current handle")
            .with_next_slot_revision_for_test();
        assert!(
            !coordinator.setup_teardown_scheduler.schedule(
                Instant::now() + Duration::from_millis(100),
                stale_handle,
                Instant::now(),
                SetupTeardownWatchdogKind::OutboundSetup,
            ),
            "stale exact lifetime must be rejected at deadline admission"
        );

        tokio::time::timeout(Duration::from_secs(4), firing_lifecycle.changed())
            .await
            .expect("firing watchdog lifecycle deadline")
            .expect("firing watchdog lifecycle remains observable");
        let completion = match coordinator
            .app_event_publisher
            .claim_exact_terminal(&firing_handle)
        {
            ExactTerminalClaim::Observer(observer) => {
                tokio::time::timeout(Duration::from_secs(4), observer.wait())
                    .await
                    .expect("firing watchdog exact release deadline")
            }
            ExactTerminalClaim::Owner(_) => {
                panic!("terminal lifecycle path must already own the exact release")
            }
        };
        exact_terminal_completion_result(completion)
            .expect("firing watchdog exact release must complete");
        // The changed-state deadline falls due together with the firing
        // one. The runner disarms it on its own pass, which can trail the
        // firing lifetime's release on a starved runtime.
        let drain_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while coordinator.setup_teardown_scheduler.len() != 0
            && tokio::time::Instant::now() < drain_deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(coordinator.setup_teardown_scheduler.len(), 0);
        assert!(
            store.lifecycle_handle(&firing).is_none(),
            "the one current deadline must fire and release its exact lifetime"
        );
        assert!(
            store.lifecycle_handle(&changed).is_some(),
            "a state/revision change must disarm instead of firing"
        );
        assert!(
            store.lifecycle_handle(&stale).is_some(),
            "a stale exact handle must not target the current lifetime"
        );

        let shutdown = SessionId::new();
        store
            .create_session(shutdown.clone(), Role::UAC, false)
            .await
            .expect("create shutdown session");
        let shutdown_handle = store
            .lifecycle_handle(&shutdown)
            .expect("shutdown fixture handle");
        assert!(coordinator.setup_teardown_scheduler.schedule(
            Instant::now() + Duration::from_secs(60),
            shutdown_handle,
            Instant::now(),
            SetupTeardownWatchdogKind::OutboundSetup,
        ));
        coordinator.shutdown();
        let shutdown_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while coordinator.setup_teardown_scheduler.len() != 0
            && tokio::time::Instant::now() < shutdown_deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(coordinator.setup_teardown_scheduler.len(), 0);
        assert!(
            store.lifecycle_handle(&shutdown).is_some(),
            "shutdown must drain a future deadline without firing it"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn graceful_shutdown_joins_claimed_watchdog_before_stopping_dependencies() {
        let coordinator = UnifiedCoordinator::new(Config::local("watchdog-drain-join", 0))
            .await
            .expect("start watchdog drain coordinator");
        let store = &coordinator.helpers.state_machine.store;
        let session_id = SessionId::new();
        store
            .create_session(session_id.clone(), Role::UAC, false)
            .await
            .expect("create firing session");
        let entered_state_at = Instant::now();
        store
            .update_session_with(&session_id, |session| {
                session.call_state = crate::types::CallState::Initiating;
                session.entered_state_at = entered_state_at;
            })
            .await
            .expect("arm firing state");
        let handle = store
            .lifecycle_handle(&session_id)
            .expect("firing session exact handle");

        coordinator
            .setup_teardown_scheduler
            .pause_next_fire_for_test();
        assert!(coordinator.setup_teardown_scheduler.schedule(
            Instant::now(),
            handle,
            entered_state_at,
            SetupTeardownWatchdogKind::OutboundSetup,
        ));
        tokio::time::timeout(
            Duration::from_secs(2),
            coordinator
                .setup_teardown_scheduler
                .wait_for_paused_fire_for_test(),
        )
        .await
        .expect("watchdog fire reached deterministic pause");

        let first_coordinator = Arc::clone(&coordinator);
        let first_shutdown = tokio::spawn(async move {
            first_coordinator
                .shutdown_gracefully(Some(Duration::ZERO))
                .await
        });
        let second_coordinator = Arc::clone(&coordinator);
        let second_shutdown = tokio::spawn(async move {
            second_coordinator
                .shutdown_gracefully(Some(Duration::ZERO))
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while coordinator.setup_teardown_scheduler.is_accepting_for_test() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("shutdown established scheduler close boundary");
        assert!(!first_shutdown.is_finished());
        assert!(!second_shutdown.is_finished());

        coordinator
            .setup_teardown_scheduler
            .resume_paused_fire_for_test();
        tokio::time::timeout(Duration::from_secs(4), first_shutdown)
            .await
            .expect("first graceful shutdown joined watchdog")
            .expect("first shutdown task joined")
            .expect("first graceful shutdown succeeded");
        tokio::time::timeout(Duration::from_secs(4), second_shutdown)
            .await
            .expect("second graceful shutdown joined shared attempt")
            .expect("second shutdown task joined")
            .expect("second graceful shutdown succeeded");
        assert!(
            store.lifecycle_handle(&session_id).is_none(),
            "graceful shutdown must wait through exact terminal release"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn graceful_shutdown_drains_future_deadline_and_rejects_new_schedule() {
        let coordinator = UnifiedCoordinator::new(Config::local("watchdog-future-drain", 0))
            .await
            .expect("start future-drain coordinator");
        let store = &coordinator.helpers.state_machine.store;
        let session_id = SessionId::new();
        store
            .create_session(session_id.clone(), Role::UAC, false)
            .await
            .expect("create future-deadline session");
        let handle = store
            .lifecycle_handle(&session_id)
            .expect("future-deadline exact handle");
        assert!(coordinator.setup_teardown_scheduler.schedule(
            Instant::now() + Duration::from_secs(60),
            handle.clone(),
            Instant::now(),
            SetupTeardownWatchdogKind::OutboundSetup,
        ));

        coordinator
            .shutdown_gracefully(Some(Duration::ZERO))
            .await
            .expect("graceful shutdown drained future deadline");
        assert_eq!(coordinator.setup_teardown_scheduler.len(), 0);
        assert!(
            store.lifecycle_handle(&session_id).is_some(),
            "a future deadline must be disarmed without firing"
        );
        assert!(!coordinator.setup_teardown_scheduler.schedule(
            Instant::now(),
            handle,
            Instant::now(),
            SetupTeardownWatchdogKind::OutboundSetup,
        ));
        assert_eq!(coordinator.setup_teardown_scheduler.len(), 0);
    }

    /// A peer BYE holds the session lane while its CleanupMedia action stops
    /// media; the media pump fails and its owner asks for a local hangup,
    /// which reads the still-Active snapshot and queues on the lane. When the
    /// lane is released the session is Terminated, HangupCall has no
    /// transition and no BYE is sent. The hangup must finish at once instead
    /// of waiting the non-INVITE timeout for a confirmation of that never-sent
    /// BYE (which delays the call's terminal and keeps the setup/teardown
    /// scheduler from draining at shutdown).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hangup_that_loses_the_lane_to_a_peer_bye_does_not_join_a_bye_it_never_sent() {
        let coordinator = UnifiedCoordinator::new(Config::local("hangup-lost-lane", 0))
            .await
            .expect("start lost-lane hangup coordinator");
        let store = Arc::clone(&coordinator.helpers.state_machine.store);
        let session_id = SessionId::from("hangup-lost-lane-session");
        let created = store
            .create_session(session_id.clone(), Role::UAS, false)
            .await
            .expect("create lost-lane session");
        let handle = created
            .lifecycle_handle
            .expect("capture lost-lane exact lifetime");
        store
            .update_session_exact_with(&handle, None, |session| {
                session.call_state = CallState::Active;
            })
            .expect("place lost-lane session in Active");

        // The peer BYE transition owns the lane.
        let lane = store
            .state_machine_lane_exact(&handle)
            .expect("lost-lane exact state-machine lane");
        let peer_bye = Arc::clone(&lane).lock_owned().await;
        let idle_lane_refs = Arc::strong_count(&lane);

        let hangup = tokio::spawn({
            let coordinator = Arc::clone(&coordinator);
            let handle = handle.clone();
            async move { coordinator.hangup_exact(&handle).await }
        });
        // The hangup snapshots Active before it dispatches; a dispatch waiting
        // for the lane holds its own reference to it. Forced ordering, no sleep.
        tokio::time::timeout(Duration::from_secs(5), async {
            while Arc::strong_count(&lane) == idle_lane_refs {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("hangup queued behind the peer BYE lane");

        // The peer BYE commits Terminated, then releases the lane.
        store
            .update_session_exact_with(&handle, None, |session| {
                session.call_state = CallState::Terminated;
            })
            .expect("commit the peer BYE terminal state");
        drop(peer_bye);

        let joined = tokio::time::timeout(Duration::from_secs(2), hangup).await;
        assert!(
            matches!(joined, Ok(Ok(Ok(())))),
            "a no-op hangup joined a BYE it never sent: {joined:?}"
        );
        assert!(
            !coordinator
                .dialog_adapter
                .has_outgoing_bye_after_exact(&handle, 0),
            "the lost-lane hangup must not have dispatched a BYE"
        );
        coordinator
            .shutdown_gracefully(Some(Duration::ZERO))
            .await
            .expect("no retained hangup task is left to drain");
    }

    #[tokio::test]
    async fn hangup_without_exact_lifetime_fails_before_raw_id_reuse() {
        let coordinator = UnifiedCoordinator::new(Config::local("hangup-reuse-fence", 0))
            .await
            .expect("start hangup reuse coordinator");
        let reused = SessionId("hangup-reuse-fence-session".to_string());
        assert!(matches!(
            coordinator.hangup(&reused).await,
            Err(SessionError::SessionNotFound(_))
        ));

        coordinator
            .helpers
            .state_machine
            .store
            .create_session(reused.clone(), Role::UAC, false)
            .await
            .expect("reuse raw id after rejected hangup");
        tokio::task::yield_now().await;
        assert!(
            coordinator
                .helpers
                .state_machine
                .store
                .lifecycle_handle(&reused)
                .is_some(),
            "rejected raw-id hangup must not leave detached work targeting a later lifetime"
        );
        coordinator
            .shutdown_gracefully(Some(Duration::ZERO))
            .await
            .expect("hangup reuse coordinator shut down");
    }

    #[test]
    fn coordinator_in_dialog_builder_facades_capture_at_construction() {
        let source = include_str!("unified.rs");
        for (method, builder) in [
            ("bye", "ByeBuilder"),
            ("cancel", "CancelBuilder"),
            ("refer", "ReferBuilder"),
            ("notify", "NotifyBuilder"),
            ("info", "InfoBuilder"),
            ("update", "UpdateBuilder"),
            ("reinvite", "ReInviteBuilder"),
        ] {
            let start = format!("    pub fn {method}(");
            let body = source
                .split(&start)
                .nth(1)
                .and_then(|tail| tail.split("\n    /// Begin building").next())
                .unwrap_or_else(|| panic!("missing UnifiedCoordinator::{method} source"));
            assert!(
                body.contains("store.lifecycle_handle(session)"),
                "UnifiedCoordinator::{method} did not capture the exact lifetime at builder construction"
            );
            assert!(
                body.contains(&format!("{builder}::new_captured")),
                "UnifiedCoordinator::{method} did not pass captured authority to {builder}"
            );
        }
    }

    #[tokio::test]
    async fn coordinator_in_dialog_builders_cannot_target_a_reused_generation() {
        fn assert_generation_unchanged(
            store: &SessionStore,
            handle: &crate::session_registry::SessionRegistryHandle,
            expected_state: CallState,
            expected_revision: u64,
            label: &str,
        ) {
            let snapshot = store
                .get_session_snapshot_exact(handle)
                .unwrap_or_else(|_| panic!("generation B disappeared after stale {label}"));
            assert_eq!(
                snapshot.call_state, expected_state,
                "generation-A {label} builder changed generation B state"
            );
            assert_eq!(
                snapshot.revision(),
                expected_revision,
                "generation-A {label} builder committed against generation B"
            );
        }

        let coordinator = UnifiedCoordinator::new(Config::local("builder-reuse-fence", 0))
            .await
            .expect("start builder reuse coordinator");
        let store = Arc::clone(&coordinator.helpers.state_machine.store);
        let call_id = CallId::from("coordinator-builder-reused-id");
        store
            .create_session(call_id.clone(), Role::UAC, false)
            .await
            .expect("create generation A");
        let generation_a = store
            .lifecycle_handle(&call_id)
            .expect("capture generation A");

        // Every facade is intentionally deferred here. The exact authority
        // must be captured now, before application option staging and await.
        let bye = coordinator.bye(&call_id);
        let cancel = coordinator.cancel(&call_id);
        let refer = coordinator.refer(&call_id, "sip:transfer@example.test");
        let notify = coordinator.notify(&call_id, "refer");
        let info = coordinator.info(&call_id, "application/dtmf-relay");
        let update = coordinator.update(&call_id);
        let reinvite = coordinator.reinvite(&call_id);

        store
            .remove_session_exact(&generation_a)
            .await
            .expect("retire generation A");
        assert!(
            store.authority().elapse_reuse_horizon_for_test(&call_id),
            "expire the raw-id reuse horizon"
        );
        store
            .create_session(call_id.clone(), Role::UAC, false)
            .await
            .expect("create generation B");
        let generation_b = store
            .lifecycle_handle(&call_id)
            .expect("capture generation B");
        assert_ne!(generation_a, generation_b);

        store
            .update_session_exact_with(&generation_b, None, |session| {
                session.call_state = CallState::Initiating;
            })
            .expect("make generation B eligible for CANCEL");
        let before_cancel = store
            .get_session_snapshot_exact(&generation_b)
            .expect("generation B before stale CANCEL")
            .revision();
        assert!(cancel.send().await.is_err());
        assert_generation_unchanged(
            store.as_ref(),
            &generation_b,
            CallState::Initiating,
            before_cancel,
            "CANCEL",
        );

        store
            .update_session_exact_with(&generation_b, None, |session| {
                session.call_state = CallState::Active;
            })
            .expect("make generation B eligible for confirmed in-dialog methods");

        let before_bye = store
            .get_session_snapshot_exact(&generation_b)
            .expect("generation B before stale BYE")
            .revision();
        assert!(bye.send().await.is_err());
        assert_generation_unchanged(
            store.as_ref(),
            &generation_b,
            CallState::Active,
            before_bye,
            "BYE",
        );

        let before_refer = store
            .get_session_snapshot_exact(&generation_b)
            .expect("generation B before stale REFER")
            .revision();
        assert!(refer.send().await.is_err());
        assert_generation_unchanged(
            store.as_ref(),
            &generation_b,
            CallState::Active,
            before_refer,
            "REFER",
        );

        let before_notify = store
            .get_session_snapshot_exact(&generation_b)
            .expect("generation B before stale NOTIFY")
            .revision();
        assert!(notify.send().await.is_err());
        assert_generation_unchanged(
            store.as_ref(),
            &generation_b,
            CallState::Active,
            before_notify,
            "NOTIFY",
        );

        let before_info = store
            .get_session_snapshot_exact(&generation_b)
            .expect("generation B before stale INFO")
            .revision();
        assert!(info.send().await.is_err());
        assert_generation_unchanged(
            store.as_ref(),
            &generation_b,
            CallState::Active,
            before_info,
            "INFO",
        );

        let before_update = store
            .get_session_snapshot_exact(&generation_b)
            .expect("generation B before stale UPDATE")
            .revision();
        assert!(update.send().await.is_err());
        assert_generation_unchanged(
            store.as_ref(),
            &generation_b,
            CallState::Active,
            before_update,
            "UPDATE",
        );

        let before_reinvite = store
            .get_session_snapshot_exact(&generation_b)
            .expect("generation B before stale re-INVITE")
            .revision();
        assert!(reinvite.send().await.is_err());
        assert_generation_unchanged(
            store.as_ref(),
            &generation_b,
            CallState::Active,
            before_reinvite,
            "re-INVITE",
        );

        coordinator
            .shutdown_gracefully(Some(Duration::ZERO))
            .await
            .expect("builder reuse coordinator shut down");
    }

    impl std::fmt::Debug for CanaryTracePolicy {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter
                .debug_tuple("CanaryTracePolicy")
                .field(&self.0)
                .finish()
        }
    }

    impl TraceRedactor for CanaryTracePolicy {
        fn redact(&self, _header: &HeaderName, _value: &str) -> RedactionDecision {
            RedactionDecision::Keep
        }
    }

    #[test]
    fn a_peer_policy_and_ice_are_refused_together() {
        use crate::adapters::ice_adapter::SipIcePolicy;
        let mut config = Config::local("alice", 5060);
        assert!(matches!(config.ice, SipIcePolicy::Disabled));
        config.dialog_peers = Some(Default::default());
        config.validate().unwrap();
        for ice in [SipIcePolicy::Lite, SipIcePolicy::Full] {
            config.ice = ice;
            assert!(config.validate().is_err());
        }
        config.dialog_peers = None;
        config.validate().unwrap();
    }

    #[test]
    fn transaction_command_channel_default_is_small_and_configurable() {
        assert_eq!(Config::DEFAULT_SIP_TRANSACTION_COMMAND_CHANNEL_CAPACITY, 32);
        let config =
            Config::local("alice", 5060).with_sip_transaction_command_channel_capacity(256);
        assert_eq!(config.sip_transaction_command_channel_capacity, Some(256));
        config.validate().expect("valid command channel capacity");
    }

    #[test]
    fn inbound_tls_client_auth_is_disabled_by_default_and_validated_when_enabled() {
        use rvoip_sip_transport::transport::tls::{TlsClientAuthMode, TlsServerClientAuthConfig};

        let default = Config::local("alice", 5060);
        assert_eq!(
            default.tls_server_client_auth.mode,
            TlsClientAuthMode::Disabled
        );

        let no_listener = Config::local("alice", 5060)
            .require_tls_client_certificate("client-ca.pem")
            .validate()
            .expect_err("client auth without a TLS listener must fail");
        assert!(matches!(
            no_listener,
            SessionError::ConfigError(ref detail) if detail.contains("requires a SIP TLS listener")
        ));

        let missing_ca = Config::local("alice", 5060)
            .tls_reachable_contact(
                "127.0.0.1:5061".parse().unwrap(),
                "server.pem",
                "server-key.pem",
            )
            .with_tls_server_client_auth(TlsServerClientAuthConfig {
                mode: TlsClientAuthMode::Required,
                client_ca_path: None,
            })
            .validate()
            .expect_err("enabled client auth without a CA must fail");
        assert!(matches!(
            missing_ca,
            SessionError::ConfigError(ref detail) if detail.contains("client CA bundle")
        ));

        let valid = Config::local("alice", 5060)
            .tls_reachable_contact(
                "127.0.0.1:5061".parse().unwrap(),
                "server.pem",
                "server-key.pem",
            )
            .verify_optional_tls_client_certificate("client-ca.pem");
        valid.validate().expect("complete inbound client auth");
        assert_eq!(
            valid.tls_server_client_auth.mode,
            TlsClientAuthMode::Optional
        );
    }

    #[test]
    fn transaction_command_channel_capacity_rejects_zero() {
        let error = Config::local("alice", 5060)
            .with_sip_transaction_command_channel_capacity(0)
            .validate()
            .expect_err("zero transaction command channel capacity should fail");
        assert!(matches!(
            error,
            SessionError::ConfigError(ref detail)
                if detail.contains("sip_transaction_command_channel_capacity")
        ));
    }

    #[test]
    fn high_cps_profile_sets_tunable_transaction_command_capacity() {
        let config = Config::local("alice", 5060).with_high_cps_udp_auto_answer(8000);
        assert_eq!(config.sip_transaction_command_channel_capacity, Some(1000));

        let overridden = Config::local("alice", 5060)
            .with_sip_transaction_command_channel_capacity(64)
            .with_high_cps_udp_auto_answer(8000);
        assert_eq!(
            overridden.sip_transaction_command_channel_capacity,
            Some(64)
        );
    }

    #[test]
    fn g729_annex_b_defaults_enabled_and_is_configurable() {
        let config = Config::local("alice", 5060);
        assert!(config.g729_annex_b);

        let config = Config::local("alice", 5060).with_g729_annex_b(false);
        assert!(!config.g729_annex_b);
    }

    #[cfg(feature = "g729")]
    #[test]
    fn g729_payload_is_valid_when_feature_enabled() {
        let mut config = Config::local("alice", 5060);
        config.offered_codecs = vec![18, 101];
        config.validate().expect("g729 feature should allow PT18");
    }

    #[cfg(not(feature = "g729"))]
    #[test]
    fn g729_payload_requires_feature() {
        let mut config = Config::local("alice", 5060);
        config.offered_codecs = vec![18, 101];
        let error = config
            .validate()
            .expect_err("PT18 should require the g729 feature");
        assert!(matches!(
            error,
            SessionError::ConfigError(ref detail) if detail.contains("`g729` feature")
        ));
    }

    #[cfg(feature = "opus")]
    #[test]
    fn opus_payload_is_valid_when_feature_enabled() {
        let mut config = Config::local("alice", 5060);
        config.offered_codecs = vec![111, 101];
        config.validate().expect("opus feature should allow PT111");
    }

    #[cfg(not(feature = "opus"))]
    #[test]
    fn opus_payload_requires_feature() {
        let mut config = Config::local("alice", 5060);
        config.offered_codecs = vec![111, 101];
        let error = config
            .validate()
            .expect_err("PT111 should require the opus feature");
        assert!(matches!(
            error,
            SessionError::ConfigError(ref detail) if detail.contains("`opus` feature")
        ));
    }

    #[test]
    fn active_call_media_watchdogs_are_disabled_by_default_and_configurable() {
        let config = Config::local("alice", 5060);
        assert_eq!(config.active_call_no_media_timeout_secs, 0);
        assert_eq!(config.active_call_media_idle_timeout_secs, 0);

        assert!(!config.active_call_rtcp_counts_as_media);

        let config = config
            .with_active_call_no_media_timeout_secs(60)
            .with_active_call_media_idle_timeout_secs(90)
            .with_active_call_rtcp_counts_as_media(true);
        assert_eq!(config.active_call_no_media_timeout_secs, 60);
        assert_eq!(config.active_call_media_idle_timeout_secs, 90);
        assert!(config.active_call_rtcp_counts_as_media);
        config.validate().expect("valid media watchdog timeouts");
    }

    #[test]
    fn rtcp_reporting_options_are_off_by_default_and_configurable() {
        for config in [
            Config::local("alice", 5060),
            Config::on("alice", "127.0.0.1".parse().unwrap(), 5060),
        ] {
            assert!(!config.rtcp_xr_voip_metrics);
            assert!(!config.rtcp_reduced_minimum_interval);
            assert!(!config.active_call_rtcp_counts_as_media);
        }
        let config = Config::local("alice", 5060)
            .with_rtcp_xr_voip_metrics(true)
            .with_rtcp_reduced_minimum_interval(true);
        assert!(config.rtcp_xr_voip_metrics);
        assert!(config.rtcp_reduced_minimum_interval);
        config.validate().expect("valid RTCP reporting options");
    }

    #[test]
    fn diagnostic_debug_omits_config_auth_routing_and_registration_secrets() {
        let mut config = Config::local("local-name-secret", 5060);
        config.local_uri = "sip:local-uri-secret@example.invalid".into();
        config.state_table_path = Some("state-table-secret".into());
        config.credentials = Some(crate::types::Credentials::new(
            "credential-user-secret",
            "credential-password-secret",
        ));
        config.auth = Some(crate::auth::SipClientAuth::bearer_token(
            "bearer-policy-secret",
        ));
        config.pai_uri = Some("sip:pai-secret@example.invalid".into());
        config.outbound_proxy_uri = Some("sip:proxy-secret@example.invalid".into());
        config.sip_instance = Some("instance-secret".into());
        config.contact_uri = Some("sip:contact-secret@example.invalid".into());
        config.tls_cert_path = Some("/cert/path-secret.pem".into());
        config.tls_key_path = Some("/key/path-secret.pem".into());
        config.tls_client_cert_path = Some("/client-cert/path-secret.pem".into());
        config.tls_client_key_path = Some("/client-key/path-secret.pem".into());
        config.tls_extra_ca_path = Some("/ca/path-secret.pem".into());
        config.tls_server_client_auth =
            rvoip_sip_transport::transport::tls::TlsServerClientAuthConfig::required(
                "/client-ca/path-secret.pem",
            );
        config.stun_server = Some("stun-secret.example.invalid".into());
        config.trace_redaction = Some(Arc::new(CanaryTracePolicy("trace-policy-secret")));

        let config_debug = format!("{config:?}");
        for secret in [
            "local-name-secret",
            "local-uri-secret",
            "state-table-secret",
            "credential-user-secret",
            "credential-password-secret",
            "bearer-policy-secret",
            "pai-secret",
            "proxy-secret",
            "instance-secret",
            "contact-secret",
            "path-secret",
            "stun-secret",
            "trace-policy-secret",
        ] {
            assert!(
                !config_debug.contains(secret),
                "Config Debug leaked {secret}"
            );
        }
        assert!(config_debug.contains("credentials_configured: true"));
        assert!(config_debug.contains("auth_configured: true"));
        assert!(config_debug.contains("outbound_proxy_configured: true"));
        assert!(config_debug.contains("tls_key_configured: true"));
        assert!(config_debug.contains("tls_server_client_auth_mode: Required"));

        let retry = OobAuthRetry {
            header_name: "Authorization-secret".into(),
            header_value: "header-value-secret".into(),
            cseq: 7,
            call_id: Some("call-routing-secret".into()),
            from_tag: Some("from-tag-secret".into()),
            nonce: "nonce-secret".into(),
            stale: true,
        };
        let retry_debug = format!("{retry:?}");
        for secret in [
            "Authorization-secret",
            "header-value-secret",
            "call-routing-secret",
            "from-tag-secret",
            "nonce-secret",
        ] {
            assert!(!retry_debug.contains(secret), "retry Debug leaked {secret}");
        }
        assert!(retry_debug.contains("nonce_configured: true"));
        assert!(retry_debug.contains("stale: true"));

        let registration = Registration::new(
            "sip:registrar-secret@example.invalid",
            "registration-user-secret",
            "registration-password-secret",
        )
        .from_uri("sip:from-secret@example.invalid")
        .contact_uri("sip:registration-contact-secret@example.invalid");
        let registration_debug = format!("{registration:?}");
        for secret in [
            "registrar-secret",
            "registration-user-secret",
            "registration-password-secret",
            "from-secret",
            "registration-contact-secret",
        ] {
            assert!(
                !registration_debug.contains(secret),
                "Registration Debug leaked {secret}"
            );
        }
        assert!(registration_debug.contains("password_configured: true"));

        let session_id = crate::state_table::types::SessionId::new();
        let session_secret = session_id.to_string();
        let handle = RegistrationHandle {
            session_id: session_id.clone(),
        };
        assert!(!format!("{handle:?}").contains(&session_secret));
        let info = RegistrationInfo {
            session_id,
            status: RegistrationStatus::Failed,
            registrar: Some("info-registrar-secret".into()),
            contact: Some("info-contact-secret".into()),
            expires_secs: Some(300),
            next_refresh_in: Some(Duration::from_secs(60)),
            retry_count: 2,
            last_failure: Some("failure-detail-secret".into()),
            accepted_expires_secs: Some(300),
            registered_at: Some(Instant::now()),
            next_refresh_at: Some(Instant::now()),
            service_route: Some(vec!["sip:service-route-secret@example.invalid".into()]),
            pub_gruu: Some("pub-gruu-secret".into()),
            temp_gruu: Some("temp-gruu-secret".into()),
            outbound_flow_active: true,
        };
        let info_debug = format!("{info:?}");
        for secret in [
            &session_secret,
            "info-registrar-secret",
            "info-contact-secret",
            "failure-detail-secret",
            "service-route-secret",
            "pub-gruu-secret",
            "temp-gruu-secret",
        ] {
            assert!(
                !info_debug.contains(secret),
                "RegistrationInfo Debug leaked {secret}"
            );
        }
        assert!(info_debug.contains("status: Failed"));
        assert!(info_debug.contains("service_route_count: 1"));
    }
}

#[cfg(all(test, feature = "perf-tests"))]
mod perf_config_tests {
    use super::{dialog_manager_retention_snapshot, Config};
    use crate::errors::SessionError;
    use rvoip_sip_dialog::manager::core::DialogManagerRetentionCounts;

    #[test]
    fn perf_rss_growth_default_is_ten_mb_per_hour() {
        assert_eq!(Config::DEFAULT_PERF_MAX_RSS_GROWTH_MB_PER_HR, 10.0);
        assert_eq!(
            Config::local("alice", 5060).perf_max_rss_growth_mb_per_hr,
            None
        );
    }

    #[test]
    fn perf_rss_growth_override_validates() {
        let config = Config::local("alice", 5060).with_perf_max_rss_growth_mb_per_hr(2.5);
        assert_eq!(config.perf_max_rss_growth_mb_per_hr, Some(2.5));
        config.validate().expect("valid perf rss threshold");
    }

    #[test]
    fn perf_rss_growth_rejects_invalid_values() {
        let expected_detail = "perf_max_rss_growth_mb_per_hr must be finite and greater than 0";
        for limit in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let config = Config::local("alice", 5060).with_perf_max_rss_growth_mb_per_hr(limit);
            let error = config
                .validate()
                .expect_err("invalid perf rss threshold should fail");
            assert!(
                matches!(
                    &error,
                    SessionError::ConfigError(detail)
                        if detail == expected_detail
                ),
                "unexpected error variant: {error:?}"
            );
            assert_eq!(
                error.to_string(),
                format!("Config error: redacted(bytes={})", expected_detail.len())
            );
        }
    }

    #[test]
    fn perf_dialog_snapshot_exposes_invite_failover_retention_counts() {
        let snapshot = dialog_manager_retention_snapshot(DialogManagerRetentionCounts {
            invite_failover_plans: 2,
            active_invite_failover_by_dialog: 3,
            invite_failover_plans_by_dialog: 4,
            invite_failover_attempts: 5,
            invite_failover_attempts_by_dialog: 6,
            invite_failover_plan_reservations: 7,
            invite_failover_attempt_reservations: 11,
            ..DialogManagerRetentionCounts::default()
        });

        assert_eq!(
            snapshot
                .pointer("/invite_failover_plans")
                .and_then(serde_json::Value::as_u64),
            Some(2)
        );
        assert_eq!(
            snapshot
                .pointer("/active_invite_failover_by_dialog")
                .and_then(serde_json::Value::as_u64),
            Some(3)
        );
        assert_eq!(
            snapshot
                .pointer("/invite_failover_plans_by_dialog")
                .and_then(serde_json::Value::as_u64),
            Some(4)
        );
        assert_eq!(
            snapshot
                .pointer("/invite_failover_attempts")
                .and_then(serde_json::Value::as_u64),
            Some(5)
        );
        assert_eq!(
            snapshot
                .pointer("/invite_failover_attempts_by_dialog")
                .and_then(serde_json::Value::as_u64),
            Some(6)
        );
        assert_eq!(
            snapshot
                .pointer("/invite_failover_plan_reservations")
                .and_then(serde_json::Value::as_u64),
            Some(7)
        );
        assert_eq!(
            snapshot
                .pointer("/invite_failover_attempt_reservations")
                .and_then(serde_json::Value::as_u64),
            Some(11)
        );
    }
}

#[cfg(feature = "perf-tests")]
fn dialog_manager_retention_snapshot(
    counts: rvoip_sip_dialog::manager::core::DialogManagerRetentionCounts,
) -> serde_json::Value {
    serde_json::json!({
        "dialogs": counts.dialogs,
        "dialog_lookup": counts.dialog_lookup,
        "early_dialog_lookup": counts.early_dialog_lookup,
        "terminated_bye_lookup": counts.terminated_bye_lookup,
        "terminated_bye_deadlines": counts.terminated_bye_deadlines,
        "transaction_to_dialog": counts.transaction_to_dialog,
        "transaction_dialog_route_hash": counts.transaction_dialog_route_hash,
        "dialog_invite_transactions": counts.dialog_invite_transactions,
        "invite_failover_plans": counts.invite_failover_plans,
        "active_invite_failover_by_dialog": counts.active_invite_failover_by_dialog,
        "invite_failover_plans_by_dialog": counts.invite_failover_plans_by_dialog,
        "invite_failover_attempts": counts.invite_failover_attempts,
        "invite_failover_attempts_by_dialog": counts.invite_failover_attempts_by_dialog,
        "invite_failover_plan_reservations": counts.invite_failover_plan_reservations,
        "invite_failover_attempt_reservations": counts.invite_failover_attempt_reservations,
        "dialog_server_transactions": counts.dialog_server_transactions,
        "pending_response_transaction_by_dialog": counts.pending_response_transaction_by_dialog,
        "session_to_dialog": counts.session_to_dialog,
        "dialog_to_session": counts.dialog_to_session,
        "reliable_provisional_tasks": counts.reliable_provisional_tasks,
        "session_refresh_tasks": counts.session_refresh_tasks,
        "outbound_flows": counts.outbound_flows,
        "outbound_flow_tasks": counts.outbound_flow_tasks,
        "flow_by_destination": counts.flow_by_destination,
        "flow_by_aor": counts.flow_by_aor,
    })
}

fn default_session_event_dispatcher_workers() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 16)
}

/// Weak handles returned by [`UnifiedCoordinator::shutdown_leak_probes`].
#[cfg(test)]
pub(crate) struct ShutdownLeakProbes {
    pub(crate) state_machine: Weak<StateMachine>,
    pub(crate) dialog_adapter: Weak<DialogAdapter>,
    pub(crate) media_adapter: Weak<MediaAdapter>,
    pub(crate) media_controller: Weak<rvoip_media_core::relay::controller::MediaSessionController>,
    pub(crate) global_coordinator: Weak<GlobalEventCoordinator>,
    pub(crate) dialog_api: Weak<rvoip_sip_dialog::UnifiedDialogApi>,
    pub(crate) dialog_manager: Weak<rvoip_sip_dialog::UnifiedDialogManager>,
    pub(crate) transaction_manager: Weak<rvoip_sip_dialog::transaction::TransactionManager>,
}

#[cfg(test)]
impl ShutdownLeakProbes {
    /// Names of the components that are still alive.
    pub(crate) fn alive(&self) -> Vec<&'static str> {
        let mut alive = Vec::new();
        if self.state_machine.strong_count() > 0 {
            alive.push("state_machine");
        }
        if self.dialog_adapter.strong_count() > 0 {
            alive.push("dialog_adapter");
        }
        if self.media_adapter.strong_count() > 0 {
            alive.push("media_adapter");
        }
        if self.media_controller.strong_count() > 0 {
            alive.push("media_controller");
        }
        if self.global_coordinator.strong_count() > 0 {
            alive.push("global_coordinator");
        }
        if self.dialog_api.strong_count() > 0 {
            alive.push("dialog_api");
        }
        if self.dialog_manager.strong_count() > 0 {
            alive.push("dialog_manager");
        }
        if self.transaction_manager.strong_count() > 0 {
            alive.push("transaction_manager");
        }
        alive
    }
}

/// Lower-level coordinator for SIP sessions, registrations, media, and events.
///
/// `UnifiedCoordinator` is intentionally explicit: most methods take or return
/// a [`SessionId`], and event consumers choose whether to subscribe to all
/// events or filter by session. This makes it suitable for applications that
/// manage more than one call leg at a time.
///
/// Use higher-level wrappers when possible:
///
/// - [`StreamPeer`](crate::api::stream_peer::StreamPeer) for sequential clients
///   and tests.
/// - [`CallbackPeer`](crate::api::callback_peer::CallbackPeer) for reactive
///   servers.
#[allow(dead_code)]
pub struct UnifiedCoordinator {
    /// State machine helpers
    pub(crate) helpers: Arc<StateMachineHelpers>,

    /// Media adapter for audio operations
    media_adapter: Arc<MediaAdapter>,

    /// Dialog adapter for SIP operations
    dialog_adapter: Arc<DialogAdapter>,

    /// Incoming call receiver
    incoming_rx: Arc<RwLock<mpsc::Receiver<IncomingCallInfo>>>,

    /// Global event coordinator — used to publish and subscribe to session API events.
    /// Events are published to the "session_to_app" channel.
    pub(crate) global_coordinator: Arc<GlobalEventCoordinator>,

    /// Single response owner for application-controlled inbound requests.
    session_control_rx:
        tokio::sync::Mutex<Option<mpsc::UnboundedReceiver<crate::adapters::SessionControlEvent>>>,

    /// Becomes true only after a public peer surface claims the control queue.
    session_control_claimed: Arc<AtomicBool>,

    /// Configuration
    config: Config,

    /// Shutdown signal — send `true` to stop all background tasks.
    shutdown_tx: tokio::sync::watch::Sender<bool>,

    /// Cancellation-safe singleflight for ordered dependency shutdown.
    shutdown_flights: CoordinatorShutdownFlights,

    /// Set once a graceful shutdown or an adapter drain starts; read by the
    /// built-in OPTIONS drain policy.
    options_draining: Arc<AtomicBool>,

    /// Per-call lifecycle index for deterministic late waiters.
    lifecycle: LifecycleIndex,

    /// App event publisher that updates lifecycle before global bus delivery.
    app_event_publisher: SessionEventPublisher,

    /// One compact deadline queue shared by every setup/teardown watchdog.
    /// The scheduler task itself retains only a weak coordinator reference.
    setup_teardown_scheduler: Arc<SetupTeardownDeadlineScheduler>,

    /// Strong ownership and one shared deadline queue for application-owned
    /// exact INFO and REGISTER responses. Session-scoped entries carry an
    /// exact generation; standalone REGISTER entries carry only their server
    /// transaction. This keeps an unanswered request resolvable even if every
    /// application clone is dropped off-runtime.
    pending_exact_responses: Arc<PendingExactResponseRegistry>,

    /// SIP_API_DESIGN_2 Phase A: shared session registry so the four
    /// public surfaces can fetch the parsed inbound `Arc<Request>` when
    /// constructing an `IncomingCall`.
    pub(crate) session_registry: Arc<SessionRegistry>,

    /// Synchronous adapter observers for parsed inbound INVITEs. Observers run
    /// before the corresponding public `IncomingCall` event is published so
    /// an adapter can bind context without a cross-channel ordering race.
    inbound_invite_observers: StdMutex<HashMap<u64, InboundInviteObserver>>,
    next_inbound_invite_observer_id: AtomicU64,

    /// Default UAC Digest credentials adopted from the most recent REGISTER
    /// when the application did not configure [`Config::credentials`] /
    /// [`Config::auth`]. This lets a registered client authenticate challenged
    /// in-account requests (INVITE, re-INVITE, BYE, REFER) out of the box —
    /// most PBXes (Asterisk, FreeSWITCH) challenge those as well as REGISTER.
    /// A plain `std::sync::Mutex` because it is only ever locked briefly and
    /// synchronously (no `.await` held); [`config_credentials`](Self::config_credentials)
    /// reads it.
    registered_credentials: std::sync::Mutex<Option<crate::types::Credentials>>,

    /// Cancellation-safe hangup tasks upgrade this weak self-reference before
    /// detaching. The retained task then owns one strong coordinator reference
    /// through dispatch, final-response confirmation, and exact finalization.
    self_weak: OnceLock<Weak<UnifiedCoordinator>>,
}

/// Periodically publish one media-quality sample per call with media
/// (`Config::media_quality_interval`). Holds only a weak controller
/// reference, and exits on coordinator shutdown.
async fn run_media_quality_sampler(
    controller: Weak<rvoip_media_core::relay::controller::MediaSessionController>,
    every: Duration,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The first tick completes immediately; a call has no media to report
    // at that point, so start sampling one interval in.
    tick.tick().await;
    loop {
        if *shutdown.borrow() {
            break;
        }
        tokio::select! {
            _ = tick.tick() => {}
            result = shutdown.changed() => {
                if result.is_err() || *shutdown.borrow() {
                    break;
                }
                continue;
            }
        }
        let Some(controller) = controller.upgrade() else {
            break;
        };
        controller.publish_media_quality_updates().await;
    }
}

async fn run_setup_teardown_deadline_scheduler(
    coordinator: Weak<UnifiedCoordinator>,
    scheduler: Arc<SetupTeardownDeadlineScheduler>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    'scheduler: loop {
        if *shutdown.borrow() {
            break;
        }

        // Register the notification waiter before reading the queue. This
        // closes the insertion-between-peek-and-wait race without retaining a
        // coordinator reference while the scheduler is idle.
        let changed = scheduler.changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();

        match scheduler.next_deadline_if_accepting() {
            None => break,
            Some(Some(deadline)) => {
                #[cfg(test)]
                scheduler.record_runner_waiting_for_test(deadline);
                let sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline));
                tokio::pin!(sleep);
                tokio::select! {
                    _ = &mut changed => {}
                    _ = &mut sleep => {}
                    result = shutdown.changed() => {
                        if result.is_err() || *shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
            Some(None) => {
                tokio::select! {
                    _ = &mut changed => {}
                    result = shutdown.changed() => {
                        if result.is_err() || *shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
        }

        let Some(due) =
            scheduler.take_due_if_accepting(Instant::now(), SETUP_TEARDOWN_DEADLINE_BATCH)
        else {
            break;
        };
        if due.is_empty() {
            continue;
        }
        let Some(coordinator) = coordinator.upgrade() else {
            for _ in due {
                crate::cleanup_diag::record_setup_teardown_watchdog_disarmed();
            }
            break;
        };
        let full_batch = due.len() == SETUP_TEARDOWN_DEADLINE_BATCH;
        let mut due = due.into_iter();
        while let Some(deadline) = due.next() {
            if !coordinator.setup_teardown_deadline_is_current(&deadline) {
                crate::cleanup_diag::record_setup_teardown_watchdog_disarmed();
                continue;
            }
            let permit = loop {
                let changed = scheduler.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if scheduler.next_deadline_if_accepting().is_none() {
                    crate::cleanup_diag::record_setup_teardown_watchdog_disarmed();
                    for _ in due {
                        crate::cleanup_diag::record_setup_teardown_watchdog_disarmed();
                    }
                    break 'scheduler;
                }
                tokio::select! {
                    permit = Arc::clone(&scheduler.fire_slots).acquire_owned() => {
                        match permit {
                            Ok(permit) => break permit,
                            Err(_) => {
                                crate::cleanup_diag::record_setup_teardown_watchdog_disarmed();
                                for _ in due {
                                    crate::cleanup_diag::record_setup_teardown_watchdog_disarmed();
                                }
                                break 'scheduler;
                            }
                        }
                    }
                    _ = &mut changed => {}
                    result = shutdown.changed() => {
                        if result.is_err() || *shutdown.borrow() {
                            crate::cleanup_diag::record_setup_teardown_watchdog_disarmed();
                            for _ in due {
                                crate::cleanup_diag::record_setup_teardown_watchdog_disarmed();
                            }
                            break 'scheduler;
                        }
                    }
                }
            };
            if !coordinator.dispatch_setup_teardown_deadline(deadline, permit) {
                crate::cleanup_diag::record_setup_teardown_watchdog_disarmed();
                for _ in due {
                    crate::cleanup_diag::record_setup_teardown_watchdog_disarmed();
                }
                break 'scheduler;
            }
        }
        drop(coordinator);
        if full_batch {
            tokio::task::yield_now().await;
        }
    }

    scheduler.begin_close();

    // Explicit shutdown and an ungraceful last-owner drop both retire every
    // armed record. This keeps watchdog accounting convergent and releases all
    // generation-qualified identifiers without waiting for their deadlines.
    for _ in scheduler.drain_queued() {
        crate::cleanup_diag::record_setup_teardown_watchdog_disarmed();
    }
}

async fn run_exact_response_deadline_scheduler(
    coordinator: Weak<UnifiedCoordinator>,
    registry: Arc<PendingExactResponseRegistry>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    loop {
        if *shutdown.borrow() {
            break;
        }
        let changed = registry.changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        match registry.next_deadline_if_accepting() {
            None => break,
            Some(Some(deadline)) => {
                let sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline));
                tokio::pin!(sleep);
                tokio::select! {
                    _ = &mut changed => {}
                    _ = &mut sleep => {}
                    result = shutdown.changed() => {
                        if result.is_err() || *shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
            Some(None) => {
                tokio::select! {
                    _ = &mut changed => {}
                    result = shutdown.changed() => {
                        if result.is_err() || *shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
        }

        let Some(due) =
            registry.take_due_if_accepting(Instant::now(), EXACT_RESPONSE_DEADLINE_BATCH)
        else {
            break;
        };
        if due.is_empty() {
            continue;
        }
        let Some(coordinator) = coordinator.upgrade() else {
            break;
        };
        let full_batch = due.len() == EXACT_RESPONSE_DEADLINE_BATCH;
        run_bounded_exact_response_batch(
            due,
            EXACT_RESPONSE_DEADLINE_CONCURRENCY,
            |transaction| {
                let coordinator = Arc::clone(&coordinator);
                let registry = Arc::clone(&registry);
                async move {
                    let _fire = registry.begin_fire();
                    let Some(obligation) = registry.obligation(&transaction) else {
                        return;
                    };
                    let fallback_status = obligation.fallback_status();
                    let outcome = tokio::time::timeout(
                        EXACT_RESPONSE_SEND_ATTEMPT_TIMEOUT,
                        coordinator
                            .author_pending_exact_response(obligation, fallback_status),
                    )
                    .await;
                    let cause = match outcome {
                        Ok(ManagedExactResponseOutcome::Completed) => return,
                        Ok(ManagedExactResponseOutcome::ZeroWireRetryable) => {
                            ExactResponseRetryCause::ZeroWire
                        }
                        Ok(ManagedExactResponseOutcome::Busy) | Err(_) => {
                            ExactResponseRetryCause::BusyOrTimeout
                        }
                    };
                    let plan = registry.retry_plan(&transaction, cause);
                    if plan.slow_path {
                        tracing::warn!(
                            method = %crate::api::incoming::safe_incoming_method_debug_label(transaction.method()),
                            retry_delay_ms = plan.delay.as_millis(),
                            "Exact response fast retry budget exhausted; retaining the obligation on slow retry"
                        );
                    }
                    registry.reschedule(&transaction, plan.delay);
                }
            },
        )
        .await;
        drop(coordinator);
        if full_batch {
            tokio::task::yield_now().await;
        }
    }
}

async fn run_bounded_exact_response_batch<T, F, Fut>(
    items: Vec<T>,
    concurrency: usize,
    operation: F,
) where
    F: FnMut(T) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    use futures::StreamExt;

    futures::stream::iter(items)
        .for_each_concurrent(concurrency, operation)
        .await;
}

async fn author_pending_exact_response_with_adapter(
    dialog_adapter: &DialogAdapter,
    obligation: Arc<crate::api::incoming::ExactResponseObligation>,
    status: u16,
) -> ManagedExactResponseOutcome {
    let Ok(claim) = obligation.claim() else {
        return ManagedExactResponseOutcome::Busy;
    };
    let retire_dialog_pending_index = obligation.lifecycle_handle().is_some();
    let transaction = obligation.transaction().clone();
    let Ok(status_code) = rvoip_sip_core::StatusCode::from_u16(status) else {
        claim.release_after_failure();
        return ManagedExactResponseOutcome::ZeroWireRetryable;
    };
    let result = dialog_adapter
        .dialog_api
        .send_status_response_classified(&transaction, status_code, None)
        .await;
    match result {
        Ok(rvoip_sip_dialog::FinalResponseCompletionDisposition::WrittenSuccessTerminal)
        | Ok(rvoip_sip_dialog::FinalResponseCompletionDisposition::WireUnknownErrorTerminal) => {
            if retire_dialog_pending_index {
                let _ = dialog_adapter
                    .dialog_api
                    .retire_terminal_response_pending_index(&transaction);
            }
            claim.complete();
            ManagedExactResponseOutcome::Completed
        }
        Ok(rvoip_sip_dialog::FinalResponseCompletionDisposition::ZeroWireRetryable) => {
            claim.release_after_failure();
            ManagedExactResponseOutcome::ZeroWireRetryable
        }
        Err(error)
            if error.disposition
                == rvoip_sip_dialog::FinalResponseCompletionDisposition::ZeroWireRetryable =>
        {
            tracing::warn!(
                method = %crate::api::incoming::safe_incoming_method_debug_label(transaction.method()),
                status_code = status,
                "Managed exact final response failed before transport write: {}",
                error.source
            );
            claim.release_after_failure();
            ManagedExactResponseOutcome::ZeroWireRetryable
        }
        Err(error) => {
            if retire_dialog_pending_index {
                let _ = dialog_adapter
                    .dialog_api
                    .retire_terminal_response_pending_index(&transaction);
            }
            tracing::warn!(
                method = %crate::api::incoming::safe_incoming_method_debug_label(transaction.method()),
                status_code = status,
                "Managed exact final response became wire-unknown and will not be retried: {}",
                error.source
            );
            claim.complete();
            ManagedExactResponseOutcome::Completed
        }
    }
}

/// Quiesce one exact lifetime, release its lower resources, and remove only
/// the registry/store slot captured by the caller. Every delayed terminal
/// path uses this helper so a reused raw SessionId can never redirect cleanup.
pub(crate) async fn release_exact_local_resources(
    session_store: Arc<SessionStore>,
    helpers: Arc<StateMachineHelpers>,
    dialog_adapter: Arc<DialogAdapter>,
    media_adapter: Arc<MediaAdapter>,
    pending_exact_responses: Option<Arc<PendingExactResponseRegistry>>,
    setup_teardown_deadlines: Option<SetupTeardownDeadlineCancellation>,
    handle: SessionRegistryHandle,
) -> Result<()> {
    if let Some(deadlines) = setup_teardown_deadlines.as_ref() {
        // Fence the exact generation before any asynchronous drain or store
        // cleanup. A racing scheduler either admits before this lock and is
        // cancelled here, or observes the closing generation and rejects it.
        deadlines.begin_lifetime_close(&handle);
    }
    if let Some(pending) = pending_exact_responses.as_ref() {
        // Close admission under the same lock used by registration before
        // looking at the pending set. Once this returns, no request from this
        // exact generation can appear behind terminal cleanup.
        pending.begin_lifetime_close(&handle);
        pending
            .drain_lifetime(&handle, dialog_adapter.as_ref())
            .await?;
    }
    // A racing exact owner may already have completed removal. Treat absence
    // of this generation as idempotent success; never redirect cleanup to a
    // newer lifetime that reused the raw SessionId.
    if session_store
        .get_session_retained_snapshot_exact(&handle)
        .is_err()
    {
        if let Some(pending) = pending_exact_responses.as_ref() {
            pending.finish_lifetime_close(&handle);
        }
        if let Some(deadlines) = setup_teardown_deadlines.as_ref() {
            deadlines.finish_lifetime_close(&handle);
        }
        return Ok(());
    }
    let teardown = match session_store.quiesce_session_exact(&handle).await {
        Ok(teardown) => teardown,
        Err(_)
            if session_store
                .get_session_retained_snapshot_exact(&handle)
                .is_err() =>
        {
            if let Some(pending) = pending_exact_responses.as_ref() {
                pending.finish_lifetime_close(&handle);
            }
            if let Some(deadlines) = setup_teardown_deadlines.as_ref() {
                deadlines.finish_lifetime_close(&handle);
            }
            return Ok(());
        }
        Err(error) => {
            return Err(SessionError::InternalError(format!(
                "exact session quiesce failed (class=lifecycle): {error}"
            )));
        }
    };
    if let TeardownOutcome::Quarantined { reason, .. } = teardown {
        // `quiesce_session_exact` also joins the retained teardown supervisor.
        // A recoverable deadline can therefore remain as sticky diagnostic
        // evidence after the authority has reached Retired. Let exact removal
        // verify the final phase instead of stranding a reclaimable session.
        tracing::warn!(
            session = %handle.session_id(),
            ?reason,
            "exact teardown reported quarantine; attempting final exact reclamation"
        );
    }

    let dialog_result = dialog_adapter.cleanup_session_exact(&handle).await;
    let media_result = media_adapter.cleanup_session_exact(&handle).await;
    helpers.cleanup_session(handle.session_id()).await;
    dialog_result?;
    media_result?;
    let removal = match session_store.remove_quiesced_session_exact(&handle) {
        Ok(()) => Ok(()),
        Err(_)
            if session_store
                .get_session_retained_snapshot_exact(&handle)
                .is_err() =>
        {
            Ok(())
        }
        Err(error) => Err(SessionError::InternalError(format!(
            "exact session removal failed (class=lifecycle): {error}"
        ))),
    };
    if removal.is_ok() {
        if let Some(pending) = pending_exact_responses.as_ref() {
            pending.finish_lifetime_close(&handle);
        }
        if let Some(deadlines) = setup_teardown_deadlines.as_ref() {
            deadlines.finish_lifetime_close(&handle);
        }
    }
    removal
}

/// Retry one exact terminal release after a cooperative scheduling turn.
///
/// Lower dialog/media cleanup is idempotent and the store slot is retained
/// until both complete, so a transient lower-layer failure remains safely
/// retryable without ever targeting a reused raw session identifier.
pub(crate) async fn release_exact_local_resources_with_retry(
    session_store: Arc<SessionStore>,
    helpers: Arc<StateMachineHelpers>,
    dialog_adapter: Arc<DialogAdapter>,
    media_adapter: Arc<MediaAdapter>,
    pending_exact_responses: Option<Arc<PendingExactResponseRegistry>>,
    setup_teardown_deadlines: Option<SetupTeardownDeadlineCancellation>,
    handle: SessionRegistryHandle,
) -> Result<()> {
    let first = release_exact_local_resources(
        Arc::clone(&session_store),
        Arc::clone(&helpers),
        Arc::clone(&dialog_adapter),
        Arc::clone(&media_adapter),
        pending_exact_responses.as_ref().map(Arc::clone),
        setup_teardown_deadlines.clone(),
        handle.clone(),
    )
    .await;
    if first.is_ok() {
        return first;
    }
    tracing::warn!(
        session = %handle.session_id(),
        "exact terminal release failed; retrying the same retained lifetime"
    );
    tokio::task::yield_now().await;
    let second = release_exact_local_resources(
        Arc::clone(&session_store),
        helpers,
        dialog_adapter,
        media_adapter,
        pending_exact_responses.as_ref().map(Arc::clone),
        setup_teardown_deadlines.clone(),
        handle.clone(),
    )
    .await;
    let Err(error) = second else {
        return Ok(());
    };
    // Both bounded attempts failed. Without a later owner the ended lifetime
    // would keep its session-store slot for good, and enough of them fill
    // the admission limit.
    force_release_exact_session_slot(
        &session_store,
        pending_exact_responses.as_deref(),
        setup_teardown_deadlines.as_ref(),
        &handle,
        "terminal-release-retries-exhausted",
    )
    .await
    .map_err(|_| error)
}

/// Release one ended lifetime's session-store slot after its bounded exact
/// release attempts failed.
///
/// Teardown is idempotent (it joins or reports the finished one), so this
/// quiesces once more and removes the retired lifetime without requiring the
/// lower dialog/media cleanup to have succeeded; that cleanup was already
/// attempted and its own timers bound what is left. A lifetime the authority
/// will not retire stays put and is counted as a failed forced release. Every
/// outcome is counted; logging is limited to one line per second.
pub(crate) async fn force_release_exact_session_slot(
    session_store: &SessionStore,
    pending_exact_responses: Option<&PendingExactResponseRegistry>,
    setup_teardown_deadlines: Option<&SetupTeardownDeadlineCancellation>,
    handle: &SessionRegistryHandle,
    reason: &'static str,
) -> Result<()> {
    // `Ok(true)`: this call removed the slot; `Ok(false)`: a racing exact
    // owner already had, so nothing is counted.
    let released = if session_store
        .get_session_retained_snapshot_exact(handle)
        .is_err()
    {
        Ok(false)
    } else {
        let quiesce = session_store.quiesce_session_exact(handle).await;
        match session_store.remove_quiesced_session_exact(handle) {
            Ok(()) => Ok(true),
            Err(_)
                if session_store
                    .get_session_retained_snapshot_exact(handle)
                    .is_err() =>
            {
                Ok(false)
            }
            Err(error) => Err(SessionError::InternalError(format!(
                "forced session slot release failed (class=lifecycle, quiesced={}): {error}",
                quiesce.is_ok()
            ))),
        }
    };
    match released {
        Ok(removed) => {
            if let Some(pending) = pending_exact_responses {
                pending.finish_lifetime_close(handle);
            }
            if let Some(deadlines) = setup_teardown_deadlines {
                deadlines.finish_lifetime_close(handle);
            }
            if removed {
                if let Some(occurrences) = crate::cleanup_diag::record_forced_session_release() {
                    tracing::warn!(
                        session = %handle.session_id(),
                        reason,
                        occurrences,
                        "ended SIP session slot force-released after bounded cleanup retries"
                    );
                }
            }
            Ok(())
        }
        Err(error) => {
            if let Some(occurrences) = crate::cleanup_diag::record_forced_session_release_failed() {
                tracing::error!(
                    session = %handle.session_id(),
                    reason,
                    occurrences,
                    %error,
                    "ended SIP session slot could not be force-released"
                );
            }
            Err(error)
        }
    }
}

/// Best-effort lower-resource cleanup remaining after authoritative session
/// ownership has already been reclaimed.
pub(crate) struct ForcedLocalSessionCleanup {
    handle: Option<SessionRegistryHandle>,
    helpers: Arc<StateMachineHelpers>,
    dialog_adapter: Arc<DialogAdapter>,
    media_adapter: Arc<MediaAdapter>,
    pending_exact_responses: Arc<PendingExactResponseRegistry>,
    setup_teardown_deadlines: SetupTeardownDeadlineCancellation,
    session_store: Arc<SessionStore>,
}

impl ForcedLocalSessionCleanup {
    /// Finish helper, dialog, and media cleanup without relaying lower errors.
    /// The retrying release ends in a counted session-slot release, so a
    /// failing lower cleanup cannot keep the reclaimed lifetime's slot.
    pub(crate) async fn finish(self) {
        let Some(handle) = self.handle else {
            tracing::debug!("forced local reclaim had no exact session owner");
            return;
        };
        if release_exact_local_resources_with_retry(
            self.session_store,
            self.helpers,
            self.dialog_adapter,
            self.media_adapter,
            Some(self.pending_exact_responses),
            Some(self.setup_teardown_deadlines),
            handle,
        )
        .await
        .is_err()
        {
            tracing::debug!("forced exact local reclaim reported incomplete cleanup");
        }
    }
}

impl UnifiedCoordinator {
    pub(crate) fn add_inbound_invite_observer(
        &self,
        observer: InboundInviteObserver,
    ) -> Result<u64> {
        let mut observers = self
            .inbound_invite_observers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if observers.len() >= MAX_INBOUND_INVITE_OBSERVERS {
            return Err(SessionError::ConfigurationError(
                "inbound INVITE observer capacity reached".to_string(),
            ));
        }
        let observer_id = self
            .next_inbound_invite_observer_id
            .fetch_add(1, Ordering::Relaxed);
        observers.insert(observer_id, observer);
        Ok(observer_id)
    }

    pub(crate) fn remove_inbound_invite_observer(&self, observer_id: u64) {
        self.inbound_invite_observers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&observer_id);
    }

    #[cfg(test)]
    pub(crate) fn inbound_invite_observer_count(&self) -> usize {
        self.inbound_invite_observers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    pub(crate) fn notify_inbound_invite_observers(&self, observation: InboundInviteObservation) {
        let observers = self
            .inbound_invite_observers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for observer in observers {
            let observation = observation.clone();
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                observer(observation);
            }))
            .is_err()
            {
                tracing::warn!("inbound INVITE observer panicked; ignoring observer failure");
            }
        }
    }

    /// [`Config::audio_send_timeout`] for the audio streams this
    /// coordinator opens.
    pub(crate) fn audio_send_timeout(&self) -> Duration {
        self.config.audio_send_timeout
    }

    /// SIP_API_DESIGN_2 Phase C — read-only access to
    /// [`Config::local_uri`] for builder surfaces that need to
    /// pre-populate the `From` URI when the caller passes `None`.
    /// Kept inherent-impl so the surface adapter doesn't need access
    /// to the private `config` field.
    pub fn config_local_uri(&self) -> String {
        self.config.local_uri.clone()
    }

    /// The `Contact` URI to advertise on REGISTER for `user`: the explicit
    /// [`Config::contact_uri`] when set, otherwise the actual bound/advertised
    /// transport address as `sip:{user}@{host}:{port}`.
    ///
    /// A `Contact`'s purpose is to be the reachable transport address the
    /// registrar routes inbound calls to, so this deliberately uses the bound
    /// address — never the port-less AOR ([`Config::local_uri`]), which would
    /// misroute incoming calls to the default SIP port.
    pub fn config_contact_uri(&self, user: &str) -> String {
        if let Some(contact) = &self.config.contact_uri {
            return contact.clone();
        }
        let host = self
            .config
            .sip_advertised_addr
            .unwrap_or(self.config.bind_addr);
        let scheme = if self.config.local_uri.starts_with("sips:") {
            "sips"
        } else {
            "sip"
        };
        format!("{scheme}:{user}@{host}")
    }

    /// SIP_API_DESIGN_2 §7.1 — read-only access to
    /// [`Config::pai_uri`] for outbound builders that need to resolve
    /// the per-call `P-Asserted-Identity` against
    /// [`PaiOverride::Default`](crate::api::send::PaiOverride::Default).
    pub fn config_pai_uri(&self) -> Option<String> {
        self.config.pai_uri.clone()
    }

    /// Read-only access to the peer-level default Digest credentials so
    /// outbound builders can fall back when the application did not stage
    /// per-call credentials via `with_credentials(..)`.
    ///
    /// Precedence: explicit [`Config::credentials`] first, then credentials
    /// adopted from a prior REGISTER (see `registered_credentials`). The latter
    /// makes a registered client able to place calls without separately
    /// populating `Config.credentials`.
    pub fn config_credentials(&self) -> Option<crate::types::Credentials> {
        self.config.credentials.clone().or_else(|| {
            self.registered_credentials
                .lock()
                .ok()
                .and_then(|slot| slot.clone())
        })
    }

    /// Read-only access to [`Config::auth`] so outbound builders can fall
    /// back to peer-level full-auth configuration.
    pub fn config_auth(&self) -> Option<crate::auth::SipClientAuth> {
        self.config
            .auth
            .clone()
            .or_else(|| self.config.credentials.clone().map(Into::into))
    }

    /// Feature-gated retained-object counts for perf leak investigations.
    ///
    /// This is intentionally not a stable application API. It exists so
    /// release-gate tests can prove that completed call churn is not retaining
    /// per-call state.
    #[cfg(feature = "perf-tests")]
    #[doc(hidden)]
    pub async fn perf_diagnostic_snapshot(&self) -> serde_json::Value {
        let session_stats = self.helpers.state_machine.store.get_stats().await;
        let helper_counts = self.helpers.perf_diagnostic_counts().await;
        let registry_sessions = self.session_registry.session_count().await;
        let registry_retention = self.session_registry.perf_retention_counts();
        let setup_teardown = self.setup_teardown_scheduler.perf_diagnostic_counts();
        let exact_responses = self.pending_exact_responses.perf_diagnostic_counts();
        let dialog_adapter_counts = self.dialog_adapter.perf_diagnostic_counts();
        let inbound_invite_observers = self
            .inbound_invite_observers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len();
        let cleanup = crate::cleanup_diag::snapshot();
        let admission = crate::admission_diag::snapshot();
        let dialog_diag = rvoip_sip_dialog::diagnostics::snapshot();
        let dialog_core = self.dialog_adapter.dialog_api.dialog_manager().core();
        let transaction_manager = dialog_core.transaction_manager();
        let transaction_counts = transaction_manager.retention_counts();
        let transaction_breakdown = transaction_manager.retention_breakdown();
        let dialog_counts = dialog_core.retention_counts();
        let dialog_breakdown = dialog_core.retention_breakdown();
        #[cfg(feature = "perf-infra-memory-diagnostics")]
        let memory_diagnostics = rvoip_infra_common::memory_diagnostics::snapshot();
        #[cfg(not(feature = "perf-infra-memory-diagnostics"))]
        let memory_diagnostics = serde_json::json!({
            "enabled": false,
            "compiled": false,
            "feature": "perf-infra-memory-diagnostics",
        });
        #[cfg(feature = "perf-infra-memory-diagnostics")]
        let allocator_diagnostics = rvoip_infra_common::memory_diagnostics::allocator_snapshot();
        #[cfg(not(feature = "perf-infra-memory-diagnostics"))]
        let allocator_diagnostics = serde_json::json!({
            "enabled": false,
            "compiled": false,
            "feature": "perf-infra-memory-diagnostics",
        });

        serde_json::json!({
            "config": {
                "sip_transaction_command_channel_capacity": self
                    .config
                    .sip_transaction_command_channel_capacity
                    .unwrap_or(Config::DEFAULT_SIP_TRANSACTION_COMMAND_CHANNEL_CAPACITY),
                "server_call_capacity": self.config.server_call_capacity,
                "server_retained_lifecycle_capacity": self.config.server_retained_lifecycle_capacity,
                "server_call_admission_limit": self.config.server_call_admission_limit,
                "server_call_admission_soft_limit": self.config.server_call_admission_soft_limit,
                "server_call_admission_pacing_delay_ms": self.config.server_call_admission_pacing_delay_ms,
                "server_overload_retry_after_secs": self.config.server_overload_retry_after_secs,
            },
            "session_store": {
                "total": session_stats.total,
                "idle": session_stats.idle,
                "initiating": session_stats.initiating,
                "ringing": session_stats.ringing,
                "active": session_stats.active,
                "on_hold": session_stats.on_hold,
                "terminating": session_stats.terminating,
                "terminated": session_stats.terminated,
                "failed": session_stats.failed,
                "lifecycle": self.helpers.state_machine.store.perf_lifecycle_counts(),
            },
            "session_registry": {
                "sessions": registry_sessions,
                "entries": registry_retention["entries"].clone(),
                "dialog_mappings": registry_retention["dialog_mappings"].clone(),
                "media_mappings": registry_retention["media_mappings"].clone(),
                "lock_poisoned": registry_retention["lock_poisoned"].clone(),
                "lifecycle": self.session_registry.perf_lifecycle_counts(),
            },
            "lifecycle": self.lifecycle.perf_diagnostic_counts(),
            "app_event_publisher": self.app_event_publisher.perf_diagnostic_counts(),
            "global_event_bus": self.global_coordinator.event_bus_diagnostic_snapshot(),
            "coordinator_observers": {
                "inbound_invite": inbound_invite_observers,
                "session_control_claimed": self.session_control_claimed.load(Ordering::Acquire),
            },
            "state_machine_helpers": helper_counts,
            "exact_response_supervisor": exact_responses,
            "retained_tasks": {
                "coordinator_runtime": setup_teardown["retained_tasks"].clone(),
                "coordinator_runtime_panicked": setup_teardown["retained_task_panicked"].clone(),
                "registration_refresh": dialog_adapter_counts["registration_refresh_retained_tasks"].clone(),
            },
            "transaction_manager": {
                "client_transactions": transaction_counts.client_transactions,
                "server_transactions": transaction_counts.server_transactions,
                "total": transaction_counts.active_transactions_total,
                "terminated_transactions": transaction_counts.terminated_transactions,
                "server_invite_dialog_index": transaction_counts.server_invite_dialog_index,
                "server_invite_dialog_keys_by_tx": transaction_counts.server_invite_dialog_keys_by_tx,
                "invite_2xx_response_cache": transaction_counts.invite_2xx_response_cache,
                "invite_2xx_response_due_queue": transaction_counts.invite_2xx_response_due_queue,
                "transaction_destinations": transaction_counts.transaction_destinations,
                "orphaned_transaction_destinations": transaction_manager.orphaned_transaction_destination_count(),
                "retired_client_transactions": transaction_manager.retired_client_transaction_count(),
                "event_subscribers": transaction_counts.event_subscribers,
                "subscriber_to_transactions": transaction_counts.subscriber_to_transactions,
                "transaction_to_subscribers": transaction_counts.transaction_to_subscribers,
                "pending_inbound_bytes": transaction_counts.pending_inbound_bytes,
                "pending_inbound_timing": transaction_counts.pending_inbound_timing,
                "breakdown": transaction_breakdown,
            },
            "dialog_manager": dialog_manager_retention_snapshot(dialog_counts),
            "dialog_manager_storage": dialog_breakdown,
            "dialog_adapter": dialog_adapter_counts,
            "media_adapter": self.media_adapter.perf_diagnostic_counts(),
            "memory_diagnostics": memory_diagnostics,
            "allocator_diagnostics": allocator_diagnostics,
            "server_call_admission": admission,
            "sip_dialog_diagnostics": {
                "transaction_runner": {
                    "started": dialog_diag.transaction_runner_started,
                    "exited": dialog_diag.transaction_runner_exited,
                    "active": dialog_diag.transaction_runner_active,
                    "active_max": dialog_diag.transaction_runner_active_max,
                    "destroy_wake_sent": dialog_diag.transaction_runner_destroy_wake_sent,
                    "destroy_wake_failed": dialog_diag.transaction_runner_destroy_wake_failed,
                },
                "transaction_cleanup": {
                    "enqueued": dialog_diag.termination_cleanup_enqueued,
                    "queue_full": dialog_diag.termination_cleanup_queue_full,
                    "in_flight": dialog_diag.termination_cleanup_in_flight,
                    "max_in_flight": dialog_diag.termination_cleanup_max_in_flight,
                    "removed": dialog_diag.termination_cleanup_removed,
                    "poll_attempts": dialog_diag.termination_cleanup_poll_attempts,
                },
                "invite_2xx_cache": {
                    "insert": dialog_diag.invite_2xx_cache_insert,
                    "expired": dialog_diag.invite_2xx_cache_expired,
                    "ack_removed": dialog_diag.invite_2xx_ack_removed,
                    "maintenance_cache_len_max": dialog_diag.invite_2xx_maintenance_cache_len_max,
                    "maintenance_due_queue_len_max": dialog_diag.invite_2xx_maintenance_due_queue_len_max,
                    "maintenance_due": dialog_diag.invite_2xx_maintenance_due,
                    "maintenance_expired": dialog_diag.invite_2xx_maintenance_expired,
                    "maintenance_capped_ticks": dialog_diag.invite_2xx_maintenance_capped_ticks,
                },
                "bye_tombstone": {
                    "hit": dialog_diag.duplicate_bye_tombstone_hit,
                    "miss": dialog_diag.duplicate_bye_tombstone_miss,
                    "table_size_max": dialog_diag.bye_tombstone_table_size_max,
                },
            },
            "cleanup": {
                "enabled": cleanup.enabled,
                "active_total": cleanup.active_total,
                "setup_teardown_watchdog": {
                    "armed": cleanup.setup_teardown_watchdog_armed,
                    "disarmed": cleanup.setup_teardown_watchdog_disarmed,
                    "fired": cleanup.setup_teardown_watchdog_fired,
                    "transition_failed": cleanup.setup_teardown_watchdog_transition_failed,
                    "release_completed": cleanup.setup_teardown_watchdog_release_completed,
                    "release_failed": cleanup.setup_teardown_watchdog_release_failed,
                    "pending_deadlines": setup_teardown["pending_deadlines"].clone(),
                    "fire_in_flight": setup_teardown["fire_in_flight"].clone(),
                    "retained_tasks": setup_teardown["retained_tasks"].clone(),
                    "retained_task_panicked": setup_teardown["retained_task_panicked"].clone(),
                    "accepting": setup_teardown["accepting"].clone(),
                    "fire_concurrency_limit": setup_teardown["fire_concurrency_limit"].clone(),
                    "deadline_record_bytes": setup_teardown["deadline_record_bytes"].clone(),
                    "pending_by_owner": setup_teardown["pending_by_owner"].clone(),
                },
                "session_event_dispatch": {
                    "saturated": cleanup.session_event_dispatch_saturated,
                    "dropped": cleanup.session_event_dispatch_dropped,
                    "closed": cleanup.session_event_dispatch_closed,
                    "publication_failed": cleanup.session_event_publication_failed,
                    "publication_timed_out": cleanup.session_event_publication_timed_out,
                    "shutdown_timeouts": cleanup.session_event_dispatch_shutdown_timeouts,
                    "aborted_workers": cleanup.session_event_dispatch_aborted_workers,
                },
            },
        })
    }

    /// SIP_API_DESIGN_2 Phase C — internal accessor to the
    /// [`DialogAdapter`] so send/respond builders can route their
    /// dispatch through the same translation layer used by the legacy
    /// flat methods. Crate-private so the builders are the only
    /// external consumers.
    pub(crate) fn dialog_adapter(&self) -> &Arc<DialogAdapter> {
        &self.dialog_adapter
    }

    /// Send out-of-dialog MESSAGE and retry when a configured UAC auth option
    /// can answer a 401/407 challenge.
    pub(crate) async fn send_message_oob_with_optional_auth(
        &self,
        opts: rvoip_sip_dialog::api::unified::MessageRequestOptions,
        auth: Option<SipClientAuth>,
    ) -> Result<Response> {
        self.send_standalone_oob_with_optional_auth(StandaloneRequestOptions::Message(opts), auth)
            .await
    }

    /// Send out-of-dialog OPTIONS and retry when a configured UAC auth option
    /// can answer a 401/407 challenge.
    pub(crate) async fn send_options_oob_with_optional_auth(
        &self,
        opts: rvoip_sip_dialog::api::unified::OptionsRequestOptions,
        auth: Option<SipClientAuth>,
    ) -> Result<Response> {
        self.send_standalone_oob_with_optional_auth(StandaloneRequestOptions::Options(opts), auth)
            .await
    }

    /// Send out-of-dialog SUBSCRIBE and retry when a configured UAC auth option
    /// can answer a 401/407 challenge.
    pub(crate) async fn send_subscribe_oob_with_optional_auth(
        &self,
        target: &str,
        opts: rvoip_sip_dialog::api::unified::SubscribeRequestOptions,
        auth: Option<SipClientAuth>,
    ) -> Result<Response> {
        self.send_standalone_oob_with_optional_auth(
            StandaloneRequestOptions::Subscribe {
                target: target.to_string(),
                options: opts,
            },
            auth,
        )
        .await
    }

    /// Send a standalone request and perform the bounded 401/407 retry flow
    /// from one immutable request snapshot.
    async fn send_standalone_oob_with_optional_auth(
        &self,
        request: StandaloneRequestOptions,
        auth: Option<SipClientAuth>,
    ) -> Result<Response> {
        let response = self
            .dialog_adapter
            .send_standalone_request(request.clone(), None)
            .await?;
        let method = request.method();
        let request_uri = request.request_uri().to_string();
        let body = request.body();
        let Some(retry) = self.build_oob_auth_retry_header(
            method.clone(),
            &response,
            &request_uri,
            body,
            auth.as_ref(),
        )?
        else {
            return Ok(response);
        };

        let retry_request = request.clone().with_request_identity(
            retry.cseq,
            retry.call_id.clone(),
            retry.from_tag.clone(),
        );
        let retry_response = self
            .dialog_adapter
            .send_standalone_request(
                retry_request,
                Some((&retry.header_name, retry.header_value.clone())),
            )
            .await?;
        if retry_response.status_code() != 401 && retry_response.status_code() != 407 {
            return Ok(retry_response);
        }

        let Some(stale_retry) = self.build_oob_auth_retry_header(
            method.clone(),
            &retry_response,
            &request_uri,
            body,
            auth.as_ref(),
        )?
        else {
            ensure_retry_not_challenged(method, &retry_response)?;
            return Ok(retry_response);
        };

        if !stale_retry.stale || stale_retry.nonce == retry.nonce {
            ensure_retry_not_challenged(method, &retry_response)?;
            return Ok(retry_response);
        }

        let stale_request = request.with_request_identity(
            stale_retry.cseq,
            stale_retry.call_id.clone(),
            stale_retry.from_tag.clone(),
        );
        let stale_response = self
            .dialog_adapter
            .send_standalone_request(
                stale_request,
                Some((&stale_retry.header_name, stale_retry.header_value)),
            )
            .await?;
        ensure_retry_not_challenged(method, &stale_response)?;
        Ok(stale_response)
    }

    fn build_oob_auth_retry_header(
        &self,
        method: Method,
        response: &Response,
        request_uri: &str,
        body: Option<&[u8]>,
        auth: Option<&SipClientAuth>,
    ) -> Result<Option<OobAuthRetry>> {
        let status = response.status_code();
        if status != 401 && status != 407 {
            return Ok(None);
        }
        let Some(auth) = auth else {
            return Ok(None);
        };

        let (challenge_header_name, auth_header_name) = if status == 407 {
            (HeaderName::ProxyAuthenticate, "Proxy-Authorization")
        } else {
            (HeaderName::WwwAuthenticate, "Authorization")
        };
        let challenge_values = response
            .raw_headers(&challenge_header_name)
            .into_iter()
            .filter_map(|bytes| String::from_utf8(bytes).ok())
            .collect::<Vec<_>>();
        if challenge_values.is_empty() {
            return Err(SessionError::AuthError(format!(
                "{} challenge response missing {}",
                method,
                challenge_header_name.as_str()
            )));
        }
        let challenge_value = challenge_values.join(", ");
        if challenge_value.trim().is_empty() {
            return Err(SessionError::AuthError(format!(
                "{} challenge response missing {}",
                method,
                challenge_header_name.as_str()
            )));
        }
        let transport = self
            .dialog_adapter
            .outbound_transport_context_for_response(response, request_uri);
        let selected = auth
            .authorization_for_challenge_with_transport_context(
                &challenge_value,
                method.as_str(),
                request_uri,
                1,
                body,
                &transport,
            )
            .map_err(|error| {
                crate::errors::redacted_outbound_auth_error(
                    crate::errors::OutboundAuthOperation::Request,
                    error,
                )
            })?;
        let nonce = selected
            .digest_challenge
            .as_ref()
            .map(|challenge| challenge.nonce.clone())
            .unwrap_or_default();
        let cseq = response
            .cseq()
            .map(|cseq| cseq.sequence().saturating_add(1))
            .unwrap_or(2);
        let call_id = response.call_id().map(|call_id| call_id.value());
        let from_tag = response
            .from()
            .and_then(|from| from.tag().map(str::to_string));
        Ok(Some(OobAuthRetry {
            header_name: auth_header_name.to_string(),
            header_value: selected.value,
            cseq,
            call_id,
            from_tag,
            nonce,
            stale: selected.stale,
        }))
    }

    // ──────────────────────────────────────────────────────────────────
    // SIP_API_DESIGN_2 Phase C — builder entry points.
    //
    // One verb-named entry per outbound method. Each returns a typed
    // builder implementing
    // [`SipRequestOptions`](crate::api::headers::SipRequestOptions),
    // so applications get a uniform `with_header / with_credentials /
    // with_headers_from / strip_header / .send()` shape.
    // ──────────────────────────────────────────────────────────────────

    /// Begin building an outbound INVITE.
    pub fn invite(
        self: &Arc<Self>,
        from: Option<String>,
        to: impl Into<String>,
    ) -> crate::api::send::OutboundCallBuilder {
        crate::api::send::OutboundCallBuilder::new(self.clone(), from, to)
    }

    /// Begin building an outbound BYE.
    pub fn bye(
        self: &Arc<Self>,
        session: &crate::api::handle::CallId,
    ) -> crate::api::send::ByeBuilder {
        let lifecycle_handle = self.helpers.state_machine.store.lifecycle_handle(session);
        crate::api::send::ByeBuilder::new_captured(self.clone(), session.clone(), lifecycle_handle)
    }

    /// Begin building an outbound CANCEL.
    pub fn cancel(
        self: &Arc<Self>,
        session: &crate::api::handle::CallId,
    ) -> crate::api::send::CancelBuilder {
        let lifecycle_handle = self.helpers.state_machine.store.lifecycle_handle(session);
        crate::api::send::CancelBuilder::new_captured(
            self.clone(),
            session.clone(),
            lifecycle_handle,
        )
    }

    /// Begin building an outbound REFER.
    pub fn refer(
        self: &Arc<Self>,
        session: &crate::api::handle::CallId,
        refer_to: impl Into<String>,
    ) -> crate::api::send::ReferBuilder {
        let lifecycle_handle = self.helpers.state_machine.store.lifecycle_handle(session);
        crate::api::send::ReferBuilder::new_captured(
            self.clone(),
            session.clone(),
            refer_to,
            lifecycle_handle,
        )
    }

    /// Begin building an outbound NOTIFY.
    pub fn notify(
        self: &Arc<Self>,
        session: &crate::api::handle::CallId,
        event_package: impl Into<String>,
    ) -> crate::api::send::NotifyBuilder {
        let lifecycle_handle = self.helpers.state_machine.store.lifecycle_handle(session);
        crate::api::send::NotifyBuilder::new_captured(
            self.clone(),
            session.clone(),
            event_package,
            lifecycle_handle,
        )
    }

    /// Begin building an outbound INFO.
    pub fn info(
        self: &Arc<Self>,
        session: &crate::api::handle::CallId,
        content_type: impl Into<String>,
    ) -> crate::api::send::InfoBuilder {
        let lifecycle_handle = self.helpers.state_machine.store.lifecycle_handle(session);
        crate::api::send::InfoBuilder::new_captured(
            self.clone(),
            session.clone(),
            content_type,
            lifecycle_handle,
        )
    }

    /// Begin building an outbound UPDATE.
    pub fn update(
        self: &Arc<Self>,
        session: &crate::api::handle::CallId,
    ) -> crate::api::send::UpdateBuilder {
        let lifecycle_handle = self.helpers.state_machine.store.lifecycle_handle(session);
        crate::api::send::UpdateBuilder::new_captured(
            self.clone(),
            session.clone(),
            lifecycle_handle,
        )
    }

    /// Begin building an outbound re-INVITE.
    pub fn reinvite(
        self: &Arc<Self>,
        session: &crate::api::handle::CallId,
    ) -> crate::api::send::ReInviteBuilder {
        let lifecycle_handle = self.helpers.state_machine.store.lifecycle_handle(session);
        crate::api::send::ReInviteBuilder::new_captured(
            self.clone(),
            session.clone(),
            lifecycle_handle,
        )
    }

    /// Begin building an out-of-dialog SUBSCRIBE.
    ///
    /// Canonical SUBSCRIBE-method verb-builder per SIP_API_DESIGN_2.md §3.3.
    /// The legacy state-machine-event observer that previously owned the
    /// bare name was renamed to [`on_session_events`](Self::on_session_events).
    pub fn subscribe(
        self: &Arc<Self>,
        target: impl Into<String>,
        event_package: impl Into<String>,
    ) -> crate::api::send::SubscribeBuilder {
        crate::api::send::SubscribeBuilder::new(self.clone(), target, event_package)
    }

    /// Begin building an out-of-dialog MESSAGE.
    pub fn message(
        self: &Arc<Self>,
        target: impl Into<String>,
    ) -> crate::api::send::MessageBuilder {
        crate::api::send::MessageBuilder::new(self.clone(), target)
    }

    /// Begin building an out-of-dialog OPTIONS.
    pub fn options(
        self: &Arc<Self>,
        target: impl Into<String>,
    ) -> crate::api::send::OptionsBuilder {
        crate::api::send::OptionsBuilder::new(self.clone(), target)
    }

    /// Begin building an accept response for an inbound INVITE.
    pub fn accept(
        self: &Arc<Self>,
        session: &crate::api::handle::CallId,
    ) -> crate::api::respond::AcceptBuilder {
        crate::api::respond::AcceptBuilder::new(self.clone(), session.clone())
    }

    /// Begin building a reject response for an inbound INVITE.
    pub fn reject(
        self: &Arc<Self>,
        session: &crate::api::handle::CallId,
    ) -> crate::api::respond::RejectBuilder {
        crate::api::respond::RejectBuilder::new(self.clone(), session.clone())
    }

    /// Begin building a redirect response for an inbound INVITE.
    pub fn redirect(
        self: &Arc<Self>,
        session: &crate::api::handle::CallId,
    ) -> crate::api::respond::RedirectBuilder {
        crate::api::respond::RedirectBuilder::new(self.clone(), session.clone())
    }

    /// Begin building a UAS-side auth challenge (401 / 407).
    pub fn challenge(
        self: &Arc<Self>,
        session: &crate::api::handle::CallId,
        scheme: crate::api::respond::AuthScheme,
    ) -> crate::api::respond::AuthChallengeBuilder {
        crate::api::respond::AuthChallengeBuilder::new(
            self.clone(),
            session.clone(),
            rvoip_sip_core::types::Method::Invite,
            scheme,
        )
    }

    /// Begin building an outbound REGISTER.
    ///
    /// Canonical REGISTER verb-builder per SIP_API_DESIGN_2.md §3.3. The
    /// legacy 6-arg `register(uri, from, contact, user, pw, exp)` method
    /// was deleted in Phase 12; use this builder entry with
    /// `.with_expires(...)`, `.with_headers(...)`, etc. before
    /// terminating with `.send()`.
    pub fn register(
        self: &Arc<Self>,
        registrar: impl Into<String>,
        user: impl Into<String>,
        password: impl Into<String>,
    ) -> crate::api::send::RegisterBuilder {
        crate::api::send::RegisterBuilder::new(self.clone(), registrar, user, password)
    }

    /// Begin building a generic UAS response (3xx / 4xx / 5xx / 6xx)
    /// for the given session.
    pub fn respond(
        self: &Arc<Self>,
        session: &crate::api::handle::CallId,
        status: u16,
    ) -> crate::errors::Result<crate::api::respond::GenericResponseBuilder> {
        // The coordinator-level `respond` entry is reachable from session
        // state where the inbound INVITE is the only outstanding UAS
        // request; pass `Method::Invite` so the policy classifier
        // matches the UAS context.
        crate::api::respond::GenericResponseBuilder::new(
            self.clone(),
            session.clone(),
            rvoip_sip_core::types::Method::Invite,
            status,
        )
    }

    /// Begin building a reliable 1xx provisional response.
    pub fn send_provisional(
        self: &Arc<Self>,
        session: &crate::api::handle::CallId,
        code: u16,
    ) -> crate::api::respond::ProvisionalBuilder {
        crate::api::respond::ProvisionalBuilder::new(self.clone(), session.clone(), code)
    }
}

#[derive(Clone)]
struct OobAuthRetry {
    header_name: String,
    header_value: String,
    cseq: u32,
    call_id: Option<String>,
    from_tag: Option<String>,
    nonce: String,
    stale: bool,
}

impl std::fmt::Debug for OobAuthRetry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OobAuthRetry")
            .field("header_configured", &!self.header_name.is_empty())
            .field("header_value_configured", &!self.header_value.is_empty())
            .field("cseq", &self.cseq)
            .field("call_id_configured", &self.call_id.is_some())
            .field("from_tag_configured", &self.from_tag.is_some())
            .field("nonce_configured", &!self.nonce.is_empty())
            .field("stale", &self.stale)
            .finish()
    }
}

fn ensure_retry_not_challenged(method: Method, response: &Response) -> Result<()> {
    let status = response.status_code();
    if status == 401 || status == 407 {
        return Err(SessionError::RequestAuthRetryExhausted { method });
    }
    Ok(())
}

impl UnifiedCoordinator {
    /// Create and start a new coordinator.
    ///
    /// This validates [`Config`], initializes dialog and media adapters,
    /// starts the central event handler, and returns a shared coordinator
    /// handle. Background tasks are stopped by calling [`shutdown`](Self::shutdown)
    /// or by dropping all coordinator owners.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example() -> rvoip_sip::Result<()> {
    /// use rvoip_sip::{Config, UnifiedCoordinator};
    ///
    /// let coordinator = UnifiedCoordinator::new(Config::local("alice", 5060)).await?;
    /// coordinator.shutdown_gracefully(None).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn new(config: Config) -> Result<Arc<Self>> {
        Self::new_with_listener_auth_and_runtime(
            config,
            crate::auth::SipListenerAuthPolicy::disabled(),
            SipRuntimeConfig::default(),
        )
        .await
    }

    /// Create a coordinator with explicit SIP/RTP NAT behavior.
    pub async fn new_with_nat(config: Config, nat: SipNatConfig) -> Result<Arc<Self>> {
        Self::new_with_listener_auth_and_runtime(
            config,
            crate::auth::SipListenerAuthPolicy::disabled(),
            SipRuntimeConfig::default().with_nat(nat),
        )
        .await
    }

    /// Create a coordinator with source-compatible construction-time options.
    pub async fn new_with_runtime(config: Config, runtime: SipRuntimeConfig) -> Result<Arc<Self>> {
        Self::new_with_listener_auth_and_runtime(
            config,
            crate::auth::SipListenerAuthPolicy::disabled(),
            runtime,
        )
        .await
    }

    /// Create a coordinator with listener authentication installed before the
    /// transaction receive loop starts.
    pub async fn new_with_listener_auth(
        config: Config,
        listener_auth_policy: crate::auth::SipListenerAuthPolicy,
    ) -> Result<Arc<Self>> {
        Self::new_with_listener_auth_and_runtime(
            config,
            listener_auth_policy,
            SipRuntimeConfig::default(),
        )
        .await
    }

    /// Create a coordinator with listener authentication and explicit NAT
    /// behavior installed before any signaling or media task starts.
    pub async fn new_with_listener_auth_and_nat(
        config: Config,
        listener_auth_policy: crate::auth::SipListenerAuthPolicy,
        nat: SipNatConfig,
    ) -> Result<Arc<Self>> {
        Self::new_with_listener_auth_and_runtime(
            config,
            listener_auth_policy,
            SipRuntimeConfig::default().with_nat(nat),
        )
        .await
    }

    /// Create a coordinator with listener authentication and source-compatible
    /// construction-time options installed before any signaling or media task
    /// starts.
    pub async fn new_with_listener_auth_and_runtime(
        mut config: Config,
        listener_auth_policy: crate::auth::SipListenerAuthPolicy,
        runtime: SipRuntimeConfig,
    ) -> Result<Arc<Self>> {
        let nat = runtime.nat();
        let symmetric_rtp_latch = runtime.symmetric_rtp_latch_policy();
        let sdes_base64_mode = runtime.sdes_base64_mode();
        // Treat an explicitly absent policy as the safe default too. Verbatim
        // tracing requires `trace_passthrough_for_development` or an explicit
        // `PassthroughRedactor`; absence is never a credential-leaking mode.
        if config.trace_redaction.is_none() {
            config.trace_redaction = Some(crate::api::trace_redactor::default_trace_redactor());
        }
        if config
            .trace_redaction
            .as_ref()
            .is_some_and(|redactor| redactor.allows_verbatim_trace())
        {
            // A verbatim trait policy is an explicit development/operator
            // decision. Mirror it into the transport policy so the lower
            // defense-in-depth sanitizer does not silently re-redact the trace.
            config.sip_trace = config.sip_trace.verbatim_for_development();
        }
        config.validate()?;
        nat.validate()?;
        listener_auth_policy.validate()?;
        // RFC 7118 §5: a WebSocket client is not reachable at its own
        // address. One random `.invalid` host per coordinator becomes the Via
        // sent-by of every request on the WebSocket flow and, unless the
        // application set `contact_uri`, the Contact host; requests from the
        // server keep arriving over the connection.
        let websocket_sent_by_host = config
            .websocket_outbound
            .as_ref()
            .map(|_| crate::api::websocket_outbound::random_invalid_host());
        if let (Some(_), Some(host)) = (
            config.websocket_outbound.as_ref(),
            websocket_sent_by_host.as_deref(),
        ) {
            if config.contact_uri.is_none() {
                let user = config
                    .local_uri
                    .parse::<rvoip_sip_core::Uri>()
                    .ok()
                    .and_then(|uri| uri.user)
                    .filter(|user| !user.is_empty())
                    .unwrap_or_else(|| "user".to_string());
                config.contact_uri = Some(crate::api::websocket_outbound::invalid_host_contact(
                    &user, host,
                ));
            }
        }
        if listener_auth_policy.has_verified_mtls_peers()
            && config.tls_server_client_auth.mode
                == rvoip_sip_transport::transport::tls::TlsClientAuthMode::Disabled
        {
            return Err(SessionError::ConfigError(
                "SIP listener mTLS fingerprint mappings require transport-level TLS client-certificate verification"
                    .to_string(),
            ));
        }
        if let Some(media_runtime) = config.media_runtime.clone() {
            // Before any media task or transport starts the shared executor.
            rvoip_rtp_core::task_runtime::install_media_runtime_config(media_runtime)
                .map_err(|error| SessionError::ConfigError(format!("media_runtime: {error}")))?;
        }
        if let Some(media_executor) = config.media_executor.clone() {
            // Before any media transport or session captures the executor.
            rvoip_rtp_core::executor::install_media_executor_config(media_executor)
                .map_err(|error| SessionError::ConfigError(format!("media_executor: {error}")))?;
        }
        rvoip_sip_transport::diagnostics::set_enabled(config.sip_udp_diagnostics);
        rvoip_sip_dialog::diagnostics::set_enabled(config.sip_udp_diagnostics);
        rvoip_sip_dialog::diagnostics::set_transaction_timing_enabled(
            config.sip_transaction_timing_diagnostics,
        );
        rvoip_sip_dialog::diagnostics::set_dialog_timing_enabled(
            config.sip_dialog_timing_diagnostics,
        );
        rvoip_media_core::diagnostics::set_enabled(config.media_setup_diagnostics);
        crate::cleanup_diag::set_enabled(config.cleanup_diagnostics);
        crate::cleanup_diag::set_event_logs_enabled(config.cleanup_diagnostic_events);
        #[cfg(feature = "perf-tests")]
        crate::admission_diag::set_enabled(
            config.cleanup_diagnostics
                || config.sip_transaction_timing_diagnostics
                || config.sip_dialog_timing_diagnostics,
        );
        crate::adapters::media_adapter::set_sdp_diagnostics(
            config.srtp_diagnostics,
            config.media_sdp_diagnostics,
        );
        rvoip_rtp_core::transport::set_udp_diagnostics(
            config.srtp_diagnostics,
            config.rtp_diagnostics,
        );

        let global_event_config = rvoip_infra_common::events::EventCoordinatorConfig::monolithic()
            .with_channel_capacity(config.global_event_channel_capacity);
        let global_coordinator = Arc::new(
            rvoip_infra_common::events::GlobalEventCoordinator::new(global_event_config)
                .await
                .map_err(|e| {
                    SessionError::InternalError(format!(
                        "Failed to create global event coordinator: {}",
                        e
                    ))
                })?,
        );
        // Register and acknowledge the stable causal ingress before transport
        // construction can bind a socket or accept a fast loopback packet.
        // The existing sharded session router is installed into this slot
        // later in the same constructor; early publishers wait without
        // falling through to the observational bus.
        let causal_dialog_ingress = CausalDialogToSessionIngress::new();
        global_coordinator
            .register_handler("dialog_to_session", causal_dialog_ingress.clone())
            .await
            .map_err(|error| {
                SessionError::InternalError(format!(
                    "Failed to register causal dialog ingress before transport startup: {error}"
                ))
            })?;
        let mut causal_ingress_guard =
            CausalIngressConstructionGuard::new(causal_dialog_ingress.clone());
        // Exact application authority uses one claimed, coordinator-owned
        // channel. It is deliberately independent of bounded observational
        // dispatch so a full/stalled event bus cannot drop a lifecycle handle.
        // The channel is closed and drained with this coordinator/peer.
        let (session_control_tx, session_control_rx) = mpsc::unbounded_channel();
        let session_control_claimed = Arc::new(AtomicBool::new(false));

        // Create core components
        let authority = match (
            config.server_call_capacity,
            config.server_retained_lifecycle_capacity,
        ) {
            (None, None) => SessionLeaseAuthority::new(),
            (Some(active_capacity), None) => SessionLeaseAuthority::with_capacity(active_capacity),
            (Some(active_capacity), Some(retained_capacity)) => {
                SessionLeaseAuthority::with_capacities(active_capacity, retained_capacity)
                    .map_err(|error| SessionError::ConfigError(error.to_string()))?
            }
            (None, Some(_)) => {
                return Err(SessionError::ConfigError(
                    "server_retained_lifecycle_capacity requires server_call_capacity".to_string(),
                ));
            }
        };
        let registry = Arc::new(SessionRegistry::with_authority(Arc::clone(&authority)));
        let store = Arc::new(SessionStore::with_lifecycle(
            authority,
            Arc::clone(&registry),
            config.server_call_capacity,
        ));

        let sip_trace_owner_id = config
            .sip_trace
            .enabled
            .then(|| format!("sip-trace-{}", uuid::Uuid::new_v4()));

        // Create adapters
        let options_draining = Arc::new(AtomicBool::new(false));
        let dialog_api = Self::create_dialog_api(
            &config,
            global_coordinator.clone(),
            sip_trace_owner_id.clone(),
            listener_auth_policy,
            &options_draining,
            websocket_sent_by_host.as_deref(),
        )
        .await?;

        // E4: parse the outbound proxy URI once up-front so a malformed
        // config fails loudly at coordinator boot, not per-call.
        let outbound_proxy_uri = if let Some(s) = config.outbound_proxy_uri.as_ref() {
            use std::str::FromStr;
            match rvoip_sip_core::types::uri::Uri::from_str(s) {
                Ok(u) => Some(u),
                Err(e) => {
                    return Err(crate::errors::SessionError::ConfigurationError(format!(
                        "Config.outbound_proxy_uri ({}) is not a valid SIP URI: {}",
                        s, e
                    )));
                }
            }
        } else {
            None
        };

        // Build RFC 5626 outbound Contact params from config. Require both
        // the outbound flag and a stable instance URN unless validation has
        // already made that mode mandatory.
        let outbound_contact_params = if config.sip_outbound_enabled
            || matches!(
                config.sip_contact_mode,
                SipContactMode::RegisteredFlowRfc5626
            ) {
            if let Some(instance) = config.sip_instance.as_ref() {
                Some(rvoip_sip_core::types::outbound::OutboundContactParams {
                    instance_urn: instance.clone(),
                    reg_id: 1,
                })
            } else {
                tracing::warn!(
                    "Config.sip_outbound_enabled is true but sip_instance is None; \
                     falling back to pre-5626 REGISTER Contact. Provide a stable \
                     urn:uuid:<uuid> in Config.sip_instance to enable RFC 5626."
                );
                None
            }
        } else {
            None
        };

        let symmetric_flow_params = if matches!(
            config.sip_contact_mode,
            SipContactMode::RegisteredFlowSymmetric
        ) {
            Some(rvoip_sip_core::types::outbound::OutboundContactParams {
                instance_urn: config
                    .sip_instance
                    .clone()
                    .unwrap_or_else(|| format!("symmetric:{}", config.local_uri)),
                reg_id: 1,
            })
        } else {
            None
        };

        // Thread the registered-flow keep-alive interval into the
        // DialogManager so REGISTER 2xx responses can spawn CRLFCRLF
        // ping tasks. RFC 5626 mode starts after outbound Contact echo;
        // symmetric mode starts after a successful REGISTER.
        if (outbound_contact_params.is_some() || symmetric_flow_params.is_some())
            && config.outbound_keepalive_interval_secs > 0
        {
            dialog_api
                .dialog_manager()
                .core()
                .set_outbound_keepalive_interval(Some(std::time::Duration::from_secs(
                    config.outbound_keepalive_interval_secs,
                )));
        }

        // At the session-slot cap, answer a new INVITE with a stateless 503 in
        // the transaction layer, before any transaction, dialog or session
        // state exists. The session layer's own check, with its soft-limit
        // pacing, stays authoritative below the cap; in-dialog requests never
        // consult the guard. Weak: the transaction manager must not keep the
        // session store alive.
        if config.server_call_admission_early_reject {
            if let Some(hard_limit) = config.server_call_admission_limit {
                let sessions = Arc::downgrade(&store);
                dialog_api
                    .dialog_manager()
                    .core()
                    .transaction_manager()
                    .set_new_dialog_capacity_guard(
                        rvoip_sip_dialog::transaction::NewDialogCapacityGuard::new(move || {
                            sessions
                                .upgrade()
                                .is_some_and(|store| store.sessions.len() >= hard_limit)
                        }),
                    );
            }
        }

        let dialog_adapter = Arc::new(DialogAdapter::new(
            dialog_api,
            store.clone(),
            global_coordinator.clone(),
            outbound_proxy_uri,
            outbound_contact_params,
            symmetric_flow_params,
            config.registration_auto_refresh,
            config.registration_refresh_jitter_percent,
            config.auto_emit_extra_headers.clone(),
            config.trace_redaction.clone(),
        ));

        let media_controller = Self::create_media_controller(
            &config,
            global_coordinator.clone(),
            nat.symmetric_rtp,
            symmetric_rtp_latch,
        )
        .await?;
        let mut media_adapter_inner = MediaAdapter::new(
            media_controller,
            store.clone(),
            config.local_ip,
            config.media_port_start,
            config.media_port_end,
        );
        media_adapter_inner.set_media_mode(config.media_mode);
        media_adapter_inner.set_offer_rtcp_mux(config.offer_rtcp_mux);
        media_adapter_inner.set_rtcp_mux_required(config.rtcp_mux_required);
        media_adapter_inner.set_rtcp_non_mux(config.rtcp_non_mux);
        media_adapter_inner.set_rtp_tap_provider(config.rtp_tap_provider.clone());
        #[cfg(all(feature = "test-hooks", feature = "dtls-srtp"))]
        media_adapter_inner.set_dtls_wrong_rtp_certificate_for_testing(
            config.dtls_present_unadvertised_rtp_certificate_for_testing,
        );
        media_adapter_inner.set_rtcp_reporting_policy(
            config.rtcp_xr_voip_metrics,
            config.rtcp_reduced_minimum_interval,
        );
        media_adapter_inner.set_ice_policy(config.ice);
        media_adapter_inner
            .set_ice_max_peer_reflexive_candidates(config.ice_max_peer_reflexive_candidates);
        // Apply RFC 4568 SDES-SRTP policy from Config (Step 2B.1).
        media_adapter_inner.set_srtp_policy(
            config.offer_srtp,
            config.srtp_required,
            config.srtp_offered_suites.clone(),
        );
        media_adapter_inner.set_dtls_srtp_policy(
            config.offer_srtp && config.srtp_keying == SrtpKeyingMode::DtlsSrtp,
        );
        media_adapter_inner.set_dtls_setup_role(config.dtls_setup_role);
        media_adapter_inner.set_dtls_actpass_answer_role(config.dtls_actpass_answer_role);
        media_adapter_inner.set_sdes_base64_mode(sdes_base64_mode);
        // Sprint 3 C1 — propagate Comfort Noise opt-in.
        media_adapter_inner.set_comfort_noise(config.comfort_noise_enabled);
        // AMR discontinuous transmission — sender-side policy, nothing to
        // negotiate (RFC 4867 defines no fmtp for DTX).
        media_adapter_inner.set_amr_dtx(config.amr_dtx);
        media_adapter_inner.set_amr_auto_cmr(config.amr_auto_cmr);
        media_adapter_inner.set_amr_mode_set(config.amr_mode_set.clone());
        // Sprint 3.5 — propagate strict codec matching policy.
        media_adapter_inner.set_strict_codec_matching(config.strict_codec_matching);
        // NEXT_STEPS C2 — propagate the configured offered codec list.
        media_adapter_inner.set_offered_codecs(config.offered_codecs.clone());
        media_adapter_inner.set_g729_annex_b(config.g729_annex_b);
        // A static media override wins over per-session STUN discovery.
        if let Some(static_addr) = config.media_public_addr {
            if config.stun_server.is_some() {
                tracing::warn!(
                    "Both Config::media_public_addr and Config::stun_server are set; \
                     using the static override and skipping STUN discovery"
                );
            }
            tracing::info!(
                "RTP public addr: {} (static override from Config::media_public_addr)",
                static_addr
            );
            media_adapter_inner.set_public_rtp_addr(Some(static_addr));
        } else {
            media_adapter_inner.set_stun_server(config.stun_server.clone());
        }
        let media_adapter = Arc::new(media_adapter_inner);
        // Inbound admission also sheds with 503 when the RTP range has no free
        // slot, so a session limit above the range's slot count is never
        // reached. Make that visible at startup.
        if let (Some(admission_limit), Some(port_slots)) = (
            config.server_call_admission_limit,
            media_adapter.configured_media_port_slots(),
        ) {
            if port_slots < admission_limit {
                tracing::warn!(
                    admission_limit,
                    port_slots,
                    media_port_start = config.media_port_start,
                    media_port_end = config.media_port_end,
                    "RTP range holds fewer calls than the server admission limit; \
                     media port admission will shed new INVITEs with 503 first"
                );
            }
        }
        // RFC 4733 DTMF bridge: adapter publishes `Event::DtmfReceived`
        // onto the API bus whenever media-core signals a DTMF event.
        media_adapter
            .set_global_coordinator(global_coordinator.clone())
            .await;

        // Load state table based on config
        let state_table = Arc::new(crate::state_table::load_state_table_with_config(
            config.state_table_path.as_deref(),
        ));

        let (state_event_tx, state_event_rx) = mpsc::channel::<
            crate::state_machine::executor::SessionEvent,
        >(config.state_event_channel_capacity);

        let state_machine = Arc::new(StateMachine::new_with_custom_table(
            state_table,
            store.clone(),
            dialog_adapter.clone(),
            media_adapter.clone(),
            state_event_tx,
            config.auto_180_ringing,
        ));

        // Wire the state machine into the dialog adapter (for REGISTER
        // response handling). The adapter holds an `Arc<OnceLock<_>>`
        // internally so this post-construction init is sound without
        // `unsafe`.
        let _ = dialog_adapter.init_state_machine(state_machine.clone());

        // Create helpers
        let helpers = Arc::new(StateMachineHelpers::new(state_machine.clone()));

        // Create incoming call channel
        let (incoming_tx, incoming_rx) = mpsc::channel(config.incoming_call_channel_capacity);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let setup_teardown_shutdown_rx = shutdown_rx.clone();
        let exact_response_shutdown_rx = shutdown_rx.clone();
        let media_quality_shutdown_rx = shutdown_rx.clone();
        let lifecycle = config
            .server_call_capacity
            .map(LifecycleIndex::with_capacity)
            .unwrap_or_default();
        let app_event_publisher = SessionEventPublisher::with_dispatcher(
            global_coordinator.clone(),
            lifecycle.clone(),
            config.session_event_dispatcher_workers,
            config.session_event_dispatcher_channel_capacity,
        )
        .with_control_sink(session_control_tx, Arc::clone(&session_control_claimed));
        state_machine.init_exact_api_event_publisher(app_event_publisher.clone());
        media_adapter
            .set_app_event_publisher(app_event_publisher.clone())
            .await;
        let fast_auto_accept_incoming_calls = config.fast_auto_accept_incoming_calls;
        let fast_auto_accept_queue_capacity = config.incoming_call_channel_capacity;
        let server_call_admission_limit = config.server_call_admission_limit;
        let server_call_admission_soft_limit = config.server_call_admission_soft_limit;
        let server_call_admission_pacing_delay_ms = config.server_call_admission_pacing_delay_ms;
        let server_overload_retry_after_secs = config.server_overload_retry_after_secs;
        let server_call_admission_lock_free = config.server_call_admission_lock_free;
        let inbound_session_history = config.inbound_session_history;
        let auto_accept_unanswered_refer = config.auto_accept_unanswered_refer;
        let inline_incoming_call_dispatch = config.session_inline_incoming_call_dispatch;
        let pending_exact_responses = Arc::new(PendingExactResponseRegistry::default());
        pending_exact_responses.attach_session_store(&store);

        let coordinator = Arc::new(Self {
            helpers,
            media_adapter: media_adapter.clone(),
            dialog_adapter: dialog_adapter.clone(),
            incoming_rx: Arc::new(RwLock::new(incoming_rx)),
            global_coordinator: global_coordinator.clone(),
            session_control_rx: tokio::sync::Mutex::new(Some(session_control_rx)),
            session_control_claimed,
            config,
            shutdown_tx,
            shutdown_flights: CoordinatorShutdownFlights::default(),
            options_draining,
            lifecycle: lifecycle.clone(),
            app_event_publisher: app_event_publisher.clone(),
            setup_teardown_scheduler: Arc::new(SetupTeardownDeadlineScheduler::default()),
            pending_exact_responses,
            session_registry: registry.clone(),
            inbound_invite_observers: StdMutex::new(HashMap::new()),
            next_inbound_invite_observer_id: AtomicU64::new(1),
            registered_credentials: std::sync::Mutex::new(None),
            self_weak: OnceLock::new(),
        });
        coordinator
            .setup_teardown_scheduler
            .attach_session_store(&store);
        let _ = coordinator.self_weak.set(Arc::downgrade(&coordinator));
        {
            // A failed RTP-component DTLS handshake ends its call. The handler
            // holds only a weak reference so it cannot keep a shut-down
            // coordinator alive.
            let weak = Arc::downgrade(&coordinator);
            coordinator
                .media_adapter
                .set_media_security_failure_handler(Arc::new(move |handle, failure| {
                    let Some(coordinator) = weak.upgrade() else {
                        return;
                    };
                    let task_coordinator = Arc::downgrade(&coordinator);
                    let _ = coordinator
                        .setup_teardown_scheduler
                        .spawn_lifecycle_task(async move {
                            if let Some(coordinator) = task_coordinator.upgrade() {
                                coordinator
                                    .end_call_after_media_security_failure(handle, failure)
                                    .await;
                            }
                        });
                }));
        }
        let mut construction_guard = CoordinatorConstructionGuard::new(Arc::clone(&coordinator));
        let setup_teardown_scheduler = Arc::clone(&coordinator.setup_teardown_scheduler);
        let setup_teardown_tasks = Arc::clone(&setup_teardown_scheduler.tasks);
        let scheduler_started = setup_teardown_tasks.spawn(run_setup_teardown_deadline_scheduler(
            Arc::downgrade(&coordinator),
            setup_teardown_scheduler,
            setup_teardown_shutdown_rx,
        ));
        debug_assert!(scheduler_started);
        let exact_response_runner_started =
            setup_teardown_tasks.spawn(run_exact_response_deadline_scheduler(
                Arc::downgrade(&coordinator),
                Arc::clone(&coordinator.pending_exact_responses),
                exact_response_shutdown_rx,
            ));
        debug_assert!(exact_response_runner_started);
        if let Some(every) = coordinator.config.media_quality_interval {
            let media_quality_sampler_started =
                setup_teardown_tasks.spawn(run_media_quality_sampler(
                    Arc::downgrade(&coordinator.media_adapter.controller),
                    every,
                    media_quality_shutdown_rx,
                ));
            debug_assert!(media_quality_sampler_started);
        }
        // Start the dialog adapter. The scheduler runner is already retained;
        // join it explicitly on constructor failure rather than relying on a
        // later last-owner drop to wake and detach it.
        if let Err(start_error) = dialog_adapter.start().await {
            if coordinator.cleanup_failed_construction().await {
                construction_guard.disarm();
            }
            return Err(start_error);
        }

        // Create and start the centralized event handler.
        // Events are published to the global coordinator's "session_to_app" channel.
        let event_handler =
            crate::adapters::SessionCrossCrateEventHandler::with_event_broadcast_and_state_machine_events(
                state_machine.clone(),
                global_coordinator.clone(),
                dialog_adapter.clone(),
                media_adapter.clone(),
                registry.clone(),
                incoming_tx,
                state_event_rx,
                app_event_publisher.clone(),
                sip_trace_owner_id,
            )
            .with_runtime_owners(
                Arc::clone(&coordinator.helpers),
                Arc::clone(&setup_teardown_tasks),
            )
            .with_fast_auto_accept_incoming_calls(
                fast_auto_accept_incoming_calls,
                fast_auto_accept_queue_capacity,
            )
            .with_server_call_admission(
                server_call_admission_limit,
                server_call_admission_soft_limit,
                server_call_admission_pacing_delay_ms,
                server_overload_retry_after_secs,
            )
            .with_server_call_admission_lock_free(server_call_admission_lock_free)
            .with_inbound_session_history(inbound_session_history)
            .with_auto_accept_unanswered_refer(auto_accept_unanswered_refer)
            .with_inline_incoming_call_dispatch(inline_incoming_call_dispatch)
            .with_causal_dialog_ingress(causal_dialog_ingress);

        // SIP_API_DESIGN_2 Phase D — give the handler a weak handle
        // back to the coordinator so the typed `IncomingRegister`
        // branch can build a response-capable wrapper. Weak avoids
        // the circular ownership loop.
        event_handler.set_coordinator(&coordinator);

        // Start the event handler (sets up channels and subscriptions). Keep
        // the same bottom-up shutdown order if construction fails after the
        // dialog adapter and scheduler have started.
        if let Err(start_error) = event_handler.start(shutdown_rx).await {
            if coordinator.cleanup_failed_construction().await {
                construction_guard.disarm();
            }
            return Err(start_error);
        }

        causal_ingress_guard.disarm();
        construction_guard.disarm();
        coordinator.start_options_keepalive();
        Ok(coordinator)
    }

    /// Start the [`Config::options_keepalive_targets`] pinger when configured.
    /// The task keeps only a weak reference and exits on shutdown.
    fn start_options_keepalive(self: &Arc<Self>) {
        let Some(settings) =
            crate::api::options_keepalive::KeepaliveSettings::from_config(&self.config)
        else {
            return;
        };
        tokio::spawn(crate::api::options_keepalive::run(
            Arc::downgrade(self),
            settings,
            self.shutdown_tx.subscribe(),
        ));
    }

    /// Publish a coordinator-scoped (not call-scoped) application event.
    pub(crate) fn publish_app_event(&self, event: crate::api::events::Event) {
        self.app_event_publisher.publish(event);
    }

    pub(crate) fn fast_auto_accept_incoming_calls(&self) -> bool {
        self.config.fast_auto_accept_incoming_calls
    }

    pub(crate) fn sip_adapter_call_capacity(&self) -> Option<usize> {
        self.config.sip_adapter_call_capacity
    }

    pub(crate) fn session_cleanup_config(&self) -> SessionCleanupConfig {
        self.config.session_cleanup
    }

    /// The configured overload backoff, also stamped on application 503s so
    /// every capacity rejection tells the caller when to retry.
    pub(crate) fn server_overload_retry_after_secs(&self) -> Option<u32> {
        self.config.server_overload_retry_after_secs
    }

    pub(crate) async fn claim_session_control_events(
        &self,
    ) -> Result<mpsc::UnboundedReceiver<crate::adapters::SessionControlEvent>> {
        let mut receiver = self.session_control_rx.lock().await;
        let receiver = receiver.take().ok_or_else(|| {
            SessionError::InvalidInput(
                "application control-event receiver already has an owner".to_string(),
            )
        })?;
        self.session_control_claimed.store(true, Ordering::Release);
        Ok(receiver)
    }

    pub(crate) fn register_exact_response_obligation(
        &self,
        obligation: Arc<crate::api::incoming::ExactResponseObligation>,
    ) -> ExactResponseRegistration {
        self.pending_exact_responses.register(obligation)
    }

    pub(crate) fn pending_exact_response_registry(&self) -> Arc<PendingExactResponseRegistry> {
        Arc::clone(&self.pending_exact_responses)
    }

    /// Return the generation-scoped setup/teardown deadline cancellation
    /// capability used by exact terminal cleanup outside this module.
    pub(crate) fn setup_teardown_deadline_cancellation(&self) -> SetupTeardownDeadlineCancellation {
        SetupTeardownDeadlineCancellation {
            scheduler: Arc::clone(&self.setup_teardown_scheduler),
        }
    }

    pub(crate) fn complete_exact_response_obligation(
        &self,
        obligation: &crate::api::incoming::ExactResponseObligation,
    ) {
        self.pending_exact_responses.remove_owner(obligation);
    }

    async fn author_pending_exact_response(
        &self,
        obligation: Arc<crate::api::incoming::ExactResponseObligation>,
        status: u16,
    ) -> ManagedExactResponseOutcome {
        author_pending_exact_response_with_adapter(self.dialog_adapter(), obligation, status).await
    }

    async fn drain_exact_responses_for_shutdown(&self) -> Result<()> {
        self.pending_exact_responses.begin_close();
        let deadline = Instant::now() + EXACT_RESPONSE_SHUTDOWN_DRAIN_TIMEOUT;
        loop {
            let pending = self.pending_exact_responses.snapshot();
            if pending.is_empty() {
                return Ok(());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(SessionError::InternalError(format!(
                    "exact response shutdown drain timed out with {} pending obligations",
                    self.pending_exact_responses.entries.len()
                )));
            }
            let attempt_timeout = remaining.min(EXACT_RESPONSE_SEND_ATTEMPT_TIMEOUT);
            let pending_registry = Arc::clone(&self.pending_exact_responses);
            let batch = run_bounded_exact_response_batch(
                pending,
                EXACT_RESPONSE_DEADLINE_CONCURRENCY,
                |obligation| {
                    let pending_registry = Arc::clone(&pending_registry);
                    async move {
                        let _fire = pending_registry.begin_fire();
                        let fallback_status = obligation.fallback_status();
                        let _ = tokio::time::timeout(
                            attempt_timeout,
                            self.author_pending_exact_response(obligation, fallback_status),
                        )
                        .await;
                    }
                },
            );
            let _ = tokio::time::timeout(remaining, batch).await;
            if self.pending_exact_responses.entries.is_empty() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(SessionError::InternalError(format!(
                    "exact response shutdown drain timed out with {} pending obligations",
                    self.pending_exact_responses.entries.len()
                )));
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    // ===== Shutdown =====

    async fn cleanup_failed_construction(&self) -> bool {
        if let Err(refresh_error) = self
            .dialog_adapter
            .abort_all_registration_refreshes_and_wait()
            .await
        {
            tracing::warn!(
                "Registration refresh tasks failed to join after coordinator construction failure; retaining dependencies: {}",
                refresh_error
            );
            return false;
        }
        self.pending_exact_responses.begin_close();
        let _ = self.shutdown_tx.send(true);
        if let Err(drain_error) = self.drain_exact_responses_for_shutdown().await {
            tracing::warn!(
                "Exact response obligations failed to drain after coordinator construction failure; retaining dependencies: {}",
                drain_error
            );
            return false;
        }
        if let Err(drain_error) = self
            .setup_teardown_scheduler
            .close_and_wait(SETUP_TEARDOWN_SCHEDULER_DRAIN_TIMEOUT)
            .await
        {
            tracing::warn!(
                "Setup/teardown scheduler failed to join after coordinator construction failure; retaining dependencies: {}",
                drain_error
            );
            return false;
        }
        let stop_succeeded = match self.dialog_adapter.stop().await {
            Ok(()) => true,
            Err(stop_error) => {
                tracing::warn!(
                    "Dialog adapter failed to stop after coordinator construction failure: {}",
                    stop_error
                );
                false
            }
        };
        if stop_succeeded {
            self.pending_exact_responses.clear();
            self.app_event_publisher.shutdown().await;
        }
        stop_succeeded
    }

    /// Shut down this coordinator and all its background tasks.
    ///
    /// This is a non-blocking best-effort shutdown. When
    /// [`Config::unregister_on_shutdown_timeout_secs`] is non-zero, active
    /// registrations are asked to unregister before the shutdown signal is
    /// sent. Use [`shutdown_gracefully`](Self::shutdown_gracefully) when the
    /// caller needs deterministic unregister completion.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>) {
    /// coordinator.shutdown();
    /// # }
    /// ```
    pub fn shutdown(&self) {
        let timeout = Duration::from_secs(self.config.unregister_on_shutdown_timeout_secs);
        let _ = self.begin_shutdown_attempt(timeout);
    }

    /// Gracefully unregister active registrations, then stop background tasks.
    ///
    /// The timeout applies per registration. Pass `None` to use
    /// [`Config::unregister_on_shutdown_timeout_secs`]. A zero timeout skips
    /// unregister and behaves like an immediate shutdown.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>) -> rvoip_sip::Result<()> {
    /// coordinator.shutdown_gracefully(Some(std::time::Duration::from_secs(2))).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn shutdown_gracefully(&self, timeout: Option<Duration>) -> Result<()> {
        let timeout = timeout.unwrap_or_else(|| {
            Duration::from_secs(self.config.unregister_on_shutdown_timeout_secs)
        });
        self.begin_shutdown_attempt(timeout)
            .wait()
            .await
            .into_result()
    }

    /// Mark this coordinator as draining for the built-in inbound OPTIONS
    /// policy ([`Config::with_options_unavailable_while_draining`]). One-way.
    pub(crate) fn mark_options_draining(&self) {
        self.options_draining.store(true, Ordering::Release);
    }

    fn begin_shutdown_attempt(&self, timeout: Duration) -> Arc<CoordinatorShutdownAttempt> {
        self.mark_options_draining();
        let (attempt, should_start) = self.shutdown_flights.begin();
        if !should_start {
            return attempt;
        }

        let Some(coordinator) = self.self_weak.get().and_then(Weak::upgrade) else {
            attempt.finish(CoordinatorShutdownOutcome::DriverPanicked);
            return attempt;
        };
        let driver_attempt = Arc::clone(&attempt);
        tokio::spawn(async move {
            let outcome =
                match std::panic::AssertUnwindSafe(coordinator.run_shutdown_sequence(timeout))
                    .catch_unwind()
                    .await
                {
                    Ok(outcome) => outcome,
                    Err(_) => {
                        tracing::error!("Coordinator shutdown driver panicked");
                        CoordinatorShutdownOutcome::DriverPanicked
                    }
                };
            driver_attempt.finish(outcome);
        });
        attempt
    }

    async fn run_shutdown_sequence(&self, timeout: Duration) -> CoordinatorShutdownOutcome {
        if !timeout.is_zero() {
            self.unregister_registered_sessions(timeout).await;
        }
        if let Err(error) = self
            .dialog_adapter
            .abort_all_registration_refreshes_and_wait()
            .await
        {
            tracing::warn!(
                "Registration refresh tasks failed to drain during shutdown; retaining SIP dependencies for retry: {}",
                error
            );
            return CoordinatorShutdownOutcome::RegistrationRefreshDrainFailed;
        }
        // A BYE is answered before its cleanup tells the session layer, which
        // the shutdown signal below stops accepting. Finish those deliveries
        // first: a stranded cleanup would make the dialog stop fail closed.
        // On error the stranded job stays registered and the dialog stop
        // below reports it.
        if let Err(error) = self
            .dialog_adapter
            .drain_bye_cleanup_before_shutdown(BYE_CLEANUP_SHUTDOWN_DRAIN_TIMEOUT)
            .await
        {
            tracing::warn!(
                "Inbound BYE cleanup did not drain before session ingress closed: {}",
                error
            );
        }
        // Stop admitting new application-control work while dialog/transport
        // resources are still available. The strong registry owns queued or
        // retained IncomingRequest values and authors an exact 503 for each
        // unclaimed obligation before the shared response supervisor closes.
        self.pending_exact_responses.begin_close();
        let _ = self.shutdown_tx.send(true);
        if let Err(error) = self.drain_exact_responses_for_shutdown().await {
            tracing::warn!(
                "Exact response obligations failed to drain during shutdown; retaining SIP dependencies for retry: {}",
                error
            );
            return CoordinatorShutdownOutcome::ExactResponseDrainFailed;
        }
        if let Err(error) = self
            .setup_teardown_scheduler
            .close_and_wait(SETUP_TEARDOWN_SCHEDULER_DRAIN_TIMEOUT)
            .await
        {
            tracing::warn!(
                "Setup/teardown scheduler failed to drain during shutdown; retaining SIP dependencies for retry: {}",
                error
            );
            return CoordinatorShutdownOutcome::SchedulerDrainFailed;
        }
        if let Err(error) = self.dialog_adapter.stop().await {
            tracing::warn!(
                "Dialog adapter stop failed during shutdown; retaining event routes for retry: {}",
                error
            );
            return CoordinatorShutdownOutcome::DialogStopFailed;
        }
        self.pending_exact_responses.clear();
        self.app_event_publisher.shutdown().await;
        // The media event hub and the media controller hold each other, and
        // the event bus keeps every registered handler (and through them the
        // adapters) alive. Release both so the SIP stack can be freed.
        self.media_adapter.controller.clear_event_hub().await;
        if let Err(error) = self.global_coordinator.shutdown().await {
            tracing::warn!("Global event coordinator shutdown failed: {}", error);
        }
        CoordinatorShutdownOutcome::Succeeded
    }

    /// Weak handles to the components a completed shutdown must free.
    /// Test-only: lets regression tests prove no reference cycle survives.
    #[cfg(test)]
    pub(crate) fn shutdown_leak_probes(&self) -> ShutdownLeakProbes {
        let dialog_manager = self.dialog_adapter.dialog_api.dialog_manager();
        ShutdownLeakProbes {
            state_machine: Arc::downgrade(&self.helpers.state_machine),
            dialog_adapter: Arc::downgrade(&self.dialog_adapter),
            media_adapter: Arc::downgrade(&self.media_adapter),
            media_controller: Arc::downgrade(&self.media_adapter.controller),
            global_coordinator: Arc::downgrade(&self.global_coordinator),
            dialog_api: Arc::downgrade(&self.dialog_adapter.dialog_api),
            dialog_manager: Arc::downgrade(dialog_manager),
            transaction_manager: Arc::downgrade(dialog_manager.core().transaction_manager()),
        }
    }

    async fn unregister_registered_sessions(&self, timeout: Duration) {
        let sessions = self.helpers.state_machine.store.get_all_sessions().await;
        for session in sessions {
            if !session.is_registered {
                continue;
            }
            let handle = RegistrationHandle {
                session_id: session.session_id.clone(),
            };
            if let Err(e) = self.unregister_and_wait(&handle, Some(timeout)).await {
                tracing::warn!(
                    "Graceful shutdown unregister failed for session {}: {}",
                    session.session_id,
                    e
                );
            }
        }
    }

    /// Return a cloneable handle that can signal
    /// [`shutdown`](Self::shutdown) from another task. Mirrors
    /// [`CallbackPeer::shutdown_handle`].
    ///
    /// [`CallbackPeer::shutdown_handle`]: crate::api::callback_peer::CallbackPeer::shutdown_handle
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>) {
    /// let stop = coordinator.shutdown_handle();
    /// tokio::spawn(async move {
    ///     stop.shutdown();
    /// });
    /// # }
    /// ```
    pub fn shutdown_handle(&self) -> crate::api::callback_peer::ShutdownHandle {
        crate::api::callback_peer::ShutdownHandle::from_coordinator(
            self.self_weak.get().cloned().unwrap_or_else(Weak::new),
        )
    }

    // ===== Event Subscription =====

    /// Subscribe to the raw cross-crate session API event stream.
    ///
    /// Returns an independent `mpsc::Receiver` for events published by this
    /// coordinator on the internal `"session_to_app"` channel. Most
    /// application code should prefer [`events`](Self::events), which wraps
    /// this raw receiver and yields typed [`Event`](crate::api::events::Event)
    /// values.
    ///
    /// Use this method only when building a custom peer type or diagnostic
    /// tool that needs access to the raw event envelope.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>) -> rvoip_sip::Result<()> {
    /// let mut raw_events = coordinator.subscribe_events().await?;
    /// tokio::spawn(async move {
    ///     while let Some(_event) = raw_events.recv().await {
    ///         // Downcast to SessionApiCrossCrateEvent for diagnostics.
    ///     }
    /// });
    /// # Ok(())
    /// # }
    /// ```
    pub async fn subscribe_events(
        &self,
    ) -> crate::errors::Result<
        tokio::sync::mpsc::Receiver<
            std::sync::Arc<dyn rvoip_infra_common::events::cross_crate::CrossCrateEvent>,
        >,
    > {
        self.global_coordinator
            .subscribe(crate::adapters::SESSION_TO_APP_CHANNEL)
            .await
            .map_err(|e| {
                crate::errors::SessionError::InternalError(format!(
                    "Failed to subscribe to session events: {}",
                    e
                ))
            })
    }

    /// Subscribe to bounded, opt-in security and renegotiation diagnostics.
    ///
    /// This stream carries details that cannot be added to the exhaustive
    /// [`Event`](crate::api::events::Event) enum without breaking existing
    /// pattern matches. Lagging receivers may lose observations;
    /// diagnostics never block signaling or call-state transitions.
    pub fn subscribe_diagnostics(
        &self,
    ) -> tokio::sync::broadcast::Receiver<crate::api::events::DiagnosticEvent> {
        self.app_event_publisher.subscribe_diagnostics()
    }

    /// Return a typed, unfiltered [`EventReceiver`](crate::api::stream_peer::EventReceiver) that yields
    /// [`crate::api::events::Event`] values across all sessions and
    /// registration lifecycles owned by this coordinator.
    ///
    /// Use when a single consumer needs every session API event, for example
    /// a b2bua coordinator, activity log, or registration monitor. For
    /// per-leg call logic prefer [`events_for_session`][Self::events_for_session].
    ///
    /// The returned receiver already handles the downcast from the raw
    /// cross-crate broadcast and exposes filtering helpers like
    /// [`EventReceiver::next_dtmf`](crate::api::stream_peer::EventReceiver::next_dtmf),
    /// [`EventReceiver::next_incoming`](crate::api::stream_peer::EventReceiver::next_incoming),
    /// and
    /// [`EventReceiver::next_transfer`](crate::api::stream_peer::EventReceiver::next_transfer).
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>) -> rvoip_sip::Result<()> {
    /// use rvoip_sip::Event;
    ///
    /// let mut events = coordinator.events().await?;
    /// if let Some(Event::RegistrationSuccess { registrar, .. }) = events.next().await {
    ///     println!("registered with {registrar}");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn events(&self) -> Result<crate::api::stream_peer::EventReceiver> {
        let rx = self.subscribe_events().await?;
        Ok(crate::api::stream_peer::EventReceiver::new(rx))
    }

    /// Claim the coordinator's single response-capable control stream.
    ///
    /// Only one control owner may exist. It receives every application event
    /// once, through the private stream; response-bearing inbound requests
    /// such as SIP INFO carry their exact session handles there. The owner
    /// never yields the sanitized public observational copies, so it does not
    /// subscribe to them, and its stream ends when the control stream closes.
    /// Further calls return an error. Libraries that only monitor calls
    /// should continue to use [`events`](Self::events).
    pub async fn events_with_control(
        self: &Arc<Self>,
    ) -> Result<crate::api::stream_peer::EventReceiver> {
        let control = self.claim_session_control_events().await?;
        Ok(crate::api::stream_peer::EventReceiver::control_only(
            control,
            Arc::clone(self),
        ))
    }

    /// Return an [`EventReceiver`](crate::api::stream_peer::EventReceiver) that only yields events whose
    /// `call_id` matches `id`. Per-session filtering happens in the
    /// receiver's `next()` loop.
    ///
    /// Registration lifecycle events do not carry a call id, so they are only
    /// visible on [`events`](Self::events), not on per-session receivers.
    ///
    /// Intended for b2bua-style consumers that need to watch both legs of
    /// a bridged call independently:
    ///
    /// ```no_run
    /// # use rvoip_sip::{Event, SessionId, UnifiedCoordinator};
    /// # async fn example(coord: &UnifiedCoordinator, inbound: &SessionId, outbound: &SessionId) {
    /// let mut inbound_events = coord.events_for_session(inbound).await.unwrap();
    /// let mut outbound_events = coord.events_for_session(outbound).await.unwrap();
    /// tokio::select! {
    ///     Some(Event::CallEnded { .. }) = inbound_events.next() => {
    ///         // inbound leg ended — tear down the outbound leg
    ///     }
    ///     Some(Event::CallEnded { .. }) = outbound_events.next() => {
    ///         // outbound leg ended — tear down the inbound leg
    ///     }
    /// }
    /// # }
    /// ```
    ///
    /// **Caller contract:** open the receiver *before* any event of
    /// interest fires. Events are lost if no subscriber is attached at
    /// publish time. For incoming calls the safe pattern is:
    /// 1. Wait for an `IncomingCall` event on the unfiltered
    ///    [`events()`][Self::events] receiver.
    /// 2. Open `events_for_session(&id)` with the new `SessionId`.
    /// 3. Call `accept_call_with_sdp()` (post-acceptance events then
    ///    reach the filtered receiver).
    ///
    /// # Examples
    ///
    /// See the b2bua-style event split above for a complete `tokio::select!`
    /// example.
    pub async fn events_for_session(
        &self,
        id: &SessionId,
    ) -> Result<crate::api::stream_peer::EventReceiver> {
        let rx = self.subscribe_events().await?;
        let mut receiver = crate::api::stream_peer::EventReceiver::filtered(rx, id.clone());

        // Race repair: SESSION_TO_APP_CHANNEL is broadcast — a subscriber
        // added here cannot observe events that fired before this call
        // returned. On a fast loopback, `invite → 200 OK → CallAnswered`
        // can complete in well under a millisecond, so callers that follow
        // the documented `invite().send() → events_for_session → wait for
        // CallAnswered` pattern would otherwise deadlock. Inspect the
        // session's *current* state and synthesize the events the caller
        // would have observed had they been subscribed earlier.
        if let Ok(state) = self.helpers.get_state(id).await {
            use crate::types::CallState;
            match state {
                CallState::Active
                | CallState::Bridged
                | CallState::OnHold
                | CallState::HoldPending
                | CallState::EarlyMedia
                | CallState::Resuming
                | CallState::Muted => {
                    receiver.prime(crate::api::events::Event::CallAnswered {
                        call_id: id.clone(),
                        sdp: None,
                    });
                }
                CallState::Failed(reason) => {
                    receiver.prime(crate::api::events::Event::CallFailed {
                        call_id: id.clone(),
                        reason: reason.to_string(),
                        status_code: 500,
                    });
                }
                CallState::Terminated | CallState::Cancelled => {
                    receiver.prime(crate::api::events::Event::CallEnded {
                        call_id: id.clone(),
                        reason: format!("session in state {state:?}"),
                    });
                }
                _ => {}
            }
        }

        Ok(receiver)
    }

    pub(crate) async fn lifecycle_snapshot(&self, id: &SessionId) -> CallLifecycleSnapshot {
        let (state, media_security, media) = self
            .helpers
            .state_machine
            .store
            .with_session(id, |session| {
                (
                    Some(session.call_state),
                    session.media_security.clone(),
                    Self::negotiated_media_from_session(session),
                )
            })
            .unwrap_or((None, None, None));
        let mut snapshot = self.lifecycle.snapshot(id, state);
        if snapshot.media_security.is_none() {
            snapshot.media_security = media_security;
        }
        if snapshot.media.is_none() {
            snapshot.media = media;
        }
        snapshot
    }

    pub(crate) fn lifecycle_index(&self) -> LifecycleIndex {
        self.lifecycle.clone()
    }

    pub(crate) async fn lifecycle_snapshot_exact(
        &self,
        handle: &SessionRegistryHandle,
    ) -> Result<CallLifecycleSnapshot> {
        let current = self
            .helpers
            .state_machine
            .store
            .get_session_snapshot_exact(handle)
            .ok();
        let state = current.as_ref().map(|session| session.call_state);
        let media_security = current
            .as_ref()
            .and_then(|session| session.media_security.clone());
        let media = current
            .as_ref()
            .and_then(|snapshot| Self::negotiated_media_from_session(snapshot.state()));
        let mut snapshot = self.lifecycle.snapshot_exact(handle, state);
        if snapshot.media_security.is_none() {
            snapshot.media_security = media_security;
        }
        if snapshot.media.is_none() {
            snapshot.media = media;
        }
        let has_exact_evidence = current.is_some()
            || !snapshot.progress.is_empty()
            || snapshot.answered.is_some()
            || snapshot.media_security.is_some()
            || snapshot.media.is_some()
            || snapshot.terminal.is_some()
            || snapshot.latest_transfer_outcome.is_some();
        has_exact_evidence.then_some(snapshot).ok_or_else(|| {
            SessionError::SessionNotFound(format!(
                "Session {} exact lifecycle is unavailable",
                handle.session_id()
            ))
        })
    }

    pub(crate) fn lifecycle_watcher_exact(
        &self,
        handle: &SessionRegistryHandle,
    ) -> tokio::sync::watch::Receiver<u64> {
        self.lifecycle.watcher_exact(handle)
    }

    #[doc(hidden)]
    pub async fn publish_app_event_for_test(&self, event: crate::api::events::Event) -> Result<()> {
        self.app_event_publisher.publish_now(event).await
    }

    #[cfg(test)]
    pub(crate) fn publish_app_event_exact_for_test(
        &self,
        handle: &SessionRegistryHandle,
        event: crate::api::events::Event,
    ) -> Result<()> {
        self.helpers
            .state_machine
            .store
            .get_session_snapshot_exact(handle)
            .map_err(|_| SessionError::SessionNotFound(handle.session_id().to_string()))?;
        self.app_event_publisher.publish_exact(handle, event);
        Ok(())
    }

    // ===== Simple Call Operations =====

    /// Spawn an outbound leg linked to a transferor session for RFC 3515
    /// §2.4.5 progress reporting. The new leg's `SessionState` carries
    /// `transferor_session_id = Some(..)` before the state machine
    /// dispatches `MakeCall`, so every subsequent `Dialog180Ringing` /
    /// `Dialog200OK` / failure fires a progress NOTIFY back on the
    /// transferor's REFER subscription. This is the b2bua wrapper crate's
    /// primary REFER-forwarding entry point.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, transferor: rvoip_sip::SessionId) -> rvoip_sip::Result<()> {
    /// let new_leg = coordinator.make_transfer_leg(
    ///     "sip:service@127.0.0.1:5060",
    ///     "sip:target@example.com",
    ///     &transferor,
    /// ).await?;
    /// # let _ = new_leg;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn make_transfer_leg(
        &self,
        from: &str,
        to: &str,
        transferor_session_id: &SessionId,
    ) -> Result<SessionId> {
        self.helpers
            .make_transfer_leg(from, to, transferor_session_id)
            .await
    }

    /// Retroactively link an existing session as a transfer leg of
    /// `transferor_session_id`. Prefer [`make_transfer_leg`](Self::make_transfer_leg) — this
    /// lower-level primitive accepts a race window in which dialog
    /// events fired before the linkage is set silently drop their
    /// corresponding progress NOTIFY.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, leg: rvoip_sip::SessionId, transferor: rvoip_sip::SessionId) -> rvoip_sip::Result<()> {
    /// coordinator.set_transferor_session(&leg, &transferor).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn set_transferor_session(
        &self,
        leg_session_id: &SessionId,
        transferor_session_id: &SessionId,
    ) -> Result<()> {
        self.helpers
            .set_transferor_session(leg_session_id, transferor_session_id)
            .await
    }

    /// Accept an incoming call.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, incoming: rvoip_sip::SessionId) -> rvoip_sip::Result<()> {
    /// coordinator.accept_call(&incoming).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn accept_call(&self, session_id: &SessionId) -> Result<()> {
        let result = self.helpers.accept_call(session_id).await;
        self.schedule_setup_teardown_timeout_if_current(
            session_id,
            SetupTeardownWatchdogKind::AcceptedCall,
        )
        .await;
        result
    }

    /// Accept an incoming call with a caller-supplied SDP answer. Bypasses
    /// local media negotiation — intended for b2bua flows where the answer
    /// body comes from the outbound leg's 200 OK. See
    /// [`StateMachineHelpers::accept_call_with_sdp`] for the mechanism.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, incoming: rvoip_sip::SessionId, answer_sdp: String) -> rvoip_sip::Result<()> {
    /// coordinator.accept_call_with_sdp(&incoming, answer_sdp).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn accept_call_with_sdp(&self, session_id: &SessionId, sdp: String) -> Result<()> {
        let result = self.helpers.accept_call_with_sdp(session_id, sdp).await;
        self.schedule_setup_teardown_timeout_if_current(
            session_id,
            SetupTeardownWatchdogKind::AcceptedCallWithSdp,
        )
        .await;
        result
    }

    /// Internal exact-lifetime accept path used by `AcceptBuilder` after its
    /// complete response envelope has been frozen.
    pub(crate) async fn accept_call_with_response(
        &self,
        session_id: &SessionId,
        lifecycle_handle: &SessionRegistryHandle,
        sdp: Option<String>,
        extras: Vec<rvoip_sip_core::types::TypedHeader>,
    ) -> Result<()> {
        let watchdog_kind = if sdp.is_some() {
            SetupTeardownWatchdogKind::AcceptedCallWithSdp
        } else {
            SetupTeardownWatchdogKind::AcceptedCall
        };
        let result = self
            .helpers
            .accept_call_with_response(session_id, lifecycle_handle, sdp, extras)
            .await;
        self.schedule_setup_teardown_timeout_exact_if_current(lifecycle_handle, watchdog_kind)
            .await;
        result
    }

    /// Hang up or cancel a call.
    ///
    /// Established calls send BYE. Ringing or early-media outbound calls send
    /// CANCEL and do not publish `CallCancelled` until the INVITE reaches a
    /// terminal outcome. If the outbound INVITE has not received a provisional
    /// response yet, cancel intent is recorded and CANCEL is sent only if it
    /// later becomes legal; a fast 200 OK is ACKed and immediately BYE-cleaned.
    /// Use [`SessionHandle::hangup_and_wait`](crate::api::handle::SessionHandle::hangup_and_wait)
    /// when the caller needs to wait for the terminal API event.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, call_id: rvoip_sip::SessionId) -> rvoip_sip::Result<()> {
    /// let mut events = coordinator.events_for_session(&call_id).await?;
    /// coordinator.hangup(&call_id).await?;
    /// // Wait for Event::CallEnded / CallFailed / CallCancelled if needed.
    /// # let _ = events.next().await;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn hangup(&self, session_id: &SessionId) -> Result<()> {
        let handle = self
            .helpers
            .state_machine
            .store
            .lifecycle_handle(session_id)
            .ok_or_else(|| {
                SessionError::SessionNotFound(format!(
                    "Session {} has no current exact hangup lifetime",
                    session_id.0
                ))
            })?;
        self.hangup_exact(&handle).await
    }

    pub(crate) async fn hangup_exact(&self, handle: &SessionRegistryHandle) -> Result<()> {
        self.hangup_exact_with_reason(handle, "Local hangup").await
    }

    /// Publish [`Event::MediaSecurityFailed`] for a call whose RTP-component
    /// key agreement failed, then end the call with an RFC 3326 `Reason`
    /// naming the failure.
    ///
    /// The teardown follows the call's state, through the same exact
    /// authorities as an application hangup or rejection: BYE for an
    /// answered call (an inbound call still waiting for its ACK sends BYE
    /// once the ACK arrives), CANCEL for an outbound call that is not
    /// answered yet, and `488 Not Acceptable Here` for an inbound call that
    /// is not answered yet. A call that is already being torn down is left
    /// alone, so this never races a second teardown.
    async fn end_call_after_media_security_failure(
        &self,
        handle: SessionRegistryHandle,
        failure: crate::api::events::MediaSecurityFailure,
    ) {
        const REASON_TEXT: &str = "DTLS-SRTP handshake failed";
        let store = &self.helpers.state_machine.store;
        let Ok(snapshot) = store.get_session_snapshot_exact(&handle) else {
            return;
        };
        let (role, call_state) = {
            let state = snapshot.state();
            (state.role, state.call_state)
        };
        if matches!(
            call_state,
            CallState::Idle
                | CallState::CancelPending
                | CallState::Cancelling
                | CallState::AnsweringHangupPending
                | CallState::Terminating
                | CallState::Terminated
                | CallState::Cancelled
                | CallState::Failed(_)
        ) {
            return;
        }

        self.app_event_publisher.publish_exact(
            &handle,
            crate::api::events::Event::MediaSecurityFailed {
                call_id: handle.session_id().clone(),
                keying: crate::api::events::MediaSecurityKeying::DtlsSrtp,
                reason: failure,
            },
        );
        let reason_header = || {
            rvoip_sip_core::types::TypedHeader::Reason(rvoip_sip_core::types::reason::Reason::new(
                "SIP",
                488,
                Some(REASON_TEXT.to_string()),
            ))
        };

        let unanswered_inbound =
            role == Role::UAS && matches!(call_state, CallState::Ringing | CallState::EarlyMedia);
        let result = if unanswered_inbound {
            self.reject_incoming_with_extras_exact(
                &handle,
                488,
                "Not Acceptable Here",
                vec![reason_header()],
            )
            .await
        } else {
            // Stage the Reason for whichever request the hangup sends: BYE
            // (also after a 2xx that races a CANCEL) and CANCEL.
            let unanswered_outbound = role == Role::UAC
                && matches!(
                    call_state,
                    CallState::Initiating | CallState::Ringing | CallState::EarlyMedia
                );
            let mut cancel_headers = self.dialog_adapter.auto_emit_extra_headers.clone();
            cancel_headers.push(reason_header());
            let staged = match store.state_machine_lane_exact(&handle) {
                Some(lane) => {
                    let _guard = lane.lock_owned().await;
                    store
                        .update_session_exact_now(&handle, |session| {
                            session.pending_bye_reason =
                                Some(("SIP".to_string(), 488, Some(REASON_TEXT.to_string())));
                            session.local_end_reason = Some(REASON_TEXT.to_string());
                            if unanswered_outbound && session.pending_cancel_options.is_none() {
                                session.pending_cancel_options = Some(Arc::new(
                                    rvoip_sip_dialog::api::unified::CancelRequestOptions {
                                        reason: None,
                                        extra_headers: cancel_headers,
                                    },
                                ));
                            }
                        })
                        .is_ok()
                }
                None => false,
            };
            if !staged {
                return;
            }
            self.hangup_exact_with_reason(&handle, REASON_TEXT).await
        };
        if let Err(error) = result {
            tracing::warn!(
                session = %handle.session_id().0,
                "ending the call after a DTLS-SRTP failure did not complete: {error}"
            );
        }
    }

    /// Join the one exact hangup authority while supplying the terminal reason
    /// used by its eventual committed release. Automatic lifecycle owners use
    /// this same path as public hangup so BYE dispatch, final-response
    /// confirmation, lifecycle commit, and resource release cannot diverge.
    async fn hangup_exact_with_reason(
        &self,
        handle: &SessionRegistryHandle,
        reason: impl Into<String>,
    ) -> Result<()> {
        self.hangup_exact_with_reason_reporting(handle, reason.into(), None)
            .await
    }

    /// Exact local hangup that also reports, as soon as the session lane has
    /// decided it, whether `HangupCall` took a transition. `false` means the
    /// state it met under the lane had no hangup row (a peer BYE, CANCEL or
    /// other terminal won the lane first) and this call sent nothing. The
    /// sender is dropped without a value when this call joins another
    /// retained hangup or dispatch fails, because then this call has no lane
    /// outcome of its own. The returned future still joins the whole
    /// operation (dispatch, wire confirmation, finalization).
    pub(crate) async fn hangup_exact_reporting_dispatch(
        &self,
        handle: &SessionRegistryHandle,
        dispatched: tokio::sync::oneshot::Sender<bool>,
    ) -> Result<()> {
        self.hangup_exact_with_reason_reporting(
            handle,
            "Local hangup".to_string(),
            Some(dispatched),
        )
        .await
    }

    async fn hangup_exact_with_reason_reporting(
        &self,
        handle: &SessionRegistryHandle,
        reason: String,
        dispatched: Option<tokio::sync::oneshot::Sender<bool>>,
    ) -> Result<()> {
        // One exact SessionStateCell owns one retained hangup operation. The
        // public caller is only a waiter: dropping it cannot cancel dispatch,
        // wire confirmation, or finalization, and another caller joins the
        // same completion instead of crossing a shared generation fence.
        let Some(control) = self
            .helpers
            .state_machine
            .store
            .hangup_control_exact(handle)
        else {
            return Err(SessionError::SessionNotFound(format!(
                "Session {} has no current exact hangup lifetime",
                handle.session_id().0
            )));
        };
        let coordinator = self
            .self_weak
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(|| {
                SessionError::InternalError("exact hangup supervisor is unavailable".to_string())
            })?;
        if !control.try_start() {
            drop(coordinator);
            // Joining another owner's operation: this call has no lane
            // outcome of its own, so release the reporter before waiting.
            drop(dispatched);
            return shared_hangup_completion_result(control.wait_for_completion().await);
        }

        let retained_control = Arc::clone(&control);
        let retained_handle = handle.clone();
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        let completion_guard = RetainedHangupTaskCompletion::new(retained_control);
        let hangup_scheduler = Arc::clone(&self.setup_teardown_scheduler);
        let spawned =
            hangup_scheduler.spawn_lifecycle_task(async move {
                let mut completion_guard = completion_guard;
                let result = match std::panic::AssertUnwindSafe(
                    coordinator.hangup_serialized_exact(&retained_handle, reason, dispatched),
                )
                .catch_unwind()
                .await
                {
                    Ok(result) => result,
                    Err(_) => Err(SessionError::InternalError(
                        "exact hangup operation stopped unexpectedly".to_string(),
                    )),
                };
                completion_guard.finish(result.is_ok());
                let _ = result_tx.send(result);
            });
        if !spawned {
            return shared_hangup_completion_result(control.wait_for_completion().await);
        }

        match result_rx.await {
            Ok(result) => result,
            Err(_) => shared_hangup_completion_result(control.wait_for_completion().await),
        }
    }

    async fn hangup_serialized_exact(
        &self,
        handle: &SessionRegistryHandle,
        reason: String,
        dispatched: Option<tokio::sync::oneshot::Sender<bool>>,
    ) -> Result<()> {
        let _bye_wait_owner = self.dialog_adapter.begin_outgoing_bye_wait_exact(handle)?;
        let initial_state = self
            .helpers
            .state_machine
            .store
            .get_session_snapshot_exact(handle)
            .ok()
            .map(|session| session.call_state);
        // Fence the per-session retained transaction before dispatch. A BYE
        // send can complete and retain its exact transaction, then lose the
        // final state-store revision race to a synchronous peer response. In
        // that case dispatch reports a bookkeeping error even though the wire
        // operation must still be joined and reclaimed below.
        let bye_generation_before_dispatch = self
            .dialog_adapter
            .outgoing_bye_generation_exact(handle)
            .unwrap_or(0);
        let dispatch = self.helpers.hangup_exact_transitioned(handle).await;
        // `initial_state` is read before the session lane. A peer BYE that
        // holds the lane can commit Terminated in between (its CleanupMedia
        // action is what fails a media pump that then asks for this hangup);
        // the queued HangupCall finds no transition and sends nothing.
        // Joining a confirmation for that never-sent BYE would hold this
        // retained operation, and every waiter's terminal publication, until
        // the non-INVITE transaction timeout. The lane's own outcome decides.
        let hangup_was_noop = matches!(dispatch, Ok(false));
        if let (Some(dispatched), Ok(transitioned)) = (dispatched, dispatch.as_ref()) {
            let _ = dispatched.send(*transitioned);
        }
        let dispatch = dispatch.map(|_| ());
        let established_dialog = initial_state.is_some_and(local_hangup_sends_bye);
        let retained_new_bye = established_dialog
            && self
                .dialog_adapter
                .has_outgoing_bye_after_exact(handle, bye_generation_before_dispatch);

        if dispatch.is_ok() || retained_new_bye {
            // The coordinator/state machine is now the sole protocol teardown
            // authority for this exact call. It may send CANCEL immediately,
            // defer it until a provisional response makes it legal, or ACK+BYE
            // a racing 2xx. Managed initial-INVITE release must therefore
            // retire local ownership without starting a competing CANCEL/BYE
            // loop.
            self.dialog_adapter
                .mark_initial_invite_protocol_teardown_exact(handle);
        }
        // An established local hangup is not acknowledged merely because a
        // concurrent dialog event has already published terminal lifecycle
        // evidence. Join this exact BYE transaction before the generic
        // observed-terminal shortcut can convert teardown into success. A
        // 2xx confirms receipt; RFC 3261 §15.1.1 also makes an exact 481 a
        // graceful terminal result because it proves the peer no longer has
        // the dialog (the ordinary simultaneous-BYE race). The confirmation
        // helper always performs exact local reclamation on any other
        // timeout/non-2xx while preserving that wire failure for the caller.
        if established_dialog && !hangup_was_noop {
            return complete_established_bye_dispatch(
                dispatch,
                retained_new_bye,
                self.finalize_confirmed_local_bye_exact(handle, reason),
            )
            .await;
        }
        dispatch?;
        if self
            .lifecycle_snapshot_exact(handle)
            .await
            .is_ok_and(|snapshot| snapshot.terminal.is_some())
        {
            self.release_after_observed_terminal_exact(handle).await;
            return Ok(());
        }
        // A hangup after 200 OK and before ACK moves the session to
        // `AnsweringHangupPending`, which re-stamps `entered_state_at`. The
        // accept watchdog armed for `Answering` then finds itself stale and
        // disarms, and a cancellation watchdog does not watch this state, so
        // with the ACK lost nothing would ever end the call or release its
        // session and media port.
        let state_after_hangup = self
            .helpers
            .state_machine
            .store
            .get_session_snapshot_exact(handle)
            .ok()
            .map(|session| session.call_state);
        let watchdog = local_hangup_watchdog_kind(
            state_after_hangup,
            self.config.session_cleanup.pending_hangup_watchdog,
        );
        if watchdog == SetupTeardownWatchdogKind::AcceptedCall {
            crate::cleanup_diag::record_pending_hangup_watchdog_armed();
        }
        self.schedule_setup_teardown_timeout_exact_if_current(handle, watchdog)
            .await;
        Ok(())
    }

    /// RTP packets received for an ownerless session, so the orphan sweeper
    /// never reclaims a call whose media still flows.
    pub(crate) async fn orphan_rtp_packets_received(&self, session_id: &SessionId) -> Option<u64> {
        self.media_adapter
            .media_activity_count(session_id, false)
            .await
    }

    /// Identity and state of every current session-store lifetime.
    pub(crate) fn orphan_sweep_entries(&self) -> Vec<crate::orphan_sweep::SweepEntry> {
        self.helpers.state_machine.store.sweep_entries()
    }

    /// Release one session that has had no owner (no adapter route, no
    /// in-flight rejection or reclaim) and no new RTP for the orphan TTL.
    ///
    /// An established call is first given a bounded BYE so the peer does not
    /// keep it. Every lifetime then goes through the forced local reclaim:
    /// dialog and media cleanup (which returns its media port) and slot
    /// removal, ending in the counted slot force-release if lower cleanup
    /// fails. Each step is bounded and only waiters stop, so a retained
    /// hangup keeps running. Raw identifiers are never re-resolved.
    pub(crate) async fn reclaim_orphan_session_exact(
        &self,
        handle: &SessionRegistryHandle,
    ) -> crate::cleanup_diag::OrphanSessionReclaimOutcome {
        use crate::cleanup_diag::OrphanSessionReclaimOutcome as Outcome;
        let store = Arc::clone(&self.helpers.state_machine.store);
        let Ok(state) = store
            .get_session_snapshot_exact(handle)
            .map(|session| session.call_state)
        else {
            return Outcome::AlreadyReleased;
        };
        if crate::orphan_sweep::established_state(state) {
            let _ = tokio::time::timeout(
                ORPHAN_GRACEFUL_HANGUP_TIMEOUT,
                self.hangup_exact_with_reason(handle, "SIP session had no owner"),
            )
            .await;
            if store.get_session_retained_snapshot_exact(handle).is_err() {
                return Outcome::Graceful;
            }
        }
        let reclaimed = tokio::time::timeout(ORPHAN_RECLAIM_FINISH_TIMEOUT, async {
            self.begin_force_reclaim_local_session_exact(handle)
                .await
                .finish()
                .await;
        })
        .await;
        if reclaimed.is_ok() {
            return Outcome::Forced;
        }
        let _ = tokio::time::timeout(
            ORPHAN_SLOT_RELEASE_TIMEOUT,
            self.force_release_session_slot_exact(handle, "orphan-session-reclaim-timed-out"),
        )
        .await;
        Outcome::TimedOut
    }

    /// Allocate real media (and so a media port) for a test lifetime.
    #[cfg(test)]
    pub(crate) async fn allocate_media_for_test(&self, session_id: &SessionId) -> Result<()> {
        self.media_adapter
            .create_session(session_id)
            .await
            .map(|_| ())
    }

    async fn release_after_observed_terminal(&self, session_id: &SessionId) {
        let Some(handle) = self
            .helpers
            .state_machine
            .store
            .lifecycle_handle(session_id)
        else {
            return;
        };
        self.release_after_observed_terminal_exact(&handle).await;
    }

    pub(crate) async fn release_after_observed_terminal_exact(
        &self,
        handle: &SessionRegistryHandle,
    ) {
        let session_id = handle.session_id();
        let release_guard = crate::cleanup_diag::stage_guard(
            crate::cleanup_diag::CleanupStage::TerminalRelease,
            &session_id.0,
        );
        match release_exact_local_resources(
            Arc::clone(&self.helpers.state_machine.store),
            Arc::clone(&self.helpers),
            Arc::clone(&self.dialog_adapter),
            Arc::clone(&self.media_adapter),
            Some(Arc::clone(&self.pending_exact_responses)),
            Some(self.setup_teardown_deadline_cancellation()),
            handle.clone(),
        )
        .await
        {
            Ok(()) => release_guard.finish_success(),
            Err(error) => {
                tracing::debug!(%error, "exact release after observed terminal was incomplete");
                release_guard.finish_failure();
            }
        }
    }

    /// Compensate an outbound setup that failed after session allocation but
    /// before `OutboundCallBuilder::send` could return a usable call id.
    /// Cleanup is deliberately best-effort and idempotent; the original
    /// dispatch error remains the public result.
    ///
    /// Release waits for the session's teardown, which waits for protocol
    /// cleanup of a possibly-sent INVITE and, if that never drains, for a
    /// fail-closed quarantine that never ends. The caller waits at most
    /// [`OUTBOUND_SETUP_ROLLBACK_WAIT`]; the release keeps running as a
    /// retained lifecycle task, so a slow drain is never cut short and
    /// `send` never hangs on it.
    pub(crate) async fn rollback_outbound_setup(&self, session_id: &SessionId) {
        tracing::debug!(
            session_id = %session_id,
            "rolling back partially allocated outbound setup"
        );
        let (released_tx, released_rx) = tokio::sync::oneshot::channel();
        let admitted = self
            .self_weak
            .get()
            .and_then(Weak::upgrade)
            .is_some_and(|coordinator| {
                let release_session = session_id.clone();
                self.setup_teardown_scheduler
                    .spawn_lifecycle_task(async move {
                        coordinator
                            .release_after_observed_terminal(&release_session)
                            .await;
                        let _ = released_tx.send(());
                    })
            });
        let finished = if admitted {
            tokio::time::timeout(OUTBOUND_SETUP_ROLLBACK_WAIT, released_rx)
                .await
                .is_ok()
        } else {
            // Shutdown has closed lifecycle admission: release inline, still
            // bounded.
            tokio::time::timeout(
                OUTBOUND_SETUP_ROLLBACK_WAIT,
                self.release_after_observed_terminal(session_id),
            )
            .await
            .is_ok()
        };
        if !finished {
            tracing::warn!(
                session_id = %session_id,
                wait_ms = OUTBOUND_SETUP_ROLLBACK_WAIT.as_millis() as u64,
                "outbound setup rollback is still draining; returning the setup error"
            );
        }
    }

    pub(crate) async fn schedule_outbound_setup_timeout(&self, session_id: &SessionId) {
        self.schedule_setup_teardown_timeout_if_current(
            session_id,
            SetupTeardownWatchdogKind::OutboundSetup,
        )
        .await;
    }

    pub(crate) async fn schedule_inbound_setup_timeout(&self, session_id: &SessionId) {
        self.schedule_setup_teardown_timeout_if_current(
            session_id,
            SetupTeardownWatchdogKind::InboundSetup,
        )
        .await;
    }

    pub(crate) async fn schedule_active_call_media_timeout_if_current(
        &self,
        session_id: &SessionId,
    ) {
        let no_media_timeout = Duration::from_secs(self.config.active_call_no_media_timeout_secs);
        let media_idle_timeout =
            Duration::from_secs(self.config.active_call_media_idle_timeout_secs);
        let rtcp_counts_as_media = self.config.active_call_rtcp_counts_as_media;
        if no_media_timeout.is_zero() && media_idle_timeout.is_zero() {
            return;
        }

        let Ok((role, call_state, handle, entered_state_at)) = self
            .helpers
            .state_machine
            .store
            .with_session(session_id, |session| {
                (
                    session.role,
                    session.call_state,
                    session.lifecycle_handle.clone(),
                    session.entered_state_at,
                )
            })
        else {
            return;
        };
        if role != Role::UAS || call_state != CallState::Active {
            return;
        }
        let Some(handle) = handle else {
            return;
        };

        let session_id = session_id.clone();
        let state_machine = Arc::clone(&self.helpers.state_machine);
        let media_adapter = Arc::clone(&self.media_adapter);
        let coordinator = self.self_weak.get().cloned();
        let watchdog_scheduler = Arc::clone(&self.setup_teardown_scheduler);
        let task_scheduler = Arc::clone(&watchdog_scheduler);
        let _ = watchdog_scheduler.spawn_lifecycle_task(async move {
            let Some(initial_packets_received) = media_adapter
                .media_activity_count(&session_id, rtcp_counts_as_media)
                .await
            else {
                return;
            };
            let mut last_packets_received = initial_packets_received;
            let mut saw_media = initial_packets_received > 0;
            loop {
                let timeout = if saw_media {
                    media_idle_timeout
                } else if !no_media_timeout.is_zero() {
                    no_media_timeout
                } else {
                    media_idle_timeout
                };
                if timeout.is_zero() {
                    return;
                }

                if !task_scheduler.sleep_or_closed(timeout).await
                    || !task_scheduler.is_accepting()
                {
                    return;
                }

                let Ok(current) = state_machine.store.get_session_snapshot_exact(&handle) else {
                    return;
                };
                let current = current.state();
                if current.role != Role::UAS
                    || current.call_state != CallState::Active
                    || current.entered_state_at != entered_state_at
                {
                    return;
                }

                let Some(packets_received) = media_adapter
                    .media_activity_count(&session_id, rtcp_counts_as_media)
                    .await
                else {
                    return;
                };

                if packets_received > last_packets_received {
                    saw_media = true;
                    last_packets_received = packets_received;
                    continue;
                }

                let reason = if saw_media {
                    format!(
                        "Active call released after RTP was idle for {}s",
                        timeout.as_secs()
                    )
                } else {
                    format!(
                        "Active call released after no RTP was received within {}s after answer",
                        timeout.as_secs()
                    )
                };

                tracing::warn!(
                    "active call media watchdog firing for session {} after {:?}: last_packets_received={}, saw_media={}",
                    session_id,
                    timeout,
                    last_packets_received,
                    saw_media
                );

                let Some(coordinator) = coordinator.as_ref().and_then(Weak::upgrade) else {
                    return;
                };
                if let Err(err) = coordinator
                    .hangup_exact_with_reason(&handle, reason)
                    .await
                {
                    tracing::warn!(
                        "active call media watchdog failed exact confirmed hangup for {} in state {:?}: {}",
                        session_id,
                        current.call_state,
                        err
                    );
                }
                return;
            }
        });
    }

    pub(crate) fn setup_teardown_timeout_duration(&self) -> Duration {
        Duration::from_secs(self.config.setup_teardown_timeout_secs)
    }

    pub(crate) fn reinvite_completion_timeout_duration(&self) -> Duration {
        // The dialog transaction owns Timer B. Waiting less than that interval
        // would let this adapter report failure while a still-live re-INVITE
        // later commits. The small grace covers transaction-event projection;
        // after Timer B there is no request left that can accept a late final.
        self.dialog_adapter
            .non_invite_transaction_timeout()
            .saturating_add(Duration::from_secs(1))
    }

    /// Playout smoothing and concealment posture for inbound media.
    pub(crate) const fn playout_policy(&self) -> Option<crate::PlayoutConfig> {
        self.config.playout
    }

    async fn schedule_setup_teardown_timeout_if_current(
        &self,
        session_id: &SessionId,
        kind: SetupTeardownWatchdogKind,
    ) {
        let timeout = Duration::from_secs(self.config.setup_teardown_timeout_secs);
        if timeout.is_zero() {
            return;
        }

        let Ok((call_state, handle, entered_state_at)) = self
            .helpers
            .state_machine
            .store
            .with_session(session_id, |session| {
                (
                    session.call_state,
                    session.lifecycle_handle.clone(),
                    session.entered_state_at,
                )
            })
        else {
            return;
        };
        if !kind.watched_states().contains(&call_state) {
            return;
        }
        let Some(handle) = handle else {
            return;
        };
        let Some(deadline) = Instant::now().checked_add(timeout) else {
            tracing::error!(
                timeout_secs = self.config.setup_teardown_timeout_secs,
                "setup teardown watchdog deadline overflow"
            );
            return;
        };

        let _ = self
            .setup_teardown_scheduler
            .schedule(deadline, handle, entered_state_at, kind);
    }

    async fn schedule_setup_teardown_timeout_exact_if_current(
        &self,
        handle: &SessionRegistryHandle,
        kind: SetupTeardownWatchdogKind,
    ) {
        let timeout = Duration::from_secs(self.config.setup_teardown_timeout_secs);
        if timeout.is_zero() {
            return;
        }

        let Ok(current) = self
            .helpers
            .state_machine
            .store
            .get_session_snapshot_exact(handle)
        else {
            return;
        };
        if !kind.watched_states().contains(&current.call_state) {
            return;
        }
        let Some(deadline) = Instant::now().checked_add(timeout) else {
            tracing::error!(
                timeout_secs = self.config.setup_teardown_timeout_secs,
                "setup teardown watchdog deadline overflow"
            );
            return;
        };

        let _ = self.setup_teardown_scheduler.schedule(
            deadline,
            handle.clone(),
            current.entered_state_at,
            kind,
        );
    }

    fn setup_teardown_deadline_is_current(&self, deadline: &SetupTeardownDeadline) -> bool {
        self.helpers
            .state_machine
            .store
            .get_session_snapshot_exact(&deadline.handle)
            .is_ok_and(|current| {
                deadline
                    .kind
                    .watched_states()
                    .contains(&current.state().call_state)
                    && current.state().entered_state_at == deadline.entered_state_at
            })
    }

    fn dispatch_setup_teardown_deadline(
        self: &Arc<Self>,
        deadline: SetupTeardownDeadline,
        fire_permit: tokio::sync::OwnedSemaphorePermit,
    ) -> bool {
        let coordinator = Arc::clone(self);
        self.setup_teardown_scheduler
            .spawn_deadline_fire(async move {
                let _fire_permit = fire_permit;
                coordinator.fire_setup_teardown_deadline(deadline).await;
            })
    }

    async fn fire_setup_teardown_deadline(&self, deadline: SetupTeardownDeadline) {
        // Revalidate after task admission. The session can complete between
        // the scheduler's cheap preflight and this cold handler starting.
        let Ok(current) = self
            .helpers
            .state_machine
            .store
            .get_session_snapshot_exact(&deadline.handle)
        else {
            crate::cleanup_diag::record_setup_teardown_watchdog_disarmed();
            return;
        };
        let current_state = current.state().call_state;
        if !deadline.kind.watched_states().contains(&current_state)
            || current.state().entered_state_at != deadline.entered_state_at
        {
            crate::cleanup_diag::record_setup_teardown_watchdog_disarmed();
            return;
        }

        #[cfg(test)]
        self.setup_teardown_scheduler
            .pause_if_requested_for_test()
            .await;

        crate::cleanup_diag::record_setup_teardown_watchdog_fired();
        let session_id = deadline.handle.session_id().clone();
        let reason = deadline.kind.reason();
        tracing::warn!(
            "setup teardown watchdog firing for session {} in state {:?}: {}",
            session_id,
            current_state,
            reason
        );

        let state_machine = Arc::clone(&self.helpers.state_machine);
        let helpers = Arc::clone(&self.helpers);
        let dialog_adapter = Arc::clone(&self.dialog_adapter);
        let media_adapter = Arc::clone(&self.media_adapter);
        let pending_exact_responses = Arc::clone(&self.pending_exact_responses);
        let publisher = self.app_event_publisher.clone();
        if let Err(err) = state_machine
            .process_event_exact(&deadline.handle, EventType::DialogTimeout)
            .await
        {
            tracing::warn!(
                "setup teardown watchdog failed for session {} in state {:?}: {}",
                session_id,
                current_state,
                err
            );
            crate::cleanup_diag::record_setup_teardown_watchdog_transition_failed();
            return;
        }

        let Ok(after) = state_machine
            .store
            .get_session_snapshot_exact(&deadline.handle)
        else {
            crate::cleanup_diag::record_setup_teardown_watchdog_transition_failed();
            return;
        };
        if !after.state().call_state.is_final() {
            crate::cleanup_diag::record_setup_teardown_watchdog_transition_failed();
            return;
        }

        let release_guard = crate::cleanup_diag::stage_guard(
            crate::cleanup_diag::CleanupStage::TerminalRelease,
            &session_id.0,
        );
        let claim_owner = match publisher.claim_exact_terminal(&deadline.handle) {
            ExactTerminalClaim::Owner(owner) => owner,
            ExactTerminalClaim::Observer(_) => {
                release_guard.finish_success();
                crate::cleanup_diag::record_setup_teardown_watchdog_release_completed();
                return;
            }
        };
        let api_event = match deadline.kind.terminal() {
            SetupTeardownTimeoutTerminal::Cancelled => crate::api::events::Event::CallCancelled {
                call_id: session_id.clone(),
            },
            SetupTeardownTimeoutTerminal::Failed => crate::api::events::Event::CallFailed {
                call_id: session_id.clone(),
                status_code: 408,
                reason: reason.to_string(),
            },
        };
        if let Err(err) = publisher.publish_terminal_best_effort_exact(&deadline.handle, api_event)
        {
            tracing::warn!(
                "setup teardown watchdog failed to publish terminal event for {}: {}",
                session_id,
                err
            );
        }
        if let Err(error) = release_exact_local_resources(
            Arc::clone(&state_machine.store),
            helpers,
            dialog_adapter,
            media_adapter,
            Some(pending_exact_responses),
            Some(self.setup_teardown_deadline_cancellation()),
            deadline.handle,
        )
        .await
        {
            tracing::debug!(%error, "setup watchdog exact release was incomplete");
            release_guard.finish_failure();
            crate::cleanup_diag::record_setup_teardown_watchdog_release_failed();
            claim_owner.finish(ExactTerminalCompletion::ReleaseFailed);
            return;
        }
        release_guard.finish_success();
        crate::cleanup_diag::record_setup_teardown_watchdog_release_completed();
        claim_owner.finish(ExactTerminalCompletion::Released);
    }

    /// Complete the retained publication/release phase for one exact local
    /// teardown lifetime.
    pub(crate) async fn finalize_local_bye_exact(
        &self,
        handle: &SessionRegistryHandle,
        reason: impl Into<String>,
    ) -> Result<()> {
        let api_event = crate::api::events::Event::CallEnded {
            call_id: handle.session_id().clone(),
            reason: reason.into(),
        };
        self.finalize_local_terminal_exact(handle, api_event).await
    }

    /// Commit an application-authored non-2xx final response and release the
    /// exact inbound call lifetime after its terminal observation is retained.
    ///
    /// `RejectCall` and `RedirectCall` both finish in `Terminated` after their
    /// wire response and lower-layer cleanup succeed. They do not have a later
    /// dialog event to drive the session event handler's ordinary terminal
    /// release path, so the API operation that authored the final response
    /// must own that release explicitly.
    pub(crate) async fn reject_incoming_exact(
        &self,
        handle: &SessionRegistryHandle,
        status: u16,
        reason: &str,
    ) -> Result<()> {
        self.helpers
            .reject_call_exact(handle, status, reason)
            .await?;
        self.finalize_local_rejection_exact(handle, status, reason)
            .await
    }

    pub(crate) async fn reject_incoming_with_extras_exact(
        &self,
        handle: &SessionRegistryHandle,
        status: u16,
        reason: &str,
        extras: Vec<rvoip_sip_core::types::TypedHeader>,
    ) -> Result<()> {
        self.helpers
            .reject_call_with_extras_exact(handle, status, reason, extras)
            .await?;
        self.finalize_local_rejection_exact(handle, status, reason)
            .await
    }

    pub(crate) async fn redirect_incoming_exact(
        &self,
        handle: &SessionRegistryHandle,
        status: u16,
        contacts: Vec<String>,
    ) -> Result<()> {
        self.helpers
            .redirect_call_exact(handle, status, contacts)
            .await?;
        self.finalize_local_rejection_exact(handle, status, "Redirected")
            .await
    }

    pub(crate) async fn redirect_incoming_with_extras_exact(
        &self,
        handle: &SessionRegistryHandle,
        status: u16,
        contacts: Vec<String>,
        extras: Vec<rvoip_sip_core::types::TypedHeader>,
    ) -> Result<()> {
        self.helpers
            .redirect_call_with_extras_exact(handle, status, contacts, extras)
            .await?;
        self.finalize_local_rejection_exact(handle, status, "Redirected")
            .await
    }

    pub(crate) async fn finalize_local_rejection_exact(
        &self,
        handle: &SessionRegistryHandle,
        status: u16,
        reason: impl Into<String>,
    ) -> Result<()> {
        let api_event = crate::api::events::Event::CallFailed {
            call_id: handle.session_id().clone(),
            status_code: status,
            reason: reason.into(),
        };
        self.finalize_local_terminal_exact(handle, api_event).await
    }

    /// Retain local-rejection finalization outside an exact lifecycle-owned
    /// operation. Quiescing waits for those operations, so awaiting release
    /// inside one would make the operation wait on itself.
    pub(crate) fn spawn_local_rejection_finalization(
        self: &Arc<Self>,
        handle: SessionRegistryHandle,
        status: u16,
        reason: String,
    ) -> bool {
        let coordinator = Arc::clone(self);
        self.setup_teardown_scheduler
            .spawn_lifecycle_task(async move {
                if let Err(error) = coordinator
                    .finalize_local_rejection_exact(&handle, status, reason)
                    .await
                {
                    tracing::debug!(
                        session_id = %handle.session_id(),
                        %error,
                        "exact incoming-call rejection did not release local ownership"
                    );
                }
            })
    }

    async fn finalize_local_terminal_exact(
        &self,
        handle: &SessionRegistryHandle,
        api_event: crate::api::events::Event,
    ) -> Result<()> {
        let session_id = handle.session_id();
        let release_timeout = self.dialog_adapter.non_invite_transaction_timeout();

        let claim_owner = match self.app_event_publisher.claim_exact_terminal(handle) {
            ExactTerminalClaim::Owner(owner) => {
                tracing::debug!(session = %session_id, "local BYE finalizer owns exact terminal release");
                owner
            }
            ExactTerminalClaim::Observer(observer) => {
                tracing::debug!(session = %session_id, "local BYE finalizer is joining exact terminal release");
                match tokio::time::timeout(release_timeout, observer.wait()).await {
                    Ok(ExactTerminalCompletion::Released) => return Ok(()),
                    Ok(completion) => {
                        tracing::warn!(
                            session = %session_id,
                            ?completion,
                            "local BYE terminal owner did not release exact resources; taking over cleanup"
                        );
                    }
                    Err(_) => {
                        tracing::warn!(
                            session = %session_id,
                            timeout_ms = release_timeout.as_millis(),
                            "local BYE terminal owner exceeded its deadline; taking over exact cleanup"
                        );
                    }
                }
                let release_guard = crate::cleanup_diag::stage_guard(
                    crate::cleanup_diag::CleanupStage::TerminalRelease,
                    &session_id.0,
                );
                let release = release_exact_local_resources_with_retry(
                    Arc::clone(&self.helpers.state_machine.store),
                    Arc::clone(&self.helpers),
                    Arc::clone(&self.dialog_adapter),
                    Arc::clone(&self.media_adapter),
                    Some(Arc::clone(&self.pending_exact_responses)),
                    Some(self.setup_teardown_deadline_cancellation()),
                    handle.clone(),
                )
                .await;
                match release {
                    Ok(()) => release_guard.finish_success(),
                    Err(_) => release_guard.finish_failure(),
                }
                return release;
            }
        };

        let release_guard = crate::cleanup_diag::stage_guard(
            crate::cleanup_diag::CleanupStage::TerminalRelease,
            &session_id.0,
        );

        if let Err(err) = self
            .app_event_publisher
            .publish_terminal_best_effort_exact(handle, api_event)
        {
            tracing::warn!(
                error_class = "app-event-publication",
                "Local BYE terminal event publication failed after lifecycle admission: {}",
                err
            );
        }
        if let Err(error) = release_exact_local_resources_with_retry(
            Arc::clone(&self.helpers.state_machine.store),
            Arc::clone(&self.helpers),
            Arc::clone(&self.dialog_adapter),
            Arc::clone(&self.media_adapter),
            Some(Arc::clone(&self.pending_exact_responses)),
            Some(self.setup_teardown_deadline_cancellation()),
            handle.clone(),
        )
        .await
        {
            release_guard.finish_failure();
            claim_owner.finish(ExactTerminalCompletion::ReleaseFailed);
            return Err(error);
        }
        release_guard.finish_success();
        claim_owner.finish(ExactTerminalCompletion::Released);
        Ok(())
    }

    /// Await the exact peer response before acknowledging local BYE teardown.
    /// A 2xx is confirmed receipt and an exact 481 is graceful
    /// already-terminated completion under RFC 3261 §15.1.1. Local resources
    /// are reclaimed on every outcome, but any other timeout or non-2xx
    /// remains visible to the caller as wire failure.
    pub(crate) async fn finalize_confirmed_local_bye_exact(
        &self,
        handle: &SessionRegistryHandle,
        reason: impl Into<String>,
    ) -> Result<()> {
        use crate::adapters::dialog_adapter::{
            outgoing_bye_cleanup_interrupted_error, OutgoingByeWait,
        };
        let reason = reason.into();
        let confirmation = match self
            .dialog_adapter
            .wait_for_outgoing_bye_outcome_exact(handle)
            .await
        {
            Ok(OutgoingByeWait::Confirmed) => Ok(()),
            // The lifetime's terminal release removed this BYE's receipt
            // before its final response was recorded. That release publishes
            // its terminal fact first, and this hangup has not recorded one
            // yet, so a normal end here was committed by another path: the
            // peer's own BYE crossing ours (the simultaneous-BYE race of RFC
            // 3261 §15.1.1). The call ended as the hangup asked; only the
            // confirmation of the redundant BYE was lost. Any other terminal,
            // or none, keeps the interrupted confirmation as a failure.
            Ok(OutgoingByeWait::CleanupInterrupted) => {
                let peer_ended =
                    self.lifecycle_snapshot_exact(handle)
                        .await
                        .is_ok_and(|snapshot| {
                            matches!(
                                snapshot.terminal,
                                Some(crate::api::lifecycle::CallTerminalInfo::Ended { .. })
                            )
                        });
                if peer_ended {
                    Ok(())
                } else {
                    Err(outgoing_bye_cleanup_interrupted_error())
                }
            }
            Err(error) => Err(error),
        };
        let lifecycle_commit =
            commit_local_bye_lifecycle_exact(Arc::clone(&self.helpers.state_machine), handle).await;
        let finalization = match lifecycle_commit {
            Ok(LocalByeLifecycleCommit::Ended | LocalByeLifecycleCommit::AlreadyReleased) => {
                self.finalize_local_bye_exact(handle, reason).await
            }
            Ok(LocalByeLifecycleCommit::Cancelled) => {
                self.finalize_local_terminal_exact(
                    handle,
                    crate::api::events::Event::CallCancelled {
                        call_id: handle.session_id().clone(),
                    },
                )
                .await
            }
            Err(lifecycle_error) => {
                if let Err(cleanup_error) = self.finalize_local_bye_exact(handle, reason).await {
                    tracing::debug!(
                        %cleanup_error,
                        "local SIP cleanup was incomplete after BYE lifecycle failure"
                    );
                }
                Err(lifecycle_error)
            }
        };
        match confirmation {
            Ok(()) => finalization,
            Err(error) => {
                if let Err(cleanup_error) = finalization {
                    tracing::debug!(
                        %cleanup_error,
                        "local SIP cleanup was incomplete after BYE confirmation failure"
                    );
                }
                Err(error)
            }
        }
    }

    /// Dispatch a builder-owned established BYE and join the exact wire
    /// confirmation even when a synchronous response wins the state-store
    /// bookkeeping race. The wait owner makes cancellation between dispatch
    /// and confirmation reclaim the retained receipt synchronously.
    pub(crate) async fn dispatch_confirmed_outbound_bye(
        &self,
        session_id: &SessionId,
        slot: crate::state_machine::executor::PendingOptionsSlot,
    ) -> Result<()> {
        let handle = self
            .helpers
            .state_machine
            .store
            .lifecycle_handle(session_id)
            .ok_or_else(|| SessionError::SessionNotFound(session_id.to_string()))?;
        self.dispatch_confirmed_outbound_bye_exact(&handle, slot)
            .await
    }

    pub(crate) async fn dispatch_confirmed_outbound_bye_exact(
        &self,
        handle: &SessionRegistryHandle,
        slot: crate::state_machine::executor::PendingOptionsSlot,
    ) -> Result<()> {
        // The state-machine task retains this same logical wait owner until
        // it has either stopped before claim or completed the claimed
        // wire-to-receipt handoff. If the public builder is cancelled after
        // claim, its alias disappears but the detached task's alias prevents
        // the last-owner cleanup from running just before a late receipt is
        // published.
        let bye_wait_owner = Arc::new(self.dialog_adapter.begin_outgoing_bye_wait_exact(handle)?);
        let generation_before_dispatch = self
            .dialog_adapter
            .outgoing_bye_generation_exact(handle)
            .unwrap_or(0);
        let dispatch = self
            .dispatch_outbound_with_options_and_input_exact(
                handle,
                EventType::SendOutboundBye,
                slot,
                None,
                Some(Arc::clone(&bye_wait_owner)),
            )
            .await
            .map(|_| ());
        let retained_new_bye = self
            .dialog_adapter
            .has_outgoing_bye_after_exact(handle, generation_before_dispatch);
        complete_established_bye_dispatch(
            dispatch,
            retained_new_bye,
            self.finalize_confirmed_local_bye_exact(handle, "Local BYE"),
        )
        .await
    }

    /// Begin authoritative local reclamation without publishing an app event.
    ///
    /// Capture forced reclamation for one already-qualified lifetime.
    ///
    /// Retained adapter cleanup must use this entry point: resolving a raw
    /// identifier after a timeout could otherwise select a replacement
    /// lifetime admitted while the old cleanup was delayed.
    /// Release one ended lifetime's session-store slot directly, for a
    /// retained reclaim whose forced cleanup exceeded its bound. Counted and
    /// rate-limited by [`force_release_exact_session_slot`].
    pub(crate) async fn force_release_session_slot_exact(
        &self,
        handle: &SessionRegistryHandle,
        reason: &'static str,
    ) -> Result<()> {
        let deadlines = self.setup_teardown_deadline_cancellation();
        force_release_exact_session_slot(
            &self.helpers.state_machine.store,
            Some(self.pending_exact_responses.as_ref()),
            Some(&deadlines),
            handle,
            reason,
        )
        .await
    }

    pub(crate) async fn begin_force_reclaim_local_session_exact(
        &self,
        handle: &SessionRegistryHandle,
    ) -> ForcedLocalSessionCleanup {
        let release_guard = crate::cleanup_diag::stage_guard(
            crate::cleanup_diag::CleanupStage::TerminalRelease,
            &handle.session_id().0,
        );

        let session_store = Arc::clone(&self.helpers.state_machine.store);
        release_guard.finish_success();
        ForcedLocalSessionCleanup {
            handle: Some(handle.clone()),
            helpers: Arc::clone(&self.helpers),
            dialog_adapter: Arc::clone(&self.dialog_adapter),
            media_adapter: Arc::clone(&self.media_adapter),
            pending_exact_responses: Arc::clone(&self.pending_exact_responses),
            setup_teardown_deadlines: self.setup_teardown_deadline_cancellation(),
            session_store,
        }
    }

    /// Bridge the RTP streams of two active sessions at the media layer.
    ///
    /// Transparent packet-level relay: inbound RTP from session A is
    /// forwarded as outbound RTP on session B and vice versa, without
    /// transcoding. Intended for b2bua-style consumers that need to connect
    /// two SIP legs without shuffling AudioFrames through app code.
    ///
    /// # Preconditions
    ///
    /// - Both sessions must exist and be in `CallState::Active` (i.e. have
    ///   a negotiated remote RTP address).
    /// - Both sessions must have negotiated the same codec payload type.
    ///   Codec mismatch returns [`BridgeError::CodecMismatch`].
    /// - Neither session may already be bridged.
    ///
    /// Dropping the returned [`BridgeHandle`] tears the bridge down. DTMF
    /// (RFC 2833) rides the RTP stream and is forwarded transparently;
    /// RTCP is not bridged — each leg keeps generating its own reports.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, a: rvoip_sip::SessionId, b: rvoip_sip::SessionId) -> Result<(), rvoip_sip::BridgeError> {
    /// let bridge = coordinator.bridge(&a, &b).await?;
    /// // Keep `bridge` alive for as long as the RTP relay should run.
    /// drop(bridge);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn bridge(
        &self,
        session_a: &SessionId,
        session_b: &SessionId,
    ) -> std::result::Result<BridgeHandle, BridgeError> {
        self.bridge_with_mode(session_a, session_b, BridgeMode::Relay)
            .await
    }

    /// Bridge two calls, choosing relay vs per-direction transcoding.
    ///
    /// [`BridgeMode::Relay`] is the historical [`Self::bridge`] behaviour and
    /// requires both legs to share an interchangeable payload type.
    /// [`BridgeMode::Transcode`] decodes and re-encodes per direction with each
    /// leg's SIP-negotiated codec, so calls whose legs negotiated different
    /// codecs still exchange audio. Both codecs must be compiled into the
    /// media layer (feature-gated codecs such as Opus need their feature).
    pub async fn bridge_with_mode(
        &self,
        session_a: &SessionId,
        session_b: &SessionId,
        mode: BridgeMode,
    ) -> std::result::Result<BridgeHandle, BridgeError> {
        self.media_adapter
            .bridge_rtp_sessions_with_mode(session_a, session_b, mode)
            .await
    }

    /// Ask the peer of `session` to change the codec mode it transmits.
    ///
    /// AMR only for now: this emits a Codec Mode Request (RFC 4867 §3.4.1) on
    /// the next outgoing payload, asking the peer to switch to `mode_index`.
    /// The peer may decline. Returns `Ok(false)` when the session has no
    /// active media; other codecs accept the call and no-op.
    ///
    /// Confirm the peer honoured it with [`peer_codec_mode`](Self::peer_codec_mode).
    pub async fn request_peer_codec_mode(
        &self,
        session: &SessionId,
        mode_index: u8,
    ) -> std::result::Result<bool, SessionError> {
        self.media_adapter
            .request_peer_codec_mode(session, mode_index)
            .await
    }

    /// Current media quality for one call, or `None` when the call has no
    /// active media session (unknown or ended call, signaling-only media).
    ///
    /// Local values (packet counters, loss, jitter, MOS estimate) are
    /// available as soon as RTP flows. Peer-reported values (`rtt_ms`,
    /// `remote_*`) appear once the peer's first RTCP report about our stream
    /// arrives, and stay `None` for calls without RTCP — see
    /// [`MediaQualityStats`](crate::MediaQualityStats) for units and when
    /// each field is present. Needs no configuration; for periodic
    /// [`Event::MediaQualityChanged`](crate::Event::MediaQualityChanged)
    /// events set [`Config::media_quality_interval`].
    ///
    /// ```rust,no_run
    /// # async fn example(
    /// #     coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>,
    /// #     call: rvoip_sip::SessionId,
    /// # ) {
    /// if let Some(quality) = coordinator.media_quality(&call).await {
    ///     println!(
    ///         "rx loss {:.1}% jitter {:.1} ms, peer sees loss {:?}% rtt {:?} ms",
    ///         quality.packet_loss_percent,
    ///         quality.jitter_ms,
    ///         quality.remote_packet_loss_percent,
    ///         quality.rtt_ms,
    ///     );
    /// }
    /// # }
    /// ```
    pub async fn media_quality(
        &self,
        session: &SessionId,
    ) -> Option<crate::api::events::MediaQualityStats> {
        self.media_adapter.media_quality(session).await
    }

    pub(crate) async fn media_quality_exact(
        &self,
        handle: &SessionRegistryHandle,
    ) -> Option<crate::api::events::MediaQualityStats> {
        self.media_adapter.media_quality_exact(handle).await
    }

    /// The codec mode of the last speech frame decoded from `session`'s peer,
    /// or `None` when there is no media or the codec tracks no mode. For AMR
    /// this is how a caller sees whether a
    /// [`request_peer_codec_mode`](Self::request_peer_codec_mode) took effect.
    pub async fn peer_codec_mode(&self, session: &SessionId) -> Option<u8> {
        self.media_adapter.peer_codec_mode(session).await
    }

    pub(crate) async fn generate_reinvite_sdp_for_codecs_exact(
        &self,
        handle: &SessionRegistryHandle,
        offered_codecs: &[u8],
    ) -> Result<String> {
        self.media_adapter
            .generate_local_sdp_offer_for_codecs_exact(
                handle,
                crate::types::MediaDirection::SendRecv,
                offered_codecs,
            )
            .await
    }

    /// Send a reliable 183 Session Progress with early-media SDP (RFC 3262).
    ///
    /// - `sdp: Some(body)` sends the supplied SDP verbatim.
    /// - `sdp: None` generates an answer from the stored remote offer via
    ///   `MediaAdapter::negotiate_sdp_as_uas` (same path as `accept_call`).
    ///
    /// Fails fast with `UnreliableProvisionalsNotSupported` when the peer
    /// did not advertise `Supported: 100rel` on the INVITE. Transitions the
    /// session to `CallState::EarlyMedia`. Valid from `Ringing` and
    /// `EarlyMedia` (re-emission updates the SDP and bumps `RSeq`).
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, incoming: rvoip_sip::SessionId) -> rvoip_sip::Result<()> {
    /// coordinator.send_early_media(&incoming, None).await?;
    /// coordinator.accept_call(&incoming).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn send_early_media(
        &self,
        session_id: &SessionId,
        sdp: Option<String>,
    ) -> Result<()> {
        if !self.dialog_adapter.peer_supports_100rel(session_id).await? {
            return Err(SessionError::UnreliableProvisionalsNotSupported);
        }
        self.helpers.send_early_media(session_id, sdp).await
    }

    /// Swap the audio source on the running transmitter for a session.
    ///
    /// Typical use: after [`send_early_media`][Self::send_early_media] has
    /// put the session into `EarlyMedia` (which starts a pass-through
    /// transmitter by default), call this to replace silence with a
    /// ringback tone, a "please hold" WAV, or any other
    /// [`AudioSource`] variant.
    ///
    /// On transition to `Active` (after `accept_call`), the state machine
    /// automatically swaps the transmitter back to `AudioSource::PassThrough`
    /// so bidirectional audio flows without further action from the app.
    /// Apps that want a *different* source after answer (e.g., continued
    /// announcement playback over an active call) should call this method
    /// again *after* the `CallEstablished` event fires.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, call_id: rvoip_sip::SessionId) -> rvoip_sip::Result<()> {
    /// use rvoip_sip::AudioSource;
    ///
    /// coordinator.set_audio_source(
    ///     &call_id,
    ///     AudioSource::Tone { frequency: 440.0, amplitude: 0.4 },
    /// ).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn set_audio_source(
        &self,
        session_id: &SessionId,
        source: AudioSource,
    ) -> Result<()> {
        self.media_adapter
            .set_audio_source(session_id, source)
            .await
    }

    /// Put a call on hold.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, call_id: rvoip_sip::SessionId) -> rvoip_sip::Result<()> {
    /// coordinator.hold(&call_id).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn hold(&self, session_id: &SessionId) -> Result<()> {
        self.helpers
            .state_machine
            .process_event(session_id, EventType::HoldCall)
            .await?;
        Ok(())
    }

    pub(crate) async fn hold_exact(&self, handle: &SessionRegistryHandle) -> Result<()> {
        self.helpers
            .state_machine
            .process_event_exact(handle, EventType::HoldCall)
            .await?;
        Ok(())
    }

    /// Resume a call from hold.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, call_id: rvoip_sip::SessionId) -> rvoip_sip::Result<()> {
    /// coordinator.resume(&call_id).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn resume(&self, session_id: &SessionId) -> Result<()> {
        self.helpers
            .state_machine
            .process_event(session_id, EventType::ResumeCall)
            .await?;
        Ok(())
    }

    pub(crate) async fn resume_exact(&self, handle: &SessionRegistryHandle) -> Result<()> {
        self.helpers
            .state_machine
            .process_event_exact(handle, EventType::ResumeCall)
            .await?;
        Ok(())
    }

    // ===== Conference Operations =====

    /// Create a conference from an active call.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, host: rvoip_sip::SessionId) -> rvoip_sip::Result<()> {
    /// coordinator.create_conference(&host, "support-bridge").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn create_conference(&self, session_id: &SessionId, name: &str) -> Result<()> {
        self.helpers.create_conference(session_id, name).await
    }

    /// Add a participant to a conference hosted by another active session.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, host: rvoip_sip::SessionId, participant: rvoip_sip::SessionId) -> rvoip_sip::Result<()> {
    /// coordinator.add_to_conference(&host, &participant).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn add_to_conference(
        &self,
        host_session_id: &SessionId,
        participant_session_id: &SessionId,
    ) -> Result<()> {
        self.helpers
            .add_to_conference(host_session_id, participant_session_id)
            .await
    }

    /// Join an existing conference by conference id.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, call_id: rvoip_sip::SessionId) -> rvoip_sip::Result<()> {
    /// coordinator.join_conference(&call_id, "support-bridge").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn join_conference(&self, session_id: &SessionId, conference_id: &str) -> Result<()> {
        self.helpers
            .state_machine
            .process_event(
                session_id,
                EventType::JoinConference {
                    conference_id: conference_id.to_string(),
                },
            )
            .await?;
        Ok(())
    }

    // ===== Event System Integration =====
    // Callback registry removed - using event-driven approach via SimplePeer

    /// Materialize a [`SessionHandle`](crate::api::handle::SessionHandle)
    /// for an existing call_id.
    ///
    /// Returns a handle for invoking control APIs (hangup, hold, resume,
    /// DTMF, …) on a session created via the canonical builder chain
    /// (`coord.invite(...).send()` returns a [`CallId`](crate::api::handle::CallId);
    /// pair it with this helper to get the rich `SessionHandle` for
    /// in-call control).
    pub fn session(
        self: &Arc<Self>,
        call_id: &crate::api::handle::CallId,
    ) -> crate::api::handle::SessionHandle {
        crate::api::handle::SessionHandle::new(call_id.clone(), self.clone())
    }

    /// Terminate the current session tracked by the session store.
    ///
    /// This is an advanced compatibility helper for single-session flows. New
    /// code should usually hold the specific [`SessionId`] and call
    /// [`hangup`](Self::hangup).
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>) -> rvoip_sip::Result<()> {
    /// coordinator.terminate_current_session().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn terminate_current_session(&self) -> Result<()> {
        // Get the current session ID
        if let Some(session_id) = self
            .helpers
            .state_machine
            .store
            .get_current_session_id()
            .await
        {
            self.hangup(&session_id).await
        } else {
            Ok(()) // No session to terminate
        }
    }

    /// Accept a pending inbound REFER request and send RFC 3515 acceptance
    /// responses/NOTIFYs through the state machine.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, call_id: rvoip_sip::SessionId) -> rvoip_sip::Result<()> {
    /// // Call this after receiving Event::ReferReceived for `call_id`.
    /// coordinator.accept_refer(&call_id).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn accept_refer(&self, session_id: &SessionId) -> Result<()> {
        let handle = self
            .helpers
            .state_machine
            .store
            .lifecycle_handle(session_id)
            .ok_or_else(|| SessionError::SessionNotFound(session_id.to_string()))?;
        self.accept_refer_exact(&handle).await
    }

    pub(crate) async fn accept_refer_exact(&self, handle: &SessionRegistryHandle) -> Result<()> {
        let session_id = handle.session_id();
        let (refer_to, transaction_id) = self
            .helpers
            .state_machine
            .store
            .get_session_snapshot_exact(handle)
            .map(|session| {
                let refer_to = session.transfer_target.clone().ok_or_else(|| {
                    SessionError::Other(format!(
                        "No pending REFER target for session {}",
                        session_id
                    ))
                })?;
                let transaction_id = session.refer_transaction_id.clone().ok_or_else(|| {
                    SessionError::Other(format!(
                        "No pending REFER transaction for session {}",
                        session_id
                    ))
                })?;
                Ok::<_, SessionError>((refer_to, transaction_id))
            })??;

        self.helpers
            .state_machine
            .process_event_exact(
                handle,
                EventType::TransferRequested {
                    refer_to,
                    transfer_type: "blind".to_string(),
                    transaction_id: transaction_id.clone(),
                },
            )
            .await?;

        Ok(())
    }

    /// Reject a pending inbound REFER request with a final response.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, call_id: rvoip_sip::SessionId) -> rvoip_sip::Result<()> {
    /// coordinator.reject_refer(&call_id, 603, "Decline").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn reject_refer(
        &self,
        session_id: &SessionId,
        status_code: u16,
        reason: &str,
    ) -> Result<()> {
        let _reason_present = !reason.is_empty();
        self.helpers
            .state_machine
            .reject_refer(session_id, status_code)
            .await
            .map_err(|error| {
                if let Ok(typed) = error.downcast::<SessionError>() {
                    *typed
                } else {
                    SessionError::InternalError(
                        "failed to reject pending REFER transaction".to_string(),
                    )
                }
            })
    }

    pub(crate) async fn reject_refer_exact(
        &self,
        handle: &SessionRegistryHandle,
        status_code: u16,
        reason: &str,
    ) -> Result<()> {
        let _reason_present = !reason.is_empty();
        self.helpers
            .state_machine
            .reject_refer_exact(handle, status_code)
            .await
            .map_err(|error| {
                if let Ok(typed) = error.downcast::<SessionError>() {
                    *typed
                } else {
                    SessionError::InternalError(
                        "failed to reject pending REFER transaction".to_string(),
                    )
                }
            })
    }

    /// Send a REFER progress NOTIFY with a SIP status code and reason.
    ///
    /// This is the low-level helper for custom REFER orchestration. Transfer
    /// legs created with [`make_transfer_leg`](Self::make_transfer_leg)
    /// emit ordinary REFER progress automatically.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, call_id: rvoip_sip::SessionId) -> rvoip_sip::Result<()> {
    /// coordinator.send_refer_notify(&call_id, 180, "Ringing").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn send_refer_notify(
        &self,
        session_id: &SessionId,
        status_code: u16,
        reason: &str,
    ) -> Result<()> {
        self.dialog_adapter
            .send_refer_notify(session_id, status_code, reason)
            .await
    }

    /// Fetch the SIP-level identity (`Call-ID`, local/remote tags) of a
    /// session's dialog. Returns `None` if the dialog isn't established
    /// yet or has already been cleaned up.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, call_id: rvoip_sip::SessionId) -> rvoip_sip::Result<()> {
    /// if let Some(identity) = coordinator.dialog_identity(&call_id).await? {
    ///     if let Some(replaces) = identity.to_replaces_value() {
    ///         println!("Replaces value: {replaces}");
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn dialog_identity(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<crate::api::types::DialogIdentity>> {
        self.dialog_adapter.dialog_identity(session_id).await
    }

    pub(crate) async fn dialog_identity_exact(
        &self,
        handle: &SessionRegistryHandle,
    ) -> Result<Option<crate::api::types::DialogIdentity>> {
        self.dialog_adapter.dialog_identity_exact(handle).await
    }

    // ===== DTMF Operations =====

    /// Send a single RFC 4733 DTMF digit over the active media session
    /// at a 100 ms default duration (suitable for interactive softphone
    /// use).
    ///
    /// Goes directly through [`MediaAdapter::send_dtmf_rfc4733`] rather
    /// than the state machine: DTMF is an in-call side-effect, not a
    /// state transition, and the state table does not (intentionally)
    /// enumerate a SendDTMF transition. The media adapter resolves
    /// `session_id → dialog_id`, encodes the RFC 4733 telephone-event
    /// payload, and transmits with PT 101 over the existing RTP
    /// session.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, call_id: rvoip_sip::SessionId) -> rvoip_sip::Result<()> {
    /// coordinator.send_dtmf(&call_id, '5').await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn send_dtmf(&self, session_id: &SessionId, digit: char) -> Result<()> {
        self.media_adapter
            .send_dtmf_rfc4733(session_id, digit, 100)
            .await
    }

    pub(crate) async fn send_dtmf_exact(
        &self,
        handle: &SessionRegistryHandle,
        digit: char,
    ) -> Result<()> {
        self.media_adapter
            .send_dtmf_rfc4733_exact(handle, digit, 100)
            .await
    }

    /// Send a bounded RFC 4733 sequence with caller-selected tone duration
    /// and quiet time between digits.
    ///
    /// The complete sequence is validated before any RTP is emitted. This is
    /// the transport-specific primitive used by the generic connection
    /// adapter; single-digit callers may continue using [`Self::send_dtmf`].
    pub async fn send_dtmf_sequence(
        &self,
        session_id: &SessionId,
        digits: &str,
        duration_ms: u32,
        inter_digit_ms: u32,
    ) -> Result<()> {
        self.media_adapter
            .send_dtmf_sequence_rfc4733(session_id, digits, duration_ms, inter_digit_ms)
            .await
    }

    // ===== Recording Operations =====

    /// Start recording a call.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, call_id: rvoip_sip::SessionId) -> rvoip_sip::Result<()> {
    /// coordinator.start_recording(&call_id).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn start_recording(&self, session_id: &SessionId) -> Result<()> {
        self.helpers
            .state_machine
            .process_event(session_id, EventType::StartRecording)
            .await?;
        Ok(())
    }

    /// Stop recording a call.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, call_id: rvoip_sip::SessionId) -> rvoip_sip::Result<()> {
    /// coordinator.stop_recording(&call_id).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn stop_recording(&self, session_id: &SessionId) -> Result<()> {
        self.helpers
            .state_machine
            .process_event(session_id, EventType::StopRecording)
            .await?;
        Ok(())
    }

    // ===== Query Operations =====

    /// Get detailed session information.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, call_id: rvoip_sip::SessionId) -> rvoip_sip::Result<()> {
    /// let info = coordinator.get_session_info(&call_id).await?;
    /// println!("session state: {:?}", info.state);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn get_session_info(&self, session_id: &SessionId) -> Result<SessionInfo> {
        self.helpers.get_session_info(session_id).await
    }

    pub(crate) async fn get_session_info_exact(
        &self,
        handle: &SessionRegistryHandle,
    ) -> Result<SessionInfo> {
        self.helpers.get_session_info_exact(handle).await
    }

    /// List all active sessions.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>) {
    /// let sessions = coordinator.list_sessions().await;
    /// println!("active sessions: {}", sessions.len());
    /// # }
    /// ```
    pub async fn list_sessions(&self) -> Vec<SessionInfo> {
        self.helpers.list_sessions().await
    }

    /// Get the current state of a session.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, call_id: rvoip_sip::SessionId) -> rvoip_sip::Result<()> {
    /// let state = coordinator.get_state(&call_id).await?;
    /// println!("call state: {state:?}");
    /// # Ok(())
    /// # }
    /// ```
    pub async fn get_state(&self, session_id: &SessionId) -> Result<CallState> {
        self.helpers.get_state(session_id).await
    }

    /// Test-only: pause every outbound BYE between reaching the wire and the
    /// retention of its transaction, so a loopback peer's final response
    /// deterministically arrives first. `Duration::ZERO` turns it off.
    /// Exists only with the `test-hooks` feature.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn delay_outgoing_bye_retention_for_testing(&self, delay: std::time::Duration) {
        self.dialog_adapter
            .delay_outgoing_bye_retention_for_testing(delay);
    }

    /// Committed call-state changes of one exact session lifetime.
    pub(crate) fn subscribe_call_state_exact(
        &self,
        handle: &SessionRegistryHandle,
    ) -> Option<tokio::sync::watch::Receiver<Option<CallState>>> {
        self.helpers
            .state_machine
            .store
            .subscribe_call_state_exact(handle)
    }

    /// The current exact lifetime of `session_id` and its committed
    /// media-readiness changes.
    pub(crate) fn subscribe_media_readiness(
        &self,
        session_id: &SessionId,
    ) -> Option<(
        SessionRegistryHandle,
        tokio::sync::watch::Receiver<Option<crate::session_store::state::MediaReadinessSignal>>,
    )> {
        let store = &self.helpers.state_machine.store;
        let handle = store.lifecycle_handle(session_id)?;
        let updates = store.subscribe_media_readiness_exact(&handle)?;
        Some((handle, updates))
    }

    pub(crate) async fn get_state_exact(
        &self,
        handle: &SessionRegistryHandle,
    ) -> Result<CallState> {
        self.helpers.get_state_exact(handle).await
    }

    /// Check whether a session is in a conference.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, call_id: rvoip_sip::SessionId) -> rvoip_sip::Result<()> {
    /// if coordinator.is_in_conference(&call_id).await? {
    ///     println!("call is in a conference");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn is_in_conference(&self, session_id: &SessionId) -> Result<bool> {
        self.helpers.is_in_conference(session_id).await
    }

    // ===== Audio Operations =====

    /// Subscribe to decoded audio frames for a session.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, call_id: rvoip_sip::SessionId) -> rvoip_sip::Result<()> {
    /// let mut audio = coordinator.subscribe_to_audio(&call_id).await?;
    /// tokio::spawn(async move {
    ///     while let Some(frame) = audio.receiver.recv().await {
    ///         println!("received {} samples", frame.samples.len());
    ///     }
    /// });
    /// # Ok(())
    /// # }
    /// ```
    pub async fn subscribe_to_audio(
        &self,
        session_id: &SessionId,
    ) -> Result<crate::types::AudioFrameSubscriber> {
        self.media_adapter
            .subscribe_to_audio_frames(session_id)
            .await
    }

    /// The current exact lifecycle handle of `session_id`.
    pub(crate) fn media_lifecycle_handle(
        &self,
        session_id: &SessionId,
    ) -> Option<SessionRegistryHandle> {
        self.media_adapter.lifecycle_handle(session_id)
    }

    /// The runtime of the lane that owns `session_id`'s RTP socket (media
    /// executor v2), if its transport has one.
    pub(crate) fn media_runtime_handle(
        &self,
        session_id: &SessionId,
    ) -> Option<tokio::runtime::Handle> {
        self.media_adapter.media_runtime_handle(session_id)
    }

    /// The cached encoded G.711 TX path of `session_id`'s current media
    /// lifetime (media executor v2; see `MediaAdapter::resolve_exact_g711_tx`).
    pub(crate) fn resolve_current_g711_tx(
        &self,
        session_id: &SessionId,
        format: rvoip_media_core::relay::controller::EncodedG711Format,
        payload_type: u8,
    ) -> Option<crate::adapters::media_adapter::ExactG711Tx> {
        self.media_adapter
            .resolve_current_g711_tx(session_id, format, payload_type)
    }

    /// The cached encoded G.711 TX path of one exact media lifetime.
    pub(crate) fn resolve_exact_g711_tx(
        &self,
        handle: &SessionRegistryHandle,
        format: rvoip_media_core::relay::controller::EncodedG711Format,
        payload_type: u8,
    ) -> Option<crate::adapters::media_adapter::ExactG711Tx> {
        self.media_adapter
            .resolve_exact_g711_tx(handle, format, payload_type)
    }

    /// Fuse the reader of `session_id`'s decoded-audio channel onto the RTP
    /// socket owner (media executor v2; see
    /// `MediaAdapter::install_inline_audio_consumer`).
    pub(crate) fn install_inline_audio_consumer(
        &self,
        session_id: &SessionId,
        consumer: Box<dyn rvoip_media_core::relay::controller::InlineAudioConsumer>,
        backlog: &mut dyn FnMut() -> Option<AudioFrame>,
    ) -> std::result::Result<
        rvoip_media_core::relay::controller::InlineAudioConsumerGuard,
        Box<dyn rvoip_media_core::relay::controller::InlineAudioConsumer>,
    > {
        self.media_adapter
            .install_inline_audio_consumer(session_id, consumer, backlog)
    }

    pub(crate) async fn subscribe_to_audio_exact(
        &self,
        handle: &SessionRegistryHandle,
    ) -> Result<crate::types::AudioFrameSubscriber> {
        self.media_adapter
            .subscribe_to_audio_frames_exact(handle)
            .await
    }

    /// Send an encoded/decoded audio frame to a session's media path.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, call_id: rvoip_sip::SessionId) -> rvoip_sip::Result<()> {
    /// let frame = rvoip_media_core::types::AudioFrame::new(vec![0i16; 160], 8000, 1, 0);
    /// coordinator.send_audio(&call_id, frame).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn send_audio(&self, session_id: &SessionId, frame: AudioFrame) -> Result<()> {
        self.media_adapter.send_audio_frame(session_id, frame).await
    }

    pub(crate) async fn send_audio_exact(
        &self,
        handle: &SessionRegistryHandle,
        frame: AudioFrame,
    ) -> Result<()> {
        self.media_adapter
            .send_audio_frame_exact(handle, frame)
            .await
    }

    pub(crate) async fn set_audio_source_exact(
        &self,
        handle: &SessionRegistryHandle,
        source: AudioSource,
    ) -> Result<()> {
        self.media_adapter
            .set_audio_source_exact(handle, source)
            .await
    }

    /// The SIP-negotiated media format recorded on one session, or `None`
    /// until SDP negotiation has produced a codec and payload type.
    fn negotiated_media_from_session(
        session: &crate::session_store::state::SessionState,
    ) -> Option<crate::api::lifecycle::NegotiatedMedia> {
        let config = session.negotiated_config.as_ref()?;
        let payload_type = session.negotiated_payload_type()?;
        Some(crate::api::lifecycle::NegotiatedMedia {
            codec: config.codec.clone(),
            payload_type,
            clock_rate: config.sample_rate,
            channels: config.channels,
            fmtp: config.fmtp.clone(),
        })
    }

    /// Resolve the exact SDP-negotiated media format for one exact live
    /// session lifetime.
    ///
    /// This is crate-private because transport-neutral callers consume the
    /// resulting [`crate::media_stream::SipMediaStream`] codec descriptor.
    pub(crate) async fn negotiated_media_config_exact(
        &self,
        handle: &SessionRegistryHandle,
    ) -> Result<Option<(crate::session_store::state::NegotiatedConfig, u8)>> {
        self.helpers.negotiated_media_config_exact(handle).await
    }

    /// The SIP-negotiated media format for one call, or `None` until SDP
    /// negotiation has committed.
    ///
    /// This is the codec/rate/channel shape the answer actually selected, read
    /// from the session store — the same value the media layer encodes with.
    /// Re-INVITE renegotiation replaces it.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, call: rvoip_sip::SessionId) -> rvoip_sip::Result<()> {
    /// if let Some(media) = coordinator.negotiated_media(&call).await? {
    ///     println!("{} at {} Hz, {} ch (PT {})", media.codec, media.clock_rate, media.channels, media.payload_type);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn negotiated_media(
        &self,
        session: &SessionId,
    ) -> Result<Option<crate::api::lifecycle::NegotiatedMedia>> {
        Ok(self
            .helpers
            .state_machine
            .store
            .with_session(session, Self::negotiated_media_from_session)?)
    }

    /// Exact number of range-backed RTP/RTCP ports currently leased by SIP
    /// media sessions owned by this coordinator.
    pub async fn allocated_media_port_count(&self) -> usize {
        self.media_adapter.allocated_port_count().await
    }

    pub(crate) fn subscribe_renegotiation_completions(
        &self,
    ) -> tokio::sync::broadcast::Receiver<crate::api::lifecycle::RenegotiationCompletion> {
        self.app_event_publisher
            .subscribe_renegotiation_completions()
    }

    // ===== Event Subscriptions =====

    /// Subscribe a callback to low-level state-machine session events.
    ///
    /// This is an advanced compatibility hook. New application code should
    /// prefer [`events`](Self::events) or [`events_for_session`](Self::events_for_session).
    ///
    /// Renamed from `subscribe(...)` per SIP_API_DESIGN_2.md Phase 12: the
    /// bare `subscribe` entry now names the SUBSCRIBE-method verb-builder.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, call_id: rvoip_sip::SessionId) {
    /// coordinator.on_session_events(call_id, |_event| {
    ///     // Observe low-level state-machine events.
    /// }).await;
    /// # }
    /// ```
    pub async fn on_session_events<F>(&self, session_id: SessionId, callback: F)
    where
        F: Fn(crate::state_machine::helpers::SessionEvent) + Send + Sync + 'static,
    {
        self.helpers.subscribe(session_id, callback).await
    }

    /// Unsubscribe from low-level state-machine events for a session.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, call_id: rvoip_sip::SessionId) {
    /// coordinator.unsubscribe(&call_id).await;
    /// # }
    /// ```
    pub async fn unsubscribe(&self, session_id: &SessionId) {
        self.helpers.unsubscribe(session_id).await
    }

    // ===== Incoming Call Handling =====

    /// Get the next low-level incoming call notification.
    ///
    /// This is the coordinator primitive underneath
    /// [`StreamPeer::wait_for_incoming`](crate::api::stream_peer::StreamPeer::wait_for_incoming).
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>) {
    /// if let Some(incoming) = coordinator.get_incoming_call().await {
    ///     println!("incoming call from {}", incoming.from);
    /// }
    /// # }
    /// ```
    pub async fn get_incoming_call(&self) -> Option<IncomingCallInfo> {
        self.incoming_rx.write().await.recv().await
    }

    /// Wait for the next incoming INVITE and return the controllable
    /// [`IncomingCall`](crate::IncomingCall) wrapper.
    ///
    /// Open this wait before the caller sends the INVITE. Like
    /// [`events`](Self::events), incoming-call notifications are broadcast
    /// events and are not replayed to late subscribers.
    ///
    /// This is the UnifiedCoordinator equivalent of
    /// [`StreamPeer::wait_for_incoming`](crate::StreamPeer::wait_for_incoming)
    /// for applications that want direct coordinator control plus inbound auth
    /// helpers such as
    /// [`IncomingCall::authenticate_with`](crate::IncomingCall::authenticate_with).
    pub async fn wait_for_incoming_call(
        self: &Arc<Self>,
    ) -> Result<crate::api::incoming::IncomingCall> {
        let mut events = self.events().await?;
        self.next_incoming_call(&mut events)
            .await?
            .ok_or_else(|| SessionError::Other("Event channel closed".to_string()))
    }

    /// Return the next incoming INVITE from an existing event receiver.
    ///
    /// Use this when a server may challenge a request and then receive an
    /// immediate retry. Keeping one receiver open avoids missing the retry
    /// event between separate subscriptions.
    pub async fn next_incoming_call(
        self: &Arc<Self>,
        events: &mut crate::api::stream_peer::EventReceiver,
    ) -> Result<Option<crate::api::incoming::IncomingCall>> {
        // `events()` is intentionally observation-only for monitoring callers,
        // but this control-producing primitive needs the exact private stream
        // to preserve the inbound lifecycle authority and request bundle.
        events.ensure_control(self).await?;
        let Some((call_id, from, to, sdp, lifecycle_handle)) = events.next_incoming_exact().await
        else {
            return Ok(None);
        };

        Ok(Some(
            crate::api::incoming::IncomingCall::from_event_captured(
                call_id,
                from,
                to,
                sdp,
                self.clone(),
                lifecycle_handle,
            ),
        ))
    }

    pub(crate) fn pending_incoming_bundle_for_handle_exact(
        &self,
        handle: &SessionRegistryHandle,
    ) -> Option<PendingInboundBundle> {
        self.session_registry
            .pending_bundle_exact(handle.key(), handle.slot_revision())
            .ok()
    }

    // ===== Auto-Transfer Handling =====

    /// Enable automatic blind transfer handling - DISABLED
    /// Auto-transfer now handled in SessionEventHandler to avoid event stealing
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>) {
    /// coordinator.enable_auto_transfer();
    /// # }
    /// ```
    pub fn enable_auto_transfer(self: &Arc<Self>) {
        tracing::info!("🔄 Auto-transfer: handled by SessionEventHandler");
    }

    // extract_field method removed - no longer needed without transfer coordinator

    // ===== Server-Side Registration =====

    /// Start server-side registration handling
    ///
    /// This creates and starts a RegistrationAdapter that handles incoming REGISTER
    /// requests on the authoritative typed dialog-to-session route. The registrar
    /// service authenticates users and manages registrations.
    ///
    /// # Arguments
    /// * `realm` - The SIP realm for digest authentication (e.g., "example.com")
    /// * `users` - Map of username -> password for authentication
    ///
    /// # Returns
    ///
    /// `Arc<RegistrarService>` for inspecting and managing registrations.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>) -> rvoip_sip::Result<()> {
    /// let users = std::collections::HashMap::from([
    ///     ("alice".to_string(), "secret".to_string()),
    /// ]);
    /// let registrar = coordinator.start_registration_server("example.com", users).await?;
    /// # let _ = registrar;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn start_registration_server(
        &self,
        realm: &str,
        users: std::collections::HashMap<String, String>,
    ) -> Result<Arc<rvoip_sip_registrar::RegistrarService>> {
        self.start_registration_server_inner(
            realm,
            users,
            false,
            #[cfg(feature = "sip-policy")]
            None,
        )
        .await
    }

    /// Start the bundled REGISTER handler with a route permission check.
    #[cfg(feature = "sip-policy")]
    pub async fn start_registration_server_with_policy(
        &self,
        realm: &str,
        users: std::collections::HashMap<String, String>,
        policy: crate::SipRegistrationPolicy,
    ) -> Result<Arc<rvoip_sip_registrar::RegistrarService>> {
        self.start_registration_server_inner(realm, users, false, Some(policy))
            .await
    }

    /// Start a registrar that admits only authenticated RFC 5626 outbound
    /// registrations received on exact TLS/WSS flows.
    ///
    /// This is the server half of the production remote-endpoint profile.
    /// Plain UDP/TCP registrations and Contacts without `ob`,
    /// `+sip.instance`, and a nonzero `reg-id` receive `439` and never mutate
    /// registrar state.
    pub async fn start_remote_endpoint_registration_server(
        &self,
        realm: &str,
        users: std::collections::HashMap<String, String>,
    ) -> Result<Arc<rvoip_sip_registrar::RegistrarService>> {
        self.start_registration_server_inner(
            realm,
            users,
            true,
            #[cfg(feature = "sip-policy")]
            None,
        )
        .await
    }

    /// Start the route-checked registrar for exact TLS/WSS outbound registration flows.
    #[cfg(feature = "sip-policy")]
    pub async fn start_remote_endpoint_registration_server_with_policy(
        &self,
        realm: &str,
        users: std::collections::HashMap<String, String>,
        policy: crate::SipRegistrationPolicy,
    ) -> Result<Arc<rvoip_sip_registrar::RegistrarService>> {
        self.start_registration_server_inner(realm, users, true, Some(policy))
            .await
    }

    async fn start_registration_server_inner(
        &self,
        realm: &str,
        users: std::collections::HashMap<String, String>,
        require_outbound_tls: bool,
        #[cfg(feature = "sip-policy")] route_policy: Option<crate::SipRegistrationPolicy>,
    ) -> Result<Arc<rvoip_sip_registrar::RegistrarService>> {
        use crate::adapters::RegistrationAdapter;
        use rvoip_sip_registrar::{api::ServiceMode, types::RegistrarConfig, RegistrarService};

        tracing::info!(
            "🔐 Starting server-side registration handler with realm: {}",
            realm
        );

        // Create registrar service with authentication
        let registrar =
            RegistrarService::with_auth(ServiceMode::B2BUA, RegistrarConfig::default(), realm)
                .await
                .map_err(|e| {
                    SessionError::InternalError(format!("Failed to create registrar: {}", e))
                })?;

        // Add users to the registrar
        if let Some(user_store) = registrar.user_store() {
            for (username, password) in users {
                user_store.add_user(&username, &password).map_err(|e| {
                    SessionError::InternalError(format!("Failed to add user: {}", e))
                })?;
                tracing::debug!("Added user: {}", username);
            }
        }

        let registrar = Arc::new(registrar);

        // Install the registration adapter through THIS coordinator's one
        // authoritative dialog-to-session handler. The private installation
        // event is never copied to the observational bus.
        let global_coordinator = self.global_coordinator.clone();

        // Create and start the registration adapter
        let adapter = RegistrationAdapter::with_dialog_adapter(
            registrar.clone(),
            global_coordinator,
            Arc::clone(&self.dialog_adapter),
            require_outbound_tls,
        );
        #[cfg(feature = "sip-policy")]
        let adapter = adapter.with_route_policy(route_policy);

        Arc::new(adapter).start().await.map_err(|e| {
            SessionError::InternalError(format!("Failed to start registration adapter: {}", e))
        })?;

        tracing::info!("✅ Server-side registration handler started");

        Ok(registrar)
    }

    pub(crate) async fn send_register_response_fields(
        &self,
        fields: &crate::api::respond::register_response::RegisterResponseEventFields,
    ) -> Result<()> {
        self.dialog_adapter
            .send_register_response_fields(fields)
            .await
    }

    // ===== Internal Helpers =====

    async fn create_dialog_api(
        config: &Config,
        global_coordinator: Arc<GlobalEventCoordinator>,
        sip_trace_owner_id: Option<String>,
        listener_auth_policy: crate::auth::SipListenerAuthPolicy,
        options_draining: &Arc<AtomicBool>,
        websocket_sent_by_host: Option<&str>,
    ) -> Result<Arc<rvoip_sip_dialog::api::unified::UnifiedDialogApi>> {
        use rvoip_sip_dialog::api::unified::UnifiedDialogApi;
        use rvoip_sip_dialog::config::DialogManagerConfig;
        use rvoip_sip_dialog::transaction::{
            transport::{TransportManager, TransportManagerConfig},
            TransactionManager,
        };

        // Create transport manager first (rvoip-sip-dialog's own transport manager).
        //
        // TCP is enabled by default — the URI-aware
        // `MultiplexedTransport` (`crates/sip/rvoip-sip-dialog/src/transaction/transport/multiplexed.rs`)
        // routes outbound INVITEs to the right flavour based on the
        // Request-URI's scheme + `;transport=` parameter.
        //
        let effective_tls_mode = config.effective_tls_mode();
        let enable_tls = effective_tls_mode != SipTlsMode::Disabled;
        if config.tls_cert_path.is_some() ^ config.tls_key_path.is_some() {
            tracing::warn!(
                "rvoip-sip Config has tls_cert_path xor tls_key_path set; \
                 TLS listener roles require both"
            );
        }
        if matches!(
            effective_tls_mode,
            SipTlsMode::ServerOnly | SipTlsMode::ClientAndServer
        ) && (config.tls_cert_path.is_none() || config.tls_key_path.is_none())
        {
            return Err(SessionError::ConfigError(
                "SIP TLS listener modes require tls_cert_path and tls_key_path".to_string(),
            ));
        }
        if config.tls_client_cert_path.is_some() ^ config.tls_client_key_path.is_some() {
            return Err(SessionError::ConfigError(
                "TLS client certificate and key must be provided together".to_string(),
            ));
        }

        let tls_role = match effective_tls_mode {
            SipTlsMode::Disabled => {
                rvoip_sip_dialog::transaction::transport::TlsRole::ClientAndServer
            }
            SipTlsMode::ClientOnly => rvoip_sip_dialog::transaction::transport::TlsRole::ClientOnly,
            SipTlsMode::ServerOnly => rvoip_sip_dialog::transaction::transport::TlsRole::ServerOnly,
            SipTlsMode::ClientAndServer => {
                rvoip_sip_dialog::transaction::transport::TlsRole::ClientAndServer
            }
        };
        if matches!(effective_tls_mode, SipTlsMode::ClientOnly) {
            tracing::info!(
                "SIP TLS client-only mode enabled; no local endpoint certificate/key required"
            );
        }
        let tcp_flow = config.sip_tcp_flow.clone();
        let tls_flow = config.sip_tls_flow.clone();
        #[cfg(feature = "sip-policy")]
        let (tcp_flow, tls_flow) = match &config.sip_ingress_policy {
            Some(policy) => (
                tcp_flow.with_ingress_policy(policy.clone()),
                tls_flow.with_ingress_policy(policy.clone()),
            ),
            None => (tcp_flow, tls_flow),
        };
        let transport_config = TransportManagerConfig {
            enable_udp: true,
            enable_tcp: true,
            enable_ws: false,
            enable_tls,
            tls_role,
            bind_addresses: vec![config.bind_addr],
            tls_bind_addresses: config.tls_bind_addr.into_iter().collect(),
            tls_cert_path: config
                .tls_cert_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            tls_key_path: config
                .tls_key_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            tls_client_cert_path: config
                .tls_client_cert_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            tls_client_key_path: config
                .tls_client_key_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            tls_server_client_auth: config.tls_server_client_auth.clone(),
            tls_flow,
            tcp_flow,
            new_call_admission: config.sip_new_call_admission,
            tls_extra_ca_path: config
                .tls_extra_ca_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            default_channel_capacity: config.sip_transport_channel_capacity,
            udp_recv_buffer_size: config.sip_udp_recv_buffer_size,
            udp_send_buffer_size: config.sip_udp_send_buffer_size,
            udp_parse_workers: config.sip_udp_parse_workers,
            udp_parse_queue_capacity: config.sip_udp_parse_queue_capacity,
            udp_parse_dispatch: config.sip_udp_parse_dispatch,
            transport_event_dispatch_workers: config.sip_transport_dispatch_workers,
            transport_event_dispatch_queue_capacity: config.sip_transport_dispatch_queue_capacity,
            // Default build: `Config::tls_insecure_skip_verify` is not
            // compiled, so we always pass `false`. Only the
            // `dev-insecure-tls` build surfaces the field.
            #[cfg(feature = "dev-insecure-tls")]
            tls_insecure_skip_verify: config.tls_insecure_skip_verify,
            #[cfg(not(feature = "dev-insecure-tls"))]
            tls_insecure_skip_verify: false,
        };

        let dialog_tls_local_address = config.tls_bind_addr.or_else(|| {
            if matches!(
                effective_tls_mode,
                SipTlsMode::ServerOnly | SipTlsMode::ClientAndServer
            ) {
                let mut tls_addr = config.bind_addr;
                if tls_addr.port() != 0 {
                    tls_addr.set_port(tls_addr.port().saturating_add(1));
                }
                Some(tls_addr)
            } else {
                None
            }
        });

        let (mut transport_manager, transport_event_rx) =
            TransportManager::new(transport_config).await.map_err(|e| {
                SessionError::InternalError(format!("Failed to create transport manager: {}", e))
            })?;

        #[cfg(feature = "sip-policy")]
        if let Some(policy) = &config.sip_ingress_policy {
            transport_manager = transport_manager.with_ingress_policy(
                rvoip_sip_transport::transport::TransportType::Udp,
                config.bind_addr,
                policy.clone(),
            );
        }

        if let Some(owner_id) = sip_trace_owner_id {
            // SIP_API_DESIGN_2 §12.4 — always install an effective redactor.
            // Missing configuration resolves to the production-safe default;
            // verbatim tracing requires an explicit PassthroughRedactor.
            // The transform runs at the trace boundary in
            // SipTraceRuntime::publish; the wire form is unaffected.
            let redactor = config
                .trace_redaction
                .clone()
                .unwrap_or_else(crate::api::trace_redactor::default_trace_redactor);
            let redactor_fn: Option<rvoip_sip_dialog::transaction::transport::TraceRedactorFn> =
                Some(Arc::new(move |raw: &str| -> String {
                    crate::api::trace_redactor::apply_message_redactor(redactor.as_ref(), raw)
                }));

            transport_manager.enable_sip_trace_with_redactor(
                owner_id,
                config.sip_trace.clone(),
                global_coordinator.clone(),
                redactor_fn,
            );
        }

        // Initialize the transport manager
        transport_manager.initialize().await.map_err(|e| {
            SessionError::InternalError(format!("Failed to initialize transport: {}", e))
        })?;

        // RFC 7118 outbound-only WebSocket flow toward the configured URL.
        // Added before the transaction manager builds its multiplexed
        // transport so WS/WSS next hops select it.
        if let Some(outbound) = &config.websocket_outbound {
            transport_manager
                .add_websocket_client_transport(
                    outbound.url(),
                    config.bind_addr,
                    websocket_sent_by_host,
                    outbound.tls_ca_path(),
                )
                .await
                .map_err(|_| {
                    SessionError::ConfigError(
                        "failed to create the WebSocket outbound transport".to_string(),
                    )
                })?;
        }

        // Create transaction manager using transport manager
        let (transaction_manager, event_rx) =
            TransactionManager::with_transport_manager_and_index_capacity_and_dispatch_and_authorizer_shared_with_compact_retention_capacity(
                transport_manager,
                transport_event_rx,
                Some(config.transaction_event_channel_capacity),
                Some(config.transaction_index_capacity_hint()),
                config.sip_transaction_dispatch_workers,
                config.sip_transaction_dispatch_queue_capacity,
                listener_auth_policy.into_authorizer(),
                config
                    .server_retained_lifecycle_capacity
                    .unwrap_or(262_144),
            )
            .await
            .map_err(|e| {
                SessionError::InternalError(format!("Failed to create transaction manager: {}", e))
            })?;

        let mut transaction_manager = transaction_manager;
        transaction_manager.set_auto_100_trying(config.auto_100_trying);
        transaction_manager.set_transaction_command_channel_capacity(
            config
                .sip_transaction_command_channel_capacity
                .unwrap_or(Config::DEFAULT_SIP_TRANSACTION_COMMAND_CHANNEL_CAPACITY),
        );
        transaction_manager.set_stateless_overload_retry_after_secs(
            config.server_overload_retry_after_secs.unwrap_or(1),
        );
        if let Some(max_burst) = config.sip_transaction_dispatch_priority_burst_max {
            transaction_manager.set_transaction_dispatch_priority_burst_max(max_burst);
        }
        if let Some(max_due_per_tick) = config.sip_invite_2xx_retransmit_max_due_per_tick {
            transaction_manager.set_invite_2xx_retransmit_max_due_per_tick(max_due_per_tick);
        }
        let transaction_manager = Arc::new(transaction_manager);

        // Create dialog config - use hybrid mode to support both incoming and outgoing calls
        let dialog_config = DialogManagerConfig::hybrid(config.bind_addr)
            .with_from_uri(&config.local_uri)
            .with_auto_options()
            .with_100rel(config.use_100rel)
            .with_session_timer(config.session_timer_secs)
            .with_min_se(config.session_timer_min_se)
            .with_dialog_peers(config.dialog_peers.clone())
            .with_dialog_config(|mut dialog| {
                dialog.advertised_local_address = config.sip_advertised_addr;
                dialog.local_contact_uri = config.contact_uri.clone();
                dialog.allow_tls_contact_on_sips = config.sip_allow_tls_contact_on_sips;
                dialog.tls_proxy_flow_policies = config.sip_tls_proxy_flow_policies.clone();
                dialog.retain_outbound_tls_flow = config.sip_retain_outbound_tls_flow;
                dialog.subscription_policy = config.sip_subscription_policy.clone();
                dialog.uas_capabilities = config.effective_uas_capabilities();
                dialog.tls_local_address = dialog_tls_local_address;
                dialog.tls_advertised_local_address = config.tls_advertised_addr;
                dialog.max_dialogs = Some(config.dialog_index_capacity_hint());
                dialog.event_dispatch_workers = config.sip_dialog_dispatch_workers;
                dialog.event_dispatch_queue_capacity = config.sip_dialog_dispatch_queue_capacity;
                match config.inbound_options.dialog_policy(options_draining) {
                    Some(policy) => dialog.with_options_policy(policy),
                    None => dialog,
                }
            })
            .build();

        // Create dialog API with global event coordination AND transaction events
        let dialog_api = Arc::new(
            UnifiedDialogApi::with_shared_global_events_and_coordinator(
                transaction_manager,
                event_rx,
                dialog_config,
                global_coordinator.clone(),
            )
            .await
            .map_err(|e| {
                SessionError::InternalError(format!("Failed to create dialog API: {}", e))
            })?,
        );

        // Requests planned onto the WebSocket client transport carry its
        // `.invalid` sent-by from the start, so retransmissions and ACKs
        // reuse the stamped request instead of re-stamping it.
        if let (Some(outbound), Some(host)) = (&config.websocket_outbound, websocket_sent_by_host) {
            let transport = if outbound.is_secure() {
                rvoip_sip_transport::transport::TransportType::Wss
            } else {
                rvoip_sip_transport::transport::TransportType::Ws
            };
            dialog_api.set_websocket_client_sent_by(transport, host);
        }

        dialog_api.start().await.map_err(|e| {
            SessionError::InternalError(format!("Failed to start dialog API: {}", e))
        })?;

        Ok(dialog_api)
    }

    async fn create_media_controller(
        config: &Config,
        global_coordinator: Arc<GlobalEventCoordinator>,
        symmetric_rtp_policy: SymmetricRtpPolicy,
        symmetric_rtp_latch: SymmetricRtpLatchPolicy,
    ) -> Result<Arc<rvoip_media_core::relay::controller::MediaSessionController>> {
        use rvoip_media_core::relay::controller::MediaSessionController;

        let mut media_controller_config = config.media_session_controller_config.clone();
        media_controller_config.capacity_hint = config
            .media_session_capacity
            .or(config.server_call_capacity)
            .unwrap_or(media_controller_config.capacity_hint);
        media_controller_config.rtp_session_buffer_config = config.rtp_session_buffer_config;
        media_controller_config.rtp_transport_buffer_config = config.rtp_transport_buffer_config;

        // Create media controller with port range and SIP-exposed media/RTP tuning.
        let controller = Arc::new(
            MediaSessionController::with_port_range_and_config(
                config.media_port_start,
                config.media_port_end,
                media_controller_config,
            )
            .with_symmetric_rtp_policy(symmetric_rtp_policy)
            .with_symmetric_rtp_latch_policy(symmetric_rtp_latch),
        );

        // Create and set up the event hub
        let event_hub =
            rvoip_media_core::events::MediaEventHub::new(global_coordinator, controller.clone())
                .await
                .map_err(|e| {
                    SessionError::InternalError(format!("Failed to create media event hub: {}", e))
                })?;

        // Set the event hub on the media controller
        controller.set_event_hub(event_hub).await;

        Ok(controller)
    }
}

/// SIP_API_DESIGN_2 §7.1 — compatibility stage/dispatch helpers.
///
/// The public two-step surface remains stable for downstream callers. Crate
/// builders use the private atomic stage-and-dispatch path so the immutable
/// options snapshot and its matching event enter one exact-session lane.
/// Either route leaves the action handler and final-response transition as
/// the only consumers of the staged request.
impl UnifiedCoordinator {
    /// Stage a pending-options snapshot on the session and check the
    /// single-in-flight conflict guard. Returns
    /// `Err(SessionError::Conflict { method })` when a prior `.send()`
    /// for the same method on the same session has not yet reached its
    /// final response. See
    /// [`StateMachine::stage_outbound_options`](crate::state_machine::executor::StateMachine::stage_outbound_options).
    pub async fn stage_outbound_options(
        &self,
        session_id: &SessionId,
        slot: crate::state_machine::executor::PendingOptionsSlot,
    ) -> Result<()> {
        self.helpers
            .state_machine
            .stage_outbound_options(session_id, slot)
            .await
            .map_err(|e| {
                if let Ok(typed) = e.downcast::<SessionError>() {
                    *typed
                } else {
                    SessionError::InternalError(
                        "stage_outbound_options: state-machine error".to_string(),
                    )
                }
            })
    }

    /// Queue a state-machine event on the session's event queue and run
    /// the resulting transition. Thin wrapper over
    /// [`StateMachine::process_event`].
    pub async fn dispatch_outbound(
        &self,
        session_id: &SessionId,
        event: crate::state_table::EventType,
    ) -> Result<crate::state_machine::executor::ProcessEventResult> {
        let handle = self
            .helpers
            .state_machine
            .store
            .lifecycle_handle(session_id)
            .ok_or_else(|| SessionError::SessionNotFound(session_id.to_string()))?;
        self.dispatch_outbound_exact(&handle, event).await
    }

    /// Queue an outbound event only for the captured session lifetime.
    pub(crate) async fn dispatch_outbound_exact(
        &self,
        handle: &SessionRegistryHandle,
        event: crate::state_table::EventType,
    ) -> Result<crate::state_machine::executor::ProcessEventResult> {
        // `SendOutboundNotify` has one legacy, stack-generated shape in
        // addition to the public builder path: an automatic NOTIFY with no
        // pre-staged options. Materialize that shape into an exact guarded
        // stage before dispatch so it receives the same cancellation,
        // fast-response, authentication-retry, and completion ownership as a
        // builder-generated NOTIFY. The action itself remains fail-closed for
        // any unguarded unstaged dispatch that bypasses this coordinator.
        if matches!(&event, crate::state_table::EventType::SendOutboundNotify) {
            let (has_pending_options, local_sdp) = self
                .helpers
                .state_machine
                .store
                .get_session_snapshot_exact(handle)
                .map(|session| {
                    (
                        session.pending_notify_options.is_some(),
                        session.local_sdp.clone(),
                    )
                })
                .map_err(|_| SessionError::SessionNotFound(handle.session_id().to_string()))?;

            if !has_pending_options {
                let options = Arc::new(rvoip_sip_dialog::api::unified::NotifyRequestOptions {
                    event: "presence".to_string(),
                    subscription_state: String::new(),
                    content_type: None,
                    body: local_sdp.map(bytes::Bytes::from),
                    subscription_id: None,
                    extra_headers: self.dialog_adapter.auto_emit_extra_headers.clone(),
                });
                return self
                    .dispatch_outbound_with_options_exact(
                        handle,
                        event,
                        crate::state_machine::executor::PendingOptionsSlot::Notify(options),
                    )
                    .await;
            }
        }

        let state_machine = Arc::clone(&self.helpers.state_machine);
        let task_handle = handle.clone();
        let task = AbortOutboundDispatchTaskOnDrop::new(tokio::spawn(async move {
            state_machine.process_event_exact(&task_handle, event).await
        }));
        task.join()
            .await
            .map_err(|_| SessionError::InternalError(OUTBOUND_DISPATCH_JOIN_FAILURE.to_string()))?
            .map_err(map_state_machine_dispatch_error)
    }

    /// Atomically stage a builder snapshot and dispatch its matching event.
    ///
    /// Cancellation before the state machine claims the staged Arc aborts the
    /// task and clears that exact stage. Cancellation after claim detaches the
    /// task so the first transport write and tracker activation cannot split.
    pub(crate) async fn dispatch_outbound_with_options(
        &self,
        session_id: &SessionId,
        event: crate::state_table::EventType,
        slot: crate::state_machine::executor::PendingOptionsSlot,
    ) -> Result<crate::state_machine::executor::ProcessEventResult> {
        let handle = self
            .helpers
            .state_machine
            .store
            .lifecycle_handle(session_id)
            .ok_or_else(|| SessionError::SessionNotFound(session_id.to_string()))?;
        self.dispatch_outbound_with_options_and_input_exact(&handle, event, slot, None, None)
            .await
    }

    /// Atomically stage and dispatch only for a captured session lifetime.
    pub(crate) async fn dispatch_outbound_with_options_exact(
        &self,
        handle: &SessionRegistryHandle,
        event: crate::state_table::EventType,
        slot: crate::state_machine::executor::PendingOptionsSlot,
    ) -> Result<crate::state_machine::executor::ProcessEventResult> {
        self.dispatch_outbound_with_options_and_input_exact(handle, event, slot, None, None)
            .await
    }

    /// Dispatch a manual REGISTER refresh from one captured session lifetime.
    /// Registration metadata and the next CSeq are deliberately absent from
    /// the public builder object; the state machine derives them only after it
    /// owns this exact generation's complete-event lane.
    pub(crate) async fn dispatch_registration_refresh_exact(
        &self,
        handle: &SessionRegistryHandle,
        expires_override: Option<u32>,
        extra_headers: Vec<rvoip_sip_core::types::TypedHeader>,
    ) -> Result<crate::state_machine::executor::ProcessEventResult> {
        let state_machine = Arc::clone(&self.helpers.state_machine);
        let task_handle = handle.clone();
        let stage_claim = Arc::new(
            crate::state_machine::executor::StageDispatchClaim::new_deferred(
                Method::Register,
                crate::state_machine::executor::PendingOptionsSlotKind::Register,
            ),
        );
        let task_claim = Arc::clone(&stage_claim);
        let task = AbortOutboundDispatchTaskOnDrop::with_stage_claim(
            tokio::spawn(async move {
                state_machine
                    .process_registration_refresh_exact(
                        &task_handle,
                        crate::state_table::EventType::SendOutboundRegister,
                        expires_override,
                        extra_headers,
                        task_claim,
                    )
                    .await
            }),
            stage_claim,
        );
        task.join()
            .await
            .map_err(|_| SessionError::InternalError(OUTBOUND_DISPATCH_JOIN_FAILURE.to_string()))?
            .map_err(|e| registration_trigger_error("registration refresh dispatch", e))
    }

    pub(crate) async fn dispatch_outbound_invite_with_options(
        &self,
        session_id: &SessionId,
        snapshot: Arc<crate::api::send::outbound_call::OutboundCallOptionsSnapshot>,
        pai_uri: Option<String>,
    ) -> Result<crate::state_machine::executor::ProcessEventResult> {
        let transferor_lifecycle_handle = match snapshot.transfer_leg.as_ref() {
            Some(transferor) => Some(
                self.helpers
                    .state_machine
                    .store
                    .lifecycle_handle(transferor)
                    .ok_or_else(|| SessionError::SessionNotFound(transferor.to_string()))?,
            ),
            None => None,
        };
        let input = crate::state_machine::executor::OutboundSessionStateInput::from_snapshot(
            &snapshot,
            pai_uri,
            transferor_lifecycle_handle,
        );
        let handle = self
            .helpers
            .state_machine
            .store
            .lifecycle_handle(session_id)
            .ok_or_else(|| SessionError::SessionNotFound(session_id.to_string()))?;
        self.dispatch_outbound_with_options_and_input_exact(
            &handle,
            crate::state_table::EventType::SendOutboundInvite,
            crate::state_machine::executor::PendingOptionsSlot::Invite(snapshot),
            Some(input),
            None,
        )
        .await
    }

    async fn dispatch_outbound_with_options_and_input_exact(
        &self,
        handle: &SessionRegistryHandle,
        event: crate::state_table::EventType,
        slot: crate::state_machine::executor::PendingOptionsSlot,
        outbound_session: Option<crate::state_machine::executor::OutboundSessionStateInput>,
        task_bye_wait_owner: Option<Arc<crate::adapters::dialog_adapter::OutgoingByeWaitOwner>>,
    ) -> Result<crate::state_machine::executor::ProcessEventResult> {
        let state_machine = Arc::clone(&self.helpers.state_machine);
        let task_handle = handle.clone();
        let stage_claim = Arc::new(crate::state_machine::executor::StageDispatchClaim::new(
            slot.clone(),
        ));
        let task_claim = Arc::clone(&stage_claim);
        let task = AbortOutboundDispatchTaskOnDrop::with_stage_claim(
            tokio::spawn(async move {
                let result = state_machine
                    .process_event_with_staged_options_exact(
                        &task_handle,
                        event,
                        slot,
                        task_claim,
                        outbound_session,
                    )
                    .await;
                // Keep a claimed BYE's cancellation owner alive through the
                // complete state-machine action, including publication of its
                // exact transaction receipt.
                drop(task_bye_wait_owner);
                result
            }),
            stage_claim,
        );
        task.join()
            .await
            .map_err(|_| SessionError::InternalError(OUTBOUND_DISPATCH_JOIN_FAILURE.to_string()))?
            .map_err(map_state_machine_dispatch_error)
    }

    /// Test accessor: read the current `SessionState` snapshot for the
    /// given session id.
    #[cfg(test)]
    pub(crate) async fn session_state(
        &self,
        session_id: &SessionId,
    ) -> Result<crate::session_store::SessionState> {
        self.helpers
            .state_machine
            .store
            .get_session(session_id)
            .await
            .map_err(|_| SessionError::SessionNotFound(session_id.to_string()))
    }

    /// Test-only state setup hook. Production response and send paths must
    /// carry mutations through typed executor input instead of replacing a
    /// session snapshot before dispatch.
    #[cfg(test)]
    pub(crate) async fn update_session_state_for_test(
        &self,
        session: crate::session_store::SessionState,
    ) -> Result<()> {
        self.helpers
            .state_machine
            .store
            .update_session(session)
            .await
            .map_err(|error| {
                SessionError::InternalError(format!("test session-state update: {error}"))
            })
    }
}

/// Simple helper to create a session and make a call
impl UnifiedCoordinator {
    /// Quick method to create a UAC session and make a call
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>) -> rvoip_sip::Result<()> {
    /// let call_id = coordinator
    ///     .quick_call("sip:alice@127.0.0.1:5060", "sip:bob@127.0.0.1:5070")
    ///     .await?;
    /// # let _ = call_id;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn quick_call(self: &Arc<Self>, from: &str, to: &str) -> Result<SessionId> {
        self.invite(Some(from.to_string()), to.to_string())
            .send()
            .await
    }
}

/// SIP transaction-layer admission and slot cleanup
impl UnifiedCoordinator {
    /// The new-call admission gate of this coordinator's SIP transaction
    /// layer, configured from [`Config::sip_new_call_admission`].
    ///
    /// An application overload controller changes the mode, level and rate
    /// limit through it at run time, and reads its counters with
    /// [`NewCallAdmission::stats`](rvoip_sip_dialog::transaction::NewCallAdmission::stats).
    pub fn new_call_admission(&self) -> Arc<rvoip_sip_dialog::transaction::NewCallAdmission> {
        Arc::clone(
            self.dialog_adapter
                .dialog_api
                .dialog_manager()
                .core()
                .transaction_manager()
                .new_call_admission(),
        )
    }

    /// Slot-cleanup counters of this coordinator's SIP transaction layer:
    /// terminal publications continued in the background instead of closing
    /// admission, fail-closed latches, and new INVITEs answered with a
    /// stateless 503 at the admission limit or while draining.
    pub fn sip_slot_cleanup_stats(&self) -> rvoip_sip_dialog::transaction::SlotCleanupStats {
        self.dialog_adapter
            .dialog_api
            .dialog_manager()
            .core()
            .transaction_manager()
            .slot_cleanup_stats()
    }
}

/// Registration API
impl UnifiedCoordinator {
    /// Internal REGISTER dispatch used by
    /// [`RegisterBuilder`](crate::api::send::RegisterBuilder).
    ///
    /// When request-specific options are present we follow SIP_API_DESIGN_2 §10 #19
    /// and stash a `RegisterRequestOptions` on the session *before* the
    /// `StartRegistration` event fires, so `execute_register_action`
    /// (`state_machine/actions.rs`) reads the slice on the very first
    /// dispatch (not just on the 401-retry).
    ///
    /// When `extra_headers` is empty we skip the stash entirely. Stashing
    /// here would occupy `pending_register_options`; the slot is only
    /// cleared once the first REGISTER reaches a final response, so a
    /// caller that fires a `RegisterRefreshBuilder::send` before that
    /// would race the stash check in
    /// [`stage_outbound_options`](crate::state_machine::executor::StateMachineExecutor::stage_outbound_options)
    /// and get back `SessionError::Conflict { method: Register }`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn register_with_extras(
        &self,
        registrar_uri: &str,
        from_uri: &str,
        contact_uri: &str,
        username: &str,
        password: &str,
        expires: u32,
        outbound_proxy: Option<String>,
        extra_headers: Vec<rvoip_sip_core::types::TypedHeader>,
    ) -> Result<RegistrationHandle> {
        let session_id = SessionId::new();
        self.helpers
            .create_session(
                session_id.clone(),
                from_uri.to_string(),
                registrar_uri.to_string(),
                crate::state_table::types::Role::UAC,
            )
            .await?;

        let credentials = crate::types::Credentials::new(username, password);

        // If the application didn't configure UAC auth, adopt these REGISTER
        // credentials as the default for challenged in-account requests
        // (INVITE/re-INVITE/BYE/REFER) so "register, then call" authenticates
        // out of the box. Explicit Config.credentials/Config.auth always win
        // (see `config_credentials`). Locked briefly and synchronously.
        if self.config.credentials.is_none() && self.config.auth.is_none() {
            if let Ok(mut slot) = self.registered_credentials.lock() {
                *slot = Some(credentials.clone());
            }
        }

        let outbound_proxy_uri = outbound_proxy
            .map(|value| {
                use std::str::FromStr;
                rvoip_sip_core::types::uri::Uri::from_str(&value).map_err(|_| {
                    SessionError::ConfigurationError(format!(
                        "REGISTER outbound proxy is not a valid SIP URI (bytes={})",
                        value.len()
                    ))
                })
            })
            .transpose()?;
        let pending_options =
            (outbound_proxy_uri.is_some() || !extra_headers.is_empty()).then(|| {
                std::sync::Arc::new(rvoip_sip_dialog::api::unified::RegisterRequestOptions {
                    registrar_uri: registrar_uri.to_string(),
                    aor_uri: from_uri.to_string(),
                    contact_uri: contact_uri.to_string(),
                    expires,
                    authorization: None,
                    proxy_authorization: None,
                    call_id: None,
                    cseq: None,
                    outbound_contact: None,
                    outbound_proxy_uri,
                    extra_headers,
                    refresh: false,
                })
            });

        let _ = self
            .helpers
            .state_machine
            .process_event_with_registration_start_input(
                &session_id,
                crate::state_table::types::EventType::StartRegistration,
                crate::state_machine::executor::RegistrationStartInput::new(
                    credentials,
                    registrar_uri.to_string(),
                    contact_uri.to_string(),
                    expires,
                    pending_options,
                ),
            )
            .await
            .map_err(|e| registration_trigger_error("Failed to trigger registration", e))?;

        Ok(RegistrationHandle { session_id })
    }

    /// Unregister from the SIP server.
    ///
    /// Sends REGISTER with `Expires: 0` to remove the binding and aborts any
    /// pending automatic refresh task when the registrar confirms success.
    /// This method returns after the state machine accepts the request. Use
    /// [`unregister_and_wait`](Self::unregister_and_wait) when the caller must
    /// wait for `UnregistrationSuccess` or `UnregistrationFailed`.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, handle: rvoip_sip::RegistrationHandle) -> rvoip_sip::Result<()> {
    /// coordinator.unregister(&handle).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn unregister(&self, handle: &RegistrationHandle) -> Result<()> {
        // Trigger unregistration via state machine
        let result = self
            .helpers
            .state_machine
            .process_event(
                &handle.session_id,
                crate::state_table::types::EventType::StartUnregistration,
            )
            .await
            .map_err(|e| registration_trigger_error("Failed to trigger unregistration", e))?;
        if result.transition.is_none() {
            return Err(SessionError::InvalidTransition(format!(
                "Cannot unregister session {} from state {:?}",
                handle.session_id.0, result.old_state
            )));
        }
        if !result.actions_executed.iter().any(|action| {
            matches!(
                action,
                Action::SendREGISTERWithOptions | Action::SendUnREGISTER
            )
        }) {
            return Err(SessionError::InternalError(format!(
                "Unregistration transition for session {} did not send REGISTER Expires: 0",
                handle.session_id.0
            )));
        }
        Ok(())
    }

    /// Refresh registration before it expires.
    ///
    /// Sends a new REGISTER request using the stored registration expiry and
    /// registration Call-ID. Successful refresh responses replace the stored
    /// accepted expiry and next automatic refresh time.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, handle: rvoip_sip::RegistrationHandle) -> rvoip_sip::Result<()> {
    /// coordinator.refresh_registration(&handle).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn refresh_registration(&self, handle: &RegistrationHandle) -> Result<()> {
        // Trigger refresh via state machine
        let _result = self
            .helpers
            .state_machine
            .process_event(
                &handle.session_id,
                crate::state_table::types::EventType::RefreshRegistration,
            )
            .await
            .map_err(|e| registration_trigger_error("Failed to trigger refresh", e))?;
        Ok(())
    }

    /// SIP_API_DESIGN_2 §3.3 — Begin a manual REGISTER refresh on the
    /// given registration handle. Returns a `RegisterRefreshBuilder`
    /// that supports `.with_expires(n)` and ships via `.send().await`.
    pub fn refresh(
        self: &Arc<Self>,
        handle: &RegistrationHandle,
    ) -> crate::api::send::RegisterRefreshBuilder {
        let lifecycle_handle = self
            .helpers
            .state_machine
            .store
            .lifecycle_handle(&handle.session_id);
        crate::api::send::RegisterRefreshBuilder::new(
            self.clone(),
            handle.clone(),
            lifecycle_handle,
        )
    }

    /// Return whether the registration is currently marked registered.
    ///
    /// This is a coarse boolean for simple clients. Use
    /// [`registration_info`](Self::registration_info) for status, accepted
    /// expiry, next refresh timing, failure metadata, Service-Route, GRUU, and
    /// outbound-flow information.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, handle: rvoip_sip::RegistrationHandle) -> rvoip_sip::Result<()> {
    /// if coordinator.is_registered(&handle).await? {
    ///     println!("registration is active");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn is_registered(&self, handle: &RegistrationHandle) -> Result<bool> {
        let (is_registered, retry_count) = self
            .helpers
            .state_machine
            .store
            .with_session(&handle.session_id, |session| {
                (session.is_registered, session.registration_retry_count)
            })?;
        tracing::info!(
            "🔍 Checking registration for session {}: is_registered={}, retry_count={}",
            handle.session_id.0,
            is_registered,
            retry_count
        );
        Ok(is_registered)
    }

    /// Return detailed registration lifecycle information for a handle.
    ///
    /// `accepted_expires_secs`, `registered_at`, and `next_refresh_at` are
    /// populated from successful REGISTER responses. `service_route`,
    /// `pub_gruu`, and `temp_gruu` are populated when supplied by the
    /// registrar. Failure and unregister paths clear refresh metadata and keep
    /// a stable status snapshot for diagnostics.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, handle: rvoip_sip::RegistrationHandle) -> rvoip_sip::Result<()> {
    /// let info = coordinator.registration_info(&handle).await?;
    /// println!("status: {:?}", info.status);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn registration_info(&self, handle: &RegistrationHandle) -> Result<RegistrationInfo> {
        let snapshot = self
            .helpers
            .state_machine
            .store
            .get_session_snapshot(&handle.session_id)
            .await?;
        let (
            status,
            next_refresh_in,
            last_failure,
            aor,
            stored_service_route,
            stored_pub_gruu,
            stored_temp_gruu,
            registrar,
            contact,
            expires_secs,
            retry_count,
            accepted_expires_secs,
            registered_at,
            next_refresh_at,
        ) = {
            let session = snapshot.state();
            let status = if session.is_registered {
                RegistrationStatus::Registered
            } else {
                match session.call_state {
                    CallState::Registering => RegistrationStatus::Registering,
                    CallState::Unregistering => RegistrationStatus::Unregistering,
                    _ if session.registration_last_failure.is_some() => RegistrationStatus::Failed,
                    _ if session.registration_retry_count > 0 => RegistrationStatus::Failed,
                    _ => RegistrationStatus::Unregistered,
                }
            };
            let next_refresh_in = session
                .registration_next_refresh_at
                .map(|when| when.saturating_duration_since(Instant::now()));
            let last_failure = if let Some(reason) = session.registration_last_failure.clone() {
                Some(reason)
            } else if matches!(status, RegistrationStatus::Failed) {
                Some(format!(
                    "registration failed after {} retry attempt(s)",
                    session.registration_retry_count
                ))
            } else {
                None
            };
            (
                status,
                next_refresh_in,
                last_failure,
                session.local_uri.clone(),
                session.registration_service_route.clone(),
                session.registration_pub_gruu.clone(),
                session.registration_temp_gruu.clone(),
                session.registrar_uri.clone(),
                session.registration_contact.clone(),
                session.registration_expires,
                session.registration_retry_count,
                session.registration_accepted_expires,
                session.registration_registered_at,
                session.registration_next_refresh_at,
            )
        };
        drop(snapshot);

        let (dialog_service_route, dialog_pub_gruu, dialog_temp_gruu, outbound_flow_active) =
            if let Some(aor) = aor.as_deref() {
                let dialog_service_route = self
                    .dialog_adapter
                    .dialog_api
                    .service_route_for_aor(aor)
                    .await
                    .map(|uris| uris.into_iter().map(|uri| uri.to_string()).collect());
                let gruu = self.dialog_adapter.dialog_api.gruu_for_aor(aor).await;
                let outbound_flow_active = self
                    .dialog_adapter
                    .dialog_api
                    .outbound_flow_active_for_aor(aor);
                (
                    dialog_service_route,
                    gruu.as_ref().and_then(|params| params.pub_gruu.clone()),
                    gruu.and_then(|params| params.temp_gruu),
                    outbound_flow_active,
                )
            } else {
                (None, None, None, false)
            };
        let service_route = stored_service_route.or(dialog_service_route);
        let pub_gruu = stored_pub_gruu.or(dialog_pub_gruu);
        let temp_gruu = stored_temp_gruu.or(dialog_temp_gruu);

        Ok(RegistrationInfo {
            session_id: handle.session_id.clone(),
            status,
            registrar,
            contact,
            expires_secs,
            next_refresh_in,
            retry_count,
            last_failure,
            accepted_expires_secs,
            registered_at,
            next_refresh_at,
            service_route,
            pub_gruu,
            temp_gruu,
            outbound_flow_active,
        })
    }

    /// Unregister and wait for the matching registration lifecycle event.
    ///
    /// This subscribes to the coordinator event stream before sending
    /// unregister, then returns after `UnregistrationSuccess` or converts
    /// `UnregistrationFailed` into an error. Registration events are global
    /// coordinator events, not per-registration handle streams.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(coordinator: std::sync::Arc<rvoip_sip::UnifiedCoordinator>, handle: rvoip_sip::RegistrationHandle) -> rvoip_sip::Result<()> {
    /// coordinator
    ///     .unregister_and_wait(&handle, Some(std::time::Duration::from_secs(3)))
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn unregister_and_wait(
        &self,
        handle: &RegistrationHandle,
        timeout: Option<std::time::Duration>,
    ) -> Result<()> {
        let registrar = self
            .registration_info(handle)
            .await?
            .registrar
            .unwrap_or_default();
        let mut events = self.events().await?;
        self.unregister(handle).await?;

        let fut = async {
            loop {
                match events.next().await {
                    Some(crate::api::events::Event::UnregistrationSuccess { registrar: r })
                        if registrar.is_empty() || r == registrar =>
                    {
                        return Ok(());
                    }
                    Some(crate::api::events::Event::UnregistrationFailed {
                        registrar: r,
                        reason,
                    }) if registrar.is_empty() || r == registrar => {
                        return Err(SessionError::Other(format!(
                            "Unregistration failed for {}: {}",
                            r, reason
                        )));
                    }
                    Some(_) => {}
                    None => {
                        return Err(SessionError::Other(
                            "Event channel closed while waiting for unregister".to_string(),
                        ));
                    }
                }
            }
        };

        match timeout {
            Some(duration) => tokio::time::timeout(duration, fut)
                .await
                .map_err(|_| SessionError::Timeout("unregister_and_wait timed out".to_string()))?,
            None => fut.await,
        }
    }
}

/// Handle for managing a registration.
///
/// Registration lifecycle events are emitted through
/// [`UnifiedCoordinator::events`] and [`UnifiedCoordinator::events_for_session`].
/// This handle deliberately does not expose a separate event stream today,
/// because doing so cleanly would require a per-registration event bus split.
#[derive(Clone)]
pub struct RegistrationHandle {
    /// Session id backing this registration lifecycle.
    pub session_id: SessionId,
}

impl std::fmt::Debug for RegistrationHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RegistrationHandle")
            .field("session_id_present", &true)
            .finish()
    }
}

/// Coarse registration lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrationStatus {
    /// REGISTER has been sent and the registrar response is still pending.
    Registering,
    /// Registrar accepted the binding and the contact is currently active.
    Registered,
    /// REGISTER with `Expires: 0` has been sent and the registrar response is pending.
    Unregistering,
    /// No active binding is known for this registration handle.
    Unregistered,
    /// The most recent registration or refresh attempt failed.
    Failed,
}

/// Query result for a registration handle.
///
/// This is a snapshot of the current client-side registration lifecycle. It
/// combines rvoip-sip state with metadata learned from rvoip-sip-dialog REGISTER
/// responses.
#[derive(Clone)]
pub struct RegistrationInfo {
    /// Session id backing this registration lifecycle.
    pub session_id: SessionId,
    /// Coarse lifecycle status.
    pub status: RegistrationStatus,
    /// Registrar URI originally used for REGISTER.
    pub registrar: Option<String>,
    /// Contact URI currently associated with the registration.
    pub contact: Option<String>,
    /// Last expiry value rvoip-sip will request on refresh.
    pub expires_secs: Option<u32>,
    /// Duration until the currently scheduled automatic refresh.
    pub next_refresh_in: Option<Duration>,
    /// Number of retry attempts used by the current/last registration flow.
    pub retry_count: u32,
    /// Last failure summary, if the lifecycle is failed.
    pub last_failure: Option<String>,
    /// Expiry accepted by the registrar in the most recent successful 2xx.
    pub accepted_expires_secs: Option<u32>,
    /// Local time when the most recent successful registration completed.
    pub registered_at: Option<Instant>,
    /// Local time when automatic refresh is scheduled.
    pub next_refresh_at: Option<Instant>,
    /// Registrar-provided Service-Route URIs, if supplied.
    pub service_route: Option<Vec<String>>,
    /// Registrar-assigned public GRUU, if supplied.
    pub pub_gruu: Option<String>,
    /// Registrar-assigned temporary GRUU, if supplied.
    pub temp_gruu: Option<String>,
    /// Whether rvoip-sip-dialog currently has an RFC 5626 outbound flow monitor.
    pub outbound_flow_active: bool,
}

impl std::fmt::Debug for RegistrationInfo {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RegistrationInfo")
            .field("session_id_present", &true)
            .field("status", &self.status)
            .field("registrar_configured", &self.registrar.is_some())
            .field("contact_configured", &self.contact.is_some())
            .field("expires_secs", &self.expires_secs)
            .field("next_refresh_scheduled", &self.next_refresh_in.is_some())
            .field("retry_count", &self.retry_count)
            .field("last_failure_present", &self.last_failure.is_some())
            .field("accepted_expires_secs", &self.accepted_expires_secs)
            .field("registered", &self.registered_at.is_some())
            .field("next_refresh_at_present", &self.next_refresh_at.is_some())
            .field(
                "service_route_count",
                &self.service_route.as_ref().map_or(0, Vec::len),
            )
            .field("public_gruu_present", &self.pub_gruu.is_some())
            .field("temporary_gruu_present", &self.temp_gruu.is_some())
            .field("outbound_flow_active", &self.outbound_flow_active)
            .finish()
    }
}

/// Configuration for SIP registration.
///
/// Use [`Registration::new()`] for the common case where `from_uri` and
/// `contact_uri` are derived from the peer's [`Config`].
///
/// # Example
///
/// ```
/// use rvoip_sip::Registration;
///
/// let reg = Registration::new("sip:registrar.example.com", "alice", "secret123")
///     .expires(1800);
/// ```
#[derive(Clone)]
pub struct Registration {
    /// SIP URI of the registrar server (e.g. `sip:registrar.example.com`)
    pub registrar: String,
    /// Username for digest authentication
    pub username: String,
    /// Password for digest authentication
    pub password: String,
    /// Registration expiry in seconds (default: 3600)
    pub expires: u32,
    /// Override the From URI (defaults to the peer's local_uri)
    pub from_uri: Option<String>,
    /// Override the Contact URI (defaults to the peer's local_uri)
    pub contact_uri: Option<String>,
}

impl std::fmt::Debug for Registration {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Registration")
            .field("registrar_configured", &!self.registrar.is_empty())
            .field("username_configured", &!self.username.is_empty())
            .field("password_configured", &!self.password.is_empty())
            .field("expires", &self.expires)
            .field("from_uri_configured", &self.from_uri.is_some())
            .field("contact_uri_configured", &self.contact_uri.is_some())
            .finish()
    }
}

impl Registration {
    /// Create a registration with the minimum required fields.
    ///
    /// `from_uri` and `contact_uri` will be derived from the peer's config.
    ///
    /// # Examples
    ///
    /// ```
    /// use rvoip_sip::Registration;
    ///
    /// let reg = Registration::new("sip:registrar.example.com", "alice", "secret");
    /// assert_eq!(reg.expires, 3600);
    /// ```
    pub fn new(
        registrar: impl Into<String>,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        Self {
            registrar: registrar.into(),
            username: username.into(),
            password: password.into(),
            expires: 3600,
            from_uri: None,
            contact_uri: None,
        }
    }

    /// Set the registration expiry in seconds (default: 3600).
    ///
    /// # Examples
    ///
    /// ```
    /// use rvoip_sip::Registration;
    ///
    /// let reg = Registration::new("sip:registrar.example.com", "alice", "secret")
    ///     .expires(600);
    /// assert_eq!(reg.expires, 600);
    /// ```
    pub fn expires(mut self, secs: u32) -> Self {
        self.expires = secs;
        self
    }

    /// Override the From URI (defaults to the peer's local URI).
    ///
    /// # Examples
    ///
    /// ```
    /// use rvoip_sip::Registration;
    ///
    /// let reg = Registration::new("sip:registrar.example.com", "alice", "secret")
    ///     .from_uri("sip:alice@example.com");
    /// assert_eq!(reg.from_uri.as_deref(), Some("sip:alice@example.com"));
    /// ```
    pub fn from_uri(mut self, uri: impl Into<String>) -> Self {
        self.from_uri = Some(uri.into());
        self
    }

    /// Override the Contact URI (defaults to the peer's local URI).
    ///
    /// # Examples
    ///
    /// ```
    /// use rvoip_sip::Registration;
    ///
    /// let reg = Registration::new("sip:registrar.example.com", "alice", "secret")
    ///     .contact_uri("sip:alice@192.168.1.50:5060");
    /// assert_eq!(reg.contact_uri.as_deref(), Some("sip:alice@192.168.1.50:5060"));
    /// ```
    pub fn contact_uri(mut self, uri: impl Into<String>) -> Self {
        self.contact_uri = Some(uri.into());
        self
    }
}
