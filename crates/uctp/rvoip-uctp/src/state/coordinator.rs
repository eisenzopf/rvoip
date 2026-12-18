//! `UctpCoordinator` — per-peer driver that routes inbound envelopes to
//! per-Session / per-Connection machines and emits coordinator events.
//!
//! See `UCTP_IMPLEMENTATION_PLAN.md` §3.5 for the full design (shutdown
//! choreography, backpressure policy, observability spans).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use parking_lot::Mutex;
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;
use tracing::{debug, debug_span, info, info_span, instrument, warn, Instrument};

use crate::substrate::correlation::Pending;

use crate::envelope::UctpEnvelope;
use crate::errors::{Result, UctpError};
use crate::ids::{ConnectionId, CorrelationIdDiagnostic, EnvelopeId, SessionId};
use crate::payloads;
use crate::types::MessageType;
use rvoip_auth_core::{
    ensure_principal_active, AuthenticatedPrincipal, BearerAuthError, BearerValidator,
};
use rvoip_core::capability::{
    negotiate_streams, CapabilityDescriptor, CodecInfo, NegotiationOutcome, StreamOffer,
};
use rvoip_core::identity::IdentityAssurance;

use super::connection::{ConnectionInput, ConnectionMachine};
use super::events::{
    ConversationClosedReply, ConversationListReply, ConversationOpenedReply, UctpSessionEvent,
};
use super::session::{SessionInput, SessionMachine};
use super::subscription::{
    rejecting_handler, PeerResourceBindings, ResourceBindingError, SubscriptionHandler,
    SubscriptionOutcome,
};

/// Substrate transport name used for the `transport` metric/span label.
/// One coordinator instance per peer connection; the adapter that owns
/// the substrate sets this at construction.
pub type TransportLabel = &'static str;

/// Channel capacities per design doc §3.5 / §4.4.
pub const ENVELOPE_CHANNEL_CAP: usize = 256;

/// Default soft timeout for outbound signaling sends. If `out_tx.send`
/// is pending for longer than this, the writer is treated as wedged
/// and the coordinator triggers its shutdown choreography (design doc
/// §3.5). Production deployments on slow/embedded hosts may want to
/// raise this — pass a [`UctpCoordinatorCaps`] with a different
/// `signaling_send_timeout` to [`UctpCoordinator::start_full_with_caps`].
pub const SIGNALING_SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// Default bound on one installed
/// [`ApplicationHandler`](crate::application::ApplicationHandler) call.
/// Handlers run inline on the per-peer driver, so a host handler that never
/// completes would otherwise stall that peer's signaling. On expiry the
/// handler future is dropped and the peer receives
/// `error 504 transient/application-handler-timeout`. Override via
/// [`UctpCoordinatorCaps::application_handler_timeout`].
pub const APPLICATION_HANDLER_TIMEOUT: Duration = Duration::from_secs(5);

/// Default per-peer Session cap. A coordinator that has more than this
/// many `Inviting`/`Active`/`Ending` sessions refuses further
/// `session.invite` envelopes with `error 429 too-many-sessions`. v0.x
/// D1 — protects the coordinator's `sessions` `DashMap` from
/// unauthenticated- or runaway-peer flooding. 32 is generous for
/// realistic call-center / mesh-conferencing workloads; deployments
/// with extreme N-party rooms can override via
/// [`UctpCoordinatorCaps`].
pub const MAX_SESSIONS_PER_PEER: usize = 32;

/// Default maximum number of live connection state machines owned by one
/// authenticated peer. A single Session may legitimately contain several
/// Connections, so this is deliberately larger than the Session cap.
pub const MAX_CONNECTIONS_PER_PEER: usize = 64;

/// Default maximum number of streams accepted in one `connection.offer`.
/// This bounds negotiation work and the pending publisher set before media
/// resources are allocated.
pub const MAX_STREAMS_PER_CONNECTION: usize = 16;

/// Default replay window for secure coordinators. UCTP runs over reliable
/// transports, so replaying the same envelope ID is never required for packet
/// recovery and must not repeat a state-changing command.
pub const DEFAULT_REPLAY_WINDOW: Duration = Duration::from_secs(5 * 60);

/// Scope required for call/session and connection-control commands.
pub const UCTP_SESSION_SCOPE: &str = "uctp:session";
/// Scope required for application DataMessage and DTMF commands.
pub const UCTP_DATA_SCOPE: &str = "uctp:data";
/// Scope required for stream subscription changes.
pub const UCTP_SUBSCRIBE_SCOPE: &str = "uctp:subscribe";
/// Restriction carried by subscriber-only credentials.
///
/// Unlike the command scopes above, this is a negative capability: its exact
/// presence prevents the peer from offering a stream that could publish media
/// into the Session. A wildcard scope does not imply this restriction.
pub const UCTP_RECEIVE_ONLY_SCOPE: &str = "uctp:receive-only";

/// Per-envelope authorization policy evaluated after authentication and
/// before correlation delivery or command dispatch.
#[derive(Clone, Default)]
pub struct UctpScopePolicy {
    required: HashMap<MessageType, String>,
}

impl std::fmt::Debug for UctpScopePolicy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("UctpScopePolicy")
            .field("required_scope_count", &self.required.len())
            .finish()
    }
}

/// Aggregate-safe resource view for diagnostics and leak tests.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct UctpResourceSnapshot {
    /// Live Session state machines.
    pub sessions: usize,
    /// Live Connection state machines.
    pub connections: usize,
    /// Correlated-response waiters.
    pub pending_replies: usize,
    /// Whether the peer currently owns an active authenticated principal.
    pub authenticated: bool,
}

impl UctpScopePolicy {
    /// Production-oriented policy for the currently implemented inbound
    /// command surface. Authentication and forward-compatible unknown types
    /// remain outside this table.
    pub fn secure_defaults() -> Self {
        let mut policy = Self::default();
        for message_type in [
            MessageType::SessionInvite,
            MessageType::SessionAccept,
            MessageType::SessionCancel,
            MessageType::SessionReject,
            MessageType::SessionEnd,
            MessageType::ConnectionOffer,
            MessageType::ConnectionAnswer,
            MessageType::ConnectionReady,
            MessageType::ConnectionUpdate,
            MessageType::ConnectionEnd,
            MessageType::ConnectionQuality,
            MessageType::IdentityStepUpResponse,
            MessageType::ConversationCreate,
            MessageType::ConversationList,
            MessageType::ConversationClose,
        ] {
            policy = policy.with_required_scope(message_type, UCTP_SESSION_SCOPE);
        }
        for message_type in [MessageType::DtmfSend, MessageType::MessageSend] {
            policy = policy.with_required_scope(message_type, UCTP_DATA_SCOPE);
        }
        for message_type in [MessageType::StreamSubscribe, MessageType::StreamUnsubscribe] {
            policy = policy.with_required_scope(message_type, UCTP_SUBSCRIBE_SCOPE);
        }
        policy
    }

    /// Require `scope` before dispatching `message_type`.
    pub fn with_required_scope(
        mut self,
        message_type: MessageType,
        scope: impl Into<String>,
    ) -> Self {
        self.required.insert(message_type, scope.into());
        self
    }

    /// Required scope for an inbound envelope type, if any.
    pub fn required_scope(&self, message_type: &MessageType) -> Option<&str> {
        self.required.get(message_type).map(String::as_str)
    }

    /// Whether this policy performs no command-level scope checks.
    pub fn is_empty(&self) -> bool {
        self.required.is_empty()
    }
}

/// Per-peer resource caps for a [`UctpCoordinator`] instance. Exposed
/// via [`UctpCoordinator::start_full_with_caps`] for adapters that
/// want non-default tuning. All fields have bounded secure defaults, so callers
/// that don't care can keep using the existing `start` /
/// `start_full` entry points.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct UctpCoordinatorCaps {
    /// Soft timeout for outbound signaling sends. See [`SIGNALING_SEND_TIMEOUT`].
    pub signaling_send_timeout: Duration,
    /// Deadline for transport setup and the initial authenticated principal.
    pub authentication_deadline: Duration,
    /// Maximum Sessions per peer. Excess invites get `error 429`. See
    /// [`MAX_SESSIONS_PER_PEER`].
    pub max_sessions_per_peer: usize,
    /// Maximum live Connection machines for this peer.
    pub max_connections_per_peer: usize,
    /// Maximum streams accepted in any single Connection offer.
    pub max_streams_per_connection: usize,
    /// P7 — envelope-id replay protection window. `Some(ttl)` enables
    /// the [`rvoip_core::signing::ReplayCache`] gate on dispatch;
    /// `None` disables it for explicit legacy/development configurations.
    /// The default is [`DEFAULT_REPLAY_WINDOW`].
    pub replay_protection: Option<Duration>,
    /// Scope requirements for authenticated inbound commands.
    pub scope_policy: UctpScopePolicy,
    /// Upper bound on one application-profile handler call. See
    /// [`APPLICATION_HANDLER_TIMEOUT`].
    pub application_handler_timeout: Duration,
    /// Maximum application-profile handler calls that may run concurrently on
    /// one connection. `1` (default) keeps the historical inline behaviour:
    /// the handler runs on the peer's signaling driver, so a command that
    /// replies only when its effect completes (a speech that replies at the
    /// end of playback) blocks every later command of the same connection.
    ///
    /// Above `1` each handler runs on its own task and sends its single reply
    /// when it completes, so a cancellation command is dispatched while the
    /// first is still pending. In-flight calls are bounded by this value: a
    /// request that arrives with every slot taken gets
    /// `error 429 transient/application-handler-busy` instead of being queued
    /// behind a long-running handler.
    pub application_handler_concurrency: usize,
    /// Reachability idle timeout. `Some(t)`: once the authenticated peer has
    /// sent nothing (no envelope, no `auth.keepalive`) for `t`, the
    /// coordinator emits [`UctpSessionEvent::ReachabilityChanged`] with
    /// `reachable: false`, and again with `reachable: true` when the peer is
    /// heard from. The transport is not closed. `None` (default) disables the
    /// check; [`UctpCoordinator::last_seen`] is tracked either way.
    pub keepalive_idle_timeout: Option<Duration>,
    /// Where issued `session_token`s are recorded so a reconnecting client
    /// can resume with `auth.response { method: "session-resume" }`. Share
    /// one store across every peer of an adapter. `None` (default) refuses
    /// `session-resume`. See [`crate::session_token`].
    pub session_token_store: Option<Arc<dyn crate::session_token::SessionTokenStore>>,
    /// Require every peer transport connection to have presented a TLS
    /// client certificate. Enforced by the QUIC, WebTransport and WebSocket
    /// adapters when a connection is accepted, before any UCTP envelope is
    /// read; connections without one are closed. Certificate verification
    /// itself happens in the TLS handshake, so the server TLS config must
    /// request client certificates (see
    /// [`crate::substrate::server_config_requiring_client_certificates`]).
    /// `false` (default) leaves transport acceptance unchanged.
    pub require_client_certificate: bool,
}

impl Default for UctpCoordinatorCaps {
    fn default() -> Self {
        Self {
            signaling_send_timeout: SIGNALING_SEND_TIMEOUT,
            authentication_deadline: super::DEFAULT_AUTHENTICATION_DEADLINE,
            max_sessions_per_peer: MAX_SESSIONS_PER_PEER,
            max_connections_per_peer: MAX_CONNECTIONS_PER_PEER,
            max_streams_per_connection: MAX_STREAMS_PER_CONNECTION,
            replay_protection: Some(DEFAULT_REPLAY_WINDOW),
            scope_policy: UctpScopePolicy::secure_defaults(),
            application_handler_timeout: APPLICATION_HANDLER_TIMEOUT,
            application_handler_concurrency: 1,
            keepalive_idle_timeout: None,
            session_token_store: None,
            require_client_certificate: false,
        }
    }
}

impl UctpCoordinatorCaps {
    /// P7 — enable envelope replay protection with the given TTL.
    /// CONVERSATION_PROTOCOL.md §5.5 recommends 5 minutes.
    pub fn with_replay_protection(mut self, ttl: Duration) -> Self {
        self.replay_protection = Some(ttl);
        self
    }

    /// Explicit compatibility mode for trusted development peers. Production
    /// adapters should retain [`Default`] instead.
    pub fn legacy_permissive() -> Self {
        Self {
            replay_protection: None,
            scope_policy: UctpScopePolicy::default(),
            ..Self::default()
        }
    }

    /// Enable the reachability idle check. See
    /// [`Self::keepalive_idle_timeout`].
    pub fn with_keepalive_idle_timeout(mut self, timeout: Duration) -> Self {
        self.keepalive_idle_timeout = Some(timeout);
        self
    }

    /// Record issued session tokens in `store` and accept
    /// `session-resume`. See [`Self::session_token_store`].
    pub fn with_session_token_store(
        mut self,
        store: Arc<dyn crate::session_token::SessionTokenStore>,
    ) -> Self {
        self.session_token_store = Some(store);
        self
    }

    /// Require a TLS client certificate on every peer connection. See
    /// [`Self::require_client_certificate`].
    pub fn with_client_certificate_required(mut self, required: bool) -> Self {
        self.require_client_certificate = required;
        self
    }

    /// Replace the command-level authorization policy.
    pub fn with_scope_policy(mut self, policy: UctpScopePolicy) -> Self {
        self.scope_policy = policy;
        self
    }
}

/// Per-peer auth state tracked on the coordinator. Every envelope other
/// than `auth.hello` / `auth.response` (and unknown types, which are
/// silently dropped) requires `Authenticated`; `Unauthenticated` peers
/// get `error 401 auth/unauthenticated`.
///
/// With the v0 `bearer_stub` validator this is mostly cosmetic — any
/// non-empty token authenticates. The gating exists so the day real
/// DPoP / JWT / AAuth validators land in `auth-core`, the wire flow
/// already refuses session/connection envelopes from peers that haven't
/// completed the `auth.hello → auth.response → auth.session` handshake.
/// See plan §7 / G1.
#[derive(Clone)]
enum PeerAuthState {
    Unauthenticated,
    Authenticated {
        identity_id: String,
        participant_id: String,
        /// Captured at auth time so a future assurance-gated check
        /// (e.g. `require_authenticated_at_least(AAL2)`) can consult it
        /// without re-issuing an `auth.refresh`. Today's
        /// `require_authenticated` only checks variant presence, so the
        /// field is intentionally retained but unread.
        #[allow(dead_code)]
        assurance: IdentityAssurance,
        principal: AuthenticatedPrincipal,
        /// The `session_token` issued in the latest `auth.session`. An
        /// `auth.keepalive` must present it.
        session_token: String,
    },
}

/// Bookkeeping for [`UctpCoordinator::allocate_stream_local_id`].
#[derive(Default)]
struct AdapterStreamLocalIds {
    outstanding: std::collections::HashSet<u16>,
    released: Vec<u16>,
}

/// Liveness of the authenticated peer, refreshed by every authenticated
/// inbound envelope and by `auth.keepalive`.
#[derive(Clone, Copy, Debug)]
struct Reachability {
    last_seen: Option<Instant>,
    reachable: bool,
}

impl std::fmt::Debug for PeerAuthState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unauthenticated => formatter.write_str("PeerAuthState::Unauthenticated"),
            Self::Authenticated {
                identity_id,
                participant_id,
                assurance,
                principal,
                ..
            } => formatter
                .debug_struct("PeerAuthState::Authenticated")
                .field("identity_present", &!identity_id.is_empty())
                .field("participant_present", &!participant_id.is_empty())
                .field("assurance", &assurance.kind())
                .field("principal_present", &!principal.subject.is_empty())
                .finish(),
        }
    }
}

pub struct UctpCoordinator {
    transport: TransportLabel,
    sessions: Arc<DashMap<SessionId, Mutex<SessionMachine>>>,
    connections: Arc<DashMap<ConnectionId, Mutex<ConnectionMachine>>>,
    /// Authoritative Session ownership for every wire Connection ID. This
    /// prevents a peer from reusing a valid connid under another sid.
    connection_sessions: Arc<DashMap<ConnectionId, SessionId>>,
    /// Wall-clock start of each session.invite handler — used by the
    /// handshake-duration histogram (design doc §3.9).
    handshake_started: Arc<DashMap<SessionId, Instant>>,
    out_tx: mpsc::Sender<UctpEnvelope>,
    events_tx: mpsc::Sender<UctpSessionEvent>,
    cancel: CancellationToken,
    bearer: Arc<dyn BearerValidator>,
    /// Local capability descriptor used to run `negotiate_streams` against
    /// incoming `connection.offer` payloads. Spec §11.2 488 fires when the
    /// offer's `streams_offered[*].codec_preferences` and this descriptor's
    /// `audio_codecs`/`video_codecs` have no overlap.
    local_descriptor: Arc<CapabilityDescriptor>,
    /// Outstanding correlated-response waiters. Drained on shutdown so
    /// any awaiting `Pending::wait_for` resolves with `SubstrateError::Closed`
    /// rather than hanging until its TTL.
    pending: Arc<Pending>,
    /// Multi-party subscription handler (v0.x MP2). Adapters that want
    /// real routing inject an [`OrchestratorSubscriptionHandler`]
    /// (or similar) at construction. Default [`RejectingHandler`]
    /// preserves the legacy v0 503 reject.
    subscription_handler: Arc<dyn SubscriptionHandler>,
    /// Optional authenticated wire-to-core resource authority shared with the
    /// substrate event pump. It is installed before ingress starts so Session
    /// authorization occurs in the coordinator before state/event commit.
    resource_bindings: OnceLock<Arc<PeerResourceBindings>>,
    application_handler: OnceLock<Arc<dyn crate::application::ApplicationHandler>>,
    /// Bounds concurrent application handlers when
    /// [`UctpCoordinatorCaps::application_handler_concurrency`] is above 1.
    application_handler_slots: std::sync::OnceLock<Arc<tokio::sync::Semaphore>>,
    /// QUIC/WebTransport set this before accepting traffic so negotiated
    /// Streams are bound by the adapter's peer-scoped media router before any
    /// `stream.opened` envelope is emitted. Other substrates use the
    /// coordinator's peer-global fallback allocator.
    external_media_binding: AtomicBool,
    /// Monotonic peer-lifetime fallback allocator. Stored as u32 so 65,535 can
    /// be issued once and the next request reports exhaustion without wrap.
    next_stream_local_id: Mutex<u32>,
    /// Every local ID ever announced during this physical peer lifetime.
    /// Entries intentionally survive Connection teardown so delayed datagrams
    /// can never target a newly rebound Stream.
    announced_stream_local_ids: Mutex<HashMap<u16, ConnectionId>>,
    /// Ids handed out by [`Self::allocate_stream_local_id`] that are still
    /// held, and those given back unused with
    /// [`Self::release_stream_local_id`], which are handed out again first.
    adapter_stream_local_ids: Mutex<AdapterStreamLocalIds>,
    /// Per-peer auth state (plan §7 G1). Transitions
    /// `Unauthenticated → Authenticated { .. }` in [`handle_auth_response`]
    /// on a successful bearer validation; consulted by every non-auth
    /// envelope dispatch to refuse traffic from un-authed peers with
    /// `error 401 auth/unauthenticated`.
    peer_auth: Arc<Mutex<PeerAuthState>>,
    reachability: Mutex<Reachability>,
    /// Per-coordinator resource caps. Set at construction via
    /// [`Self::start_full_with_caps`]; defaults from
    /// [`UctpCoordinatorCaps::default`] for the legacy entry points.
    /// Plan D1 / D2.
    caps: UctpCoordinatorCaps,
    /// P7 — envelope-id replay cache. `Some` when
    /// `caps.replay_protection` was set at construction. Inbound
    /// `dispatch_inner` rejects duplicate `env.id` within the cache
    /// TTL with an `error 401 auth/replay` envelope.
    replay_cache: Option<Arc<rvoip_core::signing::ReplayCache>>,
    /// Tiny bounded cache used only before authentication for the two auth
    /// handshake message types. Keeping it separate prevents many idle peers
    /// from multiplying the larger authenticated replay budget.
    preauth_replay_cache: Option<Arc<rvoip_core::signing::ReplayCache>>,
    /// Optional AAuth validator (gap plan §5.1). When `Some`, an
    /// `auth.response` envelope with `method == "aauth"` is routed
    /// here instead of the standard `bearer` validator. When `None`,
    /// `aauth` requests are rejected with `401 auth/aauth-not-configured`.
    aauth: Option<Arc<rvoip_auth_core::AAuthValidator>>,
    /// Optional RFC 9421 inline-signature verifier (gap plan §5.2 v1
    /// punch list). When `Some`, the dispatch gate runs every signed
    /// envelope through this verifier and rejects on failure; if
    /// `sig_policy.requires(env.msg_type)` and `env.signature` is
    /// `None`, the envelope is rejected with `401-1 signature-required`.
    sig_verifier: Option<Arc<rvoip_auth_core::sig9421::Sig9421Verifier>>,
    sig_verification_context: Option<rvoip_auth_core::sig9421::SignatureVerificationContext>,
    /// Per-deployment policy for which `MessageType`s mandate a
    /// signature when `sig_verifier` is wired. Defaults to empty
    /// (opportunistic verification only).
    sig_policy: Option<super::Sig9421Policy>,
    shutdown_started: AtomicBool,
    shutdown_complete: AtomicBool,
    shutdown_notify: Notify,
    driver_complete: AtomicBool,
    driver_notify: Notify,
    driver_abort: Mutex<Option<tokio::task::AbortHandle>>,
}

/// Default permissive v0 descriptor — supports the codecs every v0 demo
/// path exercises (Opus 48 kHz mono plus PCMU/PCMA 8 kHz mono). Adapters that
/// want stricter negotiation should call [`UctpCoordinator::start_with_descriptor`]
/// with their own descriptor.
pub fn default_v0_descriptor() -> CapabilityDescriptor {
    CapabilityDescriptor {
        // Advertised capabilities, not a negotiation result, so none of them
        // names a payload type. The one the session settles on is reported by
        // whichever transport does the negotiating.
        audio_codecs: vec![
            CodecInfo {
                name: "opus".into(),
                clock_rate_hz: 48_000,
                channels: 1,
                fmtp: None,
                payload_type: None,
            },
            CodecInfo {
                name: "g.711-mu".into(),
                clock_rate_hz: 8_000,
                channels: 1,
                fmtp: None,
                payload_type: None,
            },
            CodecInfo {
                name: "g.711-a".into(),
                clock_rate_hz: 8_000,
                channels: 1,
                fmtp: None,
                payload_type: None,
            },
        ],
        ..Default::default()
    }
}

impl UctpCoordinator {
    /// Spawn the coordinator driver task.
    ///
    /// - `in_rx` — inbound envelopes from the substrate reader.
    /// - `out_tx` — outbound envelopes to the substrate writer.
    /// - `events_tx` — coordinator events to the adapter.
    /// - `bearer` — bearer validator (use [`rvoip_auth_core::bearer_stub`] in v0).
    /// - `transport` — `"quic"` or `"webtransport"` (used as a metrics
    ///   label so per-transport regressions are visible).
    pub fn start(
        transport: TransportLabel,
        in_rx: mpsc::Receiver<UctpEnvelope>,
        out_tx: mpsc::Sender<UctpEnvelope>,
        events_tx: mpsc::Sender<UctpSessionEvent>,
        bearer: Arc<dyn BearerValidator>,
    ) -> Arc<Self> {
        Self::start_with_descriptor(
            transport,
            in_rx,
            out_tx,
            events_tx,
            bearer,
            Arc::new(default_v0_descriptor()),
        )
    }

    /// Spawn the coordinator driver task with an explicit local
    /// capability descriptor.
    ///
    /// The descriptor is consulted by `handle_connection_offer` to run the
    /// CONVERSATION_PROTOCOL.md §8.1 negotiation; on disjoint codec sets
    /// the coordinator emits `error 488 incompatible-capabilities` and
    /// does not create a Connection machine (plan §3.5).
    pub fn start_with_descriptor(
        transport: TransportLabel,
        in_rx: mpsc::Receiver<UctpEnvelope>,
        out_tx: mpsc::Sender<UctpEnvelope>,
        events_tx: mpsc::Sender<UctpSessionEvent>,
        bearer: Arc<dyn BearerValidator>,
        local_descriptor: Arc<CapabilityDescriptor>,
    ) -> Arc<Self> {
        Self::start_full(
            transport,
            in_rx,
            out_tx,
            events_tx,
            bearer,
            local_descriptor,
            rejecting_handler(),
        )
    }

    /// Spawn the coordinator with full configuration including a
    /// [`SubscriptionHandler`] for multi-party routing (v0.x MP2).
    ///
    /// Adapters that want to honor `stream.subscribe` envelopes inject
    /// an orchestrator-backed handler here; otherwise the
    /// `RejectingHandler` keeps the legacy 503 reject.
    pub fn start_full(
        transport: TransportLabel,
        in_rx: mpsc::Receiver<UctpEnvelope>,
        out_tx: mpsc::Sender<UctpEnvelope>,
        events_tx: mpsc::Sender<UctpSessionEvent>,
        bearer: Arc<dyn BearerValidator>,
        local_descriptor: Arc<CapabilityDescriptor>,
        subscription_handler: Arc<dyn SubscriptionHandler>,
    ) -> Arc<Self> {
        Self::start_full_with_caps(
            transport,
            in_rx,
            out_tx,
            events_tx,
            bearer,
            local_descriptor,
            subscription_handler,
            UctpCoordinatorCaps::default(),
        )
    }

    /// Spawn the coordinator with full configuration plus per-peer
    /// resource caps (plan D1 / D2). Adapters that want non-default
    /// tuning — slower hosts that need a longer signaling send
    /// timeout, or N-party rooms that exceed the default session
    /// cap — go through this entry point. Other callers should use
    /// [`Self::start_full`] which delegates here with defaults.
    pub fn start_full_with_caps(
        transport: TransportLabel,
        in_rx: mpsc::Receiver<UctpEnvelope>,
        out_tx: mpsc::Sender<UctpEnvelope>,
        events_tx: mpsc::Sender<UctpSessionEvent>,
        bearer: Arc<dyn BearerValidator>,
        local_descriptor: Arc<CapabilityDescriptor>,
        subscription_handler: Arc<dyn SubscriptionHandler>,
        caps: UctpCoordinatorCaps,
    ) -> Arc<Self> {
        let cancel = CancellationToken::new();
        let coord = Arc::new(Self {
            transport,
            sessions: Arc::new(DashMap::new()),
            connections: Arc::new(DashMap::new()),
            connection_sessions: Arc::new(DashMap::new()),
            handshake_started: Arc::new(DashMap::new()),
            out_tx,
            events_tx,
            cancel,
            bearer,
            local_descriptor,
            pending: Arc::new(Pending::new()),
            subscription_handler,
            resource_bindings: OnceLock::new(),
            application_handler: OnceLock::new(),
            application_handler_slots: std::sync::OnceLock::new(),
            external_media_binding: AtomicBool::new(false),
            next_stream_local_id: Mutex::new(1),
            announced_stream_local_ids: Mutex::new(HashMap::new()),
            adapter_stream_local_ids: Mutex::new(AdapterStreamLocalIds::default()),
            peer_auth: Arc::new(Mutex::new(PeerAuthState::Unauthenticated)),
            reachability: Mutex::new(Reachability {
                last_seen: None,
                reachable: false,
            }),
            replay_cache: caps
                .replay_protection
                .map(|ttl| Arc::new(rvoip_core::signing::ReplayCache::new(ttl))),
            preauth_replay_cache: caps
                .replay_protection
                .map(|ttl| Arc::new(rvoip_core::signing::ReplayCache::with_capacity(ttl, 8))),
            caps,
            aauth: None,
            sig_verifier: None,
            sig_verification_context: None,
            sig_policy: None,
            shutdown_started: AtomicBool::new(false),
            shutdown_complete: AtomicBool::new(false),
            shutdown_notify: Notify::new(),
            driver_complete: AtomicBool::new(false),
            driver_notify: Notify::new(),
            driver_abort: Mutex::new(None),
        });

        coord.spawn_driver(in_rx);

        coord
    }

    /// Shared `Pending` map for envelope-id correlation. Substrate code
    /// that needs to await a typed response (DPoP step-up, message.history,
    /// etc.) registers with this map; the driver's inbound path delivers
    /// matched responses via `Pending::deliver`. Drained on `shutdown()`.
    pub fn pending(&self) -> Arc<Pending> {
        Arc::clone(&self.pending)
    }

    /// Reserve one more peer-local `stream_local_id` from this coordinator's
    /// counter, for a Stream the adapter opens itself (for example a
    /// subscriber Stream on a substrate without a datagram media router).
    ///
    /// The value never repeats on this peer and never collides with ids the
    /// coordinator assigns to negotiated Streams. Coordinators whose media
    /// ids come from an external binder (`BindMediaStreams`) must not use
    /// this; they get [`UctpError::InvalidStreamBinding`].
    pub fn allocate_stream_local_id(&self) -> Result<u16> {
        if self.external_media_binding.load(Ordering::Acquire) {
            return Err(UctpError::InvalidStreamBinding("external-media-binding"));
        }
        let mut held = self.adapter_stream_local_ids.lock();
        let local_id = match held.released.pop() {
            Some(local_id) => local_id,
            None => self
                .allocate_peer_stream_local_ids(1)?
                .pop()
                .ok_or(UctpError::StreamHandleExhausted)?,
        };
        held.outstanding.insert(local_id);
        Ok(local_id)
    }

    /// Give back an id from [`Self::allocate_stream_local_id`] that was
    /// never sent to the peer, so the next allocation reuses it.
    ///
    /// Only call this when no envelope carrying `local_id` went on the wire:
    /// an id the peer has seen must not be reused. Ids this method did not
    /// hand out, and ids already released, are ignored.
    pub fn release_stream_local_id(&self, local_id: u16) {
        let mut held = self.adapter_stream_local_ids.lock();
        if held.outstanding.remove(&local_id) {
            held.released.push(local_id);
        }
    }

    /// Install the peer's authenticated wire-to-core resource authority.
    ///
    /// Substrates must call this immediately after construction and before
    /// forwarding inbound envelopes. A late installation adopts the already
    /// retained principal first; repeated installation is rejected so the
    /// authorization boundary cannot change during one physical peer.
    pub fn set_resource_bindings(
        &self,
        bindings: Arc<PeerResourceBindings>,
    ) -> std::result::Result<(), ResourceBindingError> {
        if let Some(principal) = self.authenticated_principal() {
            bindings.authenticate(principal)?;
        }
        self.resource_bindings
            .set(bindings)
            .map_err(|_| ResourceBindingError::unavailable("resource-bindings-already-installed"))
    }

    /// Require the owning substrate to bind negotiated media through
    /// [`UctpSessionEvent::BindMediaStreams`] before announcement.
    ///
    /// Adapters call this immediately after construction and before feeding
    /// the coordinator any inbound envelopes.
    pub fn enable_external_media_binding(&self) {
        self.external_media_binding.store(true, Ordering::Release);
    }

    /// Variant of [`Self::start_full_with_caps`] that also wires an
    /// AAuth validator (gap plan §5.1). With this set, an inbound
    /// `auth.response` envelope with `method == "aauth"` is routed
    /// to the AAuth validator (`subject_token = payload.credential`,
    /// `actor_token = payload.actor_token`). Other methods still go
    /// through the standard `bearer` validator.
    #[allow(clippy::too_many_arguments)]
    pub fn start_full_with_aauth(
        transport: TransportLabel,
        in_rx: mpsc::Receiver<UctpEnvelope>,
        out_tx: mpsc::Sender<UctpEnvelope>,
        events_tx: mpsc::Sender<UctpSessionEvent>,
        bearer: Arc<dyn BearerValidator>,
        aauth: Arc<rvoip_auth_core::AAuthValidator>,
        local_descriptor: Arc<CapabilityDescriptor>,
        subscription_handler: Arc<dyn SubscriptionHandler>,
        caps: UctpCoordinatorCaps,
    ) -> Arc<Self> {
        let cancel = CancellationToken::new();
        let coord = Arc::new(Self {
            transport,
            sessions: Arc::new(DashMap::new()),
            connections: Arc::new(DashMap::new()),
            connection_sessions: Arc::new(DashMap::new()),
            handshake_started: Arc::new(DashMap::new()),
            out_tx,
            events_tx,
            cancel,
            bearer,
            local_descriptor,
            pending: Arc::new(Pending::new()),
            subscription_handler,
            resource_bindings: OnceLock::new(),
            application_handler: OnceLock::new(),
            application_handler_slots: std::sync::OnceLock::new(),
            external_media_binding: AtomicBool::new(false),
            next_stream_local_id: Mutex::new(1),
            announced_stream_local_ids: Mutex::new(HashMap::new()),
            adapter_stream_local_ids: Mutex::new(AdapterStreamLocalIds::default()),
            peer_auth: Arc::new(Mutex::new(PeerAuthState::Unauthenticated)),
            reachability: Mutex::new(Reachability {
                last_seen: None,
                reachable: false,
            }),
            replay_cache: caps
                .replay_protection
                .map(|ttl| Arc::new(rvoip_core::signing::ReplayCache::new(ttl))),
            preauth_replay_cache: caps
                .replay_protection
                .map(|ttl| Arc::new(rvoip_core::signing::ReplayCache::with_capacity(ttl, 8))),
            caps,
            aauth: Some(aauth),
            sig_verifier: None,
            sig_verification_context: None,
            sig_policy: None,
            shutdown_started: AtomicBool::new(false),
            shutdown_complete: AtomicBool::new(false),
            shutdown_notify: Notify::new(),
            driver_complete: AtomicBool::new(false),
            driver_notify: Notify::new(),
            driver_abort: Mutex::new(None),
        });
        coord.spawn_driver(in_rx);
        coord
    }

    /// Gap plan §5.2 v1 punch list — variant of
    /// [`Self::start_full_with_caps`] that also wires an RFC 9421
    /// inline-signature verifier plus a policy describing which
    /// envelope types require a signature. Envelopes that carry a
    /// `signature` field are always verified; envelopes without one
    /// pass through unless `policy.requires(env.msg_type)` is true,
    /// in which case the dispatch gate emits
    /// `error 401-1 signature-required`.
    ///
    /// Deployments that want signature enforcement opt in via this
    /// entry point. Default constructors leave both fields `None`,
    /// preserving the pre-v1 behavior.
    #[allow(clippy::too_many_arguments)]
    pub fn start_full_with_sig9421(
        transport: TransportLabel,
        in_rx: mpsc::Receiver<UctpEnvelope>,
        out_tx: mpsc::Sender<UctpEnvelope>,
        events_tx: mpsc::Sender<UctpSessionEvent>,
        bearer: Arc<dyn BearerValidator>,
        sig_verifier: Arc<rvoip_auth_core::sig9421::Sig9421Verifier>,
        sig_policy: super::Sig9421Policy,
        local_descriptor: Arc<CapabilityDescriptor>,
        subscription_handler: Arc<dyn SubscriptionHandler>,
        caps: UctpCoordinatorCaps,
    ) -> Arc<Self> {
        Self::start_full_with_sig9421_context(
            transport,
            in_rx,
            out_tx,
            events_tx,
            bearer,
            sig_verifier,
            sig_policy,
            None,
            local_descriptor,
            subscription_handler,
            caps,
        )
    }

    /// Context-bound RFC 9421 constructor for multi-tenant production
    /// deployments. Key resolution and replay identity are scoped to this
    /// authenticated tenant/issuer pair.
    #[allow(clippy::too_many_arguments)]
    pub fn start_full_with_sig9421_context(
        transport: TransportLabel,
        in_rx: mpsc::Receiver<UctpEnvelope>,
        out_tx: mpsc::Sender<UctpEnvelope>,
        events_tx: mpsc::Sender<UctpSessionEvent>,
        bearer: Arc<dyn BearerValidator>,
        sig_verifier: Arc<rvoip_auth_core::sig9421::Sig9421Verifier>,
        sig_policy: super::Sig9421Policy,
        sig_verification_context: Option<rvoip_auth_core::sig9421::SignatureVerificationContext>,
        local_descriptor: Arc<CapabilityDescriptor>,
        subscription_handler: Arc<dyn SubscriptionHandler>,
        caps: UctpCoordinatorCaps,
    ) -> Arc<Self> {
        let cancel = CancellationToken::new();
        let coord = Arc::new(Self {
            transport,
            sessions: Arc::new(DashMap::new()),
            connections: Arc::new(DashMap::new()),
            connection_sessions: Arc::new(DashMap::new()),
            handshake_started: Arc::new(DashMap::new()),
            out_tx,
            events_tx,
            cancel,
            bearer,
            local_descriptor,
            pending: Arc::new(Pending::new()),
            subscription_handler,
            resource_bindings: OnceLock::new(),
            application_handler: OnceLock::new(),
            application_handler_slots: std::sync::OnceLock::new(),
            external_media_binding: AtomicBool::new(false),
            next_stream_local_id: Mutex::new(1),
            announced_stream_local_ids: Mutex::new(HashMap::new()),
            adapter_stream_local_ids: Mutex::new(AdapterStreamLocalIds::default()),
            peer_auth: Arc::new(Mutex::new(PeerAuthState::Unauthenticated)),
            reachability: Mutex::new(Reachability {
                last_seen: None,
                reachable: false,
            }),
            replay_cache: caps
                .replay_protection
                .map(|ttl| Arc::new(rvoip_core::signing::ReplayCache::new(ttl))),
            preauth_replay_cache: caps
                .replay_protection
                .map(|ttl| Arc::new(rvoip_core::signing::ReplayCache::with_capacity(ttl, 8))),
            caps,
            aauth: None,
            sig_verifier: Some(sig_verifier),
            sig_verification_context,
            sig_policy: Some(sig_policy),
            shutdown_started: AtomicBool::new(false),
            shutdown_complete: AtomicBool::new(false),
            shutdown_notify: Notify::new(),
            driver_complete: AtomicBool::new(false),
            driver_notify: Notify::new(),
            driver_abort: Mutex::new(None),
        });
        coord.spawn_driver(in_rx);
        coord
    }

    /// Install before connecting the substrate ingress pump.
    pub fn set_application_handler(
        &self,
        handler: Arc<dyn crate::application::ApplicationHandler>,
    ) {
        let _ = self.application_handler.set(handler);
    }

    fn spawn_driver(self: &Arc<Self>, in_rx: mpsc::Receiver<UctpEnvelope>) {
        let driver = Arc::clone(self);
        let driver_task = tokio::spawn(async move {
            driver.run(in_rx).await;
        });
        *self.driver_abort.lock() = Some(driver_task.abort_handle());
        let completion = Arc::clone(self);
        tokio::spawn(async move {
            let outcome = driver_task.await;
            if outcome.is_err_and(|error| error.is_panic())
                && !completion.shutdown_started.swap(true, Ordering::AcqRel)
            {
                warn!(
                    transport = %completion.transport,
                    "uctp.coordinator: driver panicked; forcing peer teardown"
                );
                completion.cancel.cancel();
                completion.finish_shutdown().await;
            }
            completion.mark_driver_complete();
        });
    }

    /// Trigger shutdown and run the §3.5 choreography:
    ///
    /// 1. Cancel the driver token (stops envelope routing).
    /// 2. Synthesize `session.end` for every Active/Inviting/Ending
    ///    Session and emit `UctpSessionEvent::SessionEnded` so the
    ///    adapter / orchestrator sees clean terminal events in flight.
    /// 3. Drain `Pending`, dropping every `oneshot::Sender` so awaiting
    ///    `wait_for` futures resolve with `SubstrateError::Closed`.
    ///
    /// The substrate layer is expected to close the underlying transport
    /// (QUIC `ApplicationClose`, WT session close) **after** this returns
    /// — see the design doc §3.5 layer-3 step.
    pub async fn shutdown(&self) {
        if self.shutdown_started.swap(true, Ordering::AcqRel) {
            self.wait_for_shutdown_complete().await;
            return;
        }
        info!(transport = %self.transport, "uctp.coordinator: shutdown requested");
        // A deliberate shutdown ends the session for good.
        let _ = self.revoke_session_token().await;
        self.cancel.cancel();
        self.wait_for_driver_complete().await;
        self.finish_shutdown().await;
    }

    async fn finish_shutdown(&self) {
        // Snapshot the active SessionIds so we don't iterate the DashMap
        // while we mutate it (and so the synthesized envelopes can be
        // emitted without holding any locks).
        let active_sids: Vec<SessionId> = self
            .sessions
            .iter()
            .filter_map(|entry| {
                let state = entry.value().lock().state();
                match state {
                    super::session::UctpSessionState::Inviting
                    | super::session::UctpSessionState::Active
                    | super::session::UctpSessionState::Ending => Some(entry.key().clone()),
                    super::session::UctpSessionState::Ended => None,
                }
            })
            .collect();

        for sid in active_sids {
            let payload = payloads::session::SessionEnd {
                by: "local".into(),
                reason_code: 0,
                reason: "shutdown".into(),
            };
            if let Ok(value) = serde_json::to_value(payload) {
                let env =
                    UctpEnvelope::new(MessageType::SessionEnd, value).with_sid(sid.to_string());
                // Use the timeout-wrapped path: if the substrate writer
                // is wedged we still want to return rather than hang.
                let _ = self.send_out(env).await;
            }
            // Emit the local UctpSessionEvent so adapters/orchestrator
            // see the terminal event even if the wire envelope didn't
            // make it out.
            let _ = self
                .emit_event(UctpSessionEvent::SessionEnded {
                    sid,
                    reason: "shutdown".into(),
                })
                .await;
        }

        // Drain in-flight correlated-response waiters. Each dropped
        // oneshot::Sender surfaces to its awaiter as SubstrateError::Closed
        // (via Pending::wait_for's timeout-or-recv-err arm).
        self.pending.close();
        self.clear_all_resources();
        self.mark_shutdown_complete();
    }

    /// Resolve when the coordinator has requested peer teardown. Substrate
    /// supervisors use this to wake even when all I/O pumps are otherwise
    /// blocked on open channels or sockets.
    pub async fn cancelled(&self) {
        self.cancel.cancelled().await;
    }

    /// Immediately cancel and release all coordinator resources without
    /// waiting for terminal envelopes to flush. Peer supervisors use this
    /// only after the graceful drain deadline expires.
    pub async fn abort(&self) {
        self.shutdown_started.store(true, Ordering::Release);
        self.cancel.cancel();
        let driver = self.driver_abort.lock().take();
        if let Some(driver) = driver {
            driver.abort();
            while !driver.is_finished() {
                tokio::task::yield_now().await;
            }
        }
        self.mark_driver_complete();
        self.emit_transport_closed_best_effort();
        self.pending.close();
        self.clear_all_resources();
        self.mark_shutdown_complete();
    }

    fn metric(&self, name: &'static str, direction: &'static str, msg_type: &str) {
        metrics::counter!(
            name,
            "direction" => direction,
            "type" => msg_type.to_string(),
            "transport" => self.transport
        )
        .increment(1);
    }

    fn refresh_gauges(&self) {
        metrics::gauge!(
            "uctp_sessions_active",
            "transport" => self.transport
        )
        .set(self.sessions.len() as f64);
        metrics::gauge!(
            "uctp_connections_active",
            "transport" => self.transport
        )
        .set(self.connections.len() as f64);

        // Count connections in Negotiating state (small lock dance, but
        // connections.len() is bounded in normal usage).
        let negotiating = self
            .connections
            .iter()
            .filter(|entry| {
                entry.value().lock().state() == super::connection::UctpConnectionState::Negotiating
            })
            .count();
        metrics::gauge!(
            "uctp_connections_negotiating",
            "transport" => self.transport
        )
        .set(negotiating as f64);

        // Plan §3.9 — leak detector for request/response correlation.
        // Active once `Pending` is exercised (renegotiate-media etc.).
        metrics::gauge!(
            "uctp_substrate_pending_outstanding",
            "transport" => self.transport
        )
        .set(self.pending.len() as f64);
    }

    #[instrument(name = "uctp.coordinator.driver", skip(self, in_rx), fields(transport = %self.transport))]
    async fn run(self: Arc<Self>, mut in_rx: mpsc::Receiver<UctpEnvelope>) {
        let mut idle_check = self.caps.keepalive_idle_timeout.map(|timeout| {
            let period = (timeout / 4).max(Duration::from_millis(10));
            let mut interval = tokio::time::interval(period);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval
        });
        loop {
            tokio::select! {
                biased;
                _ = self.cancel.cancelled() => {
                    debug!("uctp.coordinator: driver exiting on cancel");
                    if !self.shutdown_started.swap(true, Ordering::AcqRel) {
                        self.finish_shutdown().await;
                    }
                    return;
                }
                // Disabled (not polled at all) unless the idle check is on.
                _ = async {
                    if let Some(interval) = idle_check.as_mut() {
                        interval.tick().await;
                    }
                }, if idle_check.is_some() => {
                    if let Err(e) = self.check_reachability().await {
                        warn!(error = %e, "uctp.coordinator: reachability event not delivered");
                    }
                }
                next = in_rx.recv() => {
                    match next {
                        Some(env) => {
                            tracing::trace!(envelope = env.msg_type.diagnostic_label(), "uctp.coordinator: received envelope from substrate");
                            if let Err(e) = self.dispatch(env).await {
                                warn!(error = %e, "uctp.coordinator: dispatch failed");
                            }
                        }
                        None => {
                            debug!("uctp.coordinator: in_rx closed; exiting");
                            if !self.shutdown_started.swap(true, Ordering::AcqRel) {
                                self.cancel.cancel();
                                self.finish_shutdown().await;
                            }
                            return;
                        }
                    }
                }
            }
        }
    }

    async fn dispatch(self: &Arc<Self>, env: UctpEnvelope) -> Result<()> {
        self.metric(
            "uctp_envelopes_total",
            "in",
            env.msg_type.diagnostic_label(),
        );
        let invalid_id = crate::ids::validate_envelope_id(&env.id)
            .err()
            .map(|reason| ("id", env.id.len(), reason))
            .or_else(|| {
                env.in_reply_to.as_deref().and_then(|in_reply_to| {
                    crate::ids::validate_envelope_id(in_reply_to)
                        .err()
                        .map(|reason| ("in_reply_to", in_reply_to.len(), reason))
                })
            });
        if let Some((field, length, reason)) = invalid_id {
            warn!(
                transport = %self.transport,
                envelope = env.msg_type.diagnostic_label(),
                %field,
                %length,
                %reason,
                "uctp.coordinator: rejecting malformed envelope identifier"
            );
            self.metric(
                "uctp_envelopes_invalid_id_rejected_total",
                "in",
                env.msg_type.diagnostic_label(),
            );
            return Ok(());
        }
        let span = info_span!(
            "uctp.envelope.in",
            r#type = env.msg_type.diagnostic_label(),
            id_bytes = env.id.len(),
            transport = %self.transport,
        );
        self.dispatch_inner(env).instrument(span).await
    }

    /// Record a security-cleared envelope ID, returning `false` for a replay.
    /// Auth handshake envelopes use the small pre-auth cache because they
    /// establish the principal; ordinary envelopes use the larger cache only
    /// after signature, principal, and scope gates have succeeded.
    fn record_replay_id(&self, env: &UctpEnvelope, preauth: bool) -> bool {
        let cache = if preauth {
            &self.preauth_replay_cache
        } else {
            &self.replay_cache
        };
        let Some(cache) = cache else {
            return true;
        };
        if let Err(reason) = cache.check_and_record(&env.id) {
            warn!(
                transport = %self.transport,
                envelope = env.msg_type.diagnostic_label(),
                id_bytes = env.id.len(),
                %reason,
                "uctp.coordinator: rejecting replayed envelope"
            );
            self.metric(
                "uctp_envelopes_replay_rejected_total",
                "in",
                env.msg_type.diagnostic_label(),
            );
            return false;
        }
        true
    }

    async fn dispatch_inner(self: &Arc<Self>, env: UctpEnvelope) -> Result<()> {
        // §3.1 / §11.2 — version gate. This server only speaks v=1; any
        // envelope with a different `v` gets `505 version-not-supported`
        // (the payload includes the set of `v` values we do speak so
        // the peer can downgrade). Pre-v0.x silently dropped these.
        if env.v != 1 {
            warn!(
                transport = %self.transport,
                got_v = env.v,
                envelope = env.msg_type.diagnostic_label(),
                "uctp.coordinator: rejecting envelope with unsupported protocol version"
            );
            return self
                .emit_version_not_supported(&env)
                .await
                .or_else(|_| Ok(()));
        }
        // Gap plan §5.2 v1 punch list — RFC 9421 signature gate.
        // Opt-in: only runs when the coordinator was built via
        // `start_full_with_sig9421`. The gate sits after the version
        // check (so we can still answer 505 on a mismatched v) but
        // before any handler dispatch. Auth envelopes are NOT exempt
        // here — deployments that exempt them do so via a policy that
        // omits AuthHello/AuthResponse from the required set, which
        // is the default.
        if let Some(verifier) = self.sig_verifier.as_ref() {
            let required = self
                .sig_policy
                .as_ref()
                .map(|p| p.requires(&env.msg_type))
                .unwrap_or(false);
            match &env.signature {
                Some(_) => {
                    // The verifier expects the envelope as a JSON value
                    // (canonicalization runs over the same shape).
                    let env_value = match serde_json::to_value(&env) {
                        Ok(v) => v,
                        Err(e) => {
                            warn!(error = %e, "uctp.coordinator: sig9421 serialize failed");
                            return self
                                .emit_error(env.id.clone(), 401, "auth", "invalid-signature")
                                .await
                                .or_else(|_| Ok(()));
                        }
                    };
                    let verification = match self.sig_verification_context.as_ref() {
                        Some(context) => verifier.verify_with_context(&env_value, context).await,
                        None => verifier.verify(&env_value).await,
                    };
                    if let Err(e) = verification {
                        let reason = match e {
                            rvoip_auth_core::sig9421::Sig9421Error::ReplayDetected(_) => {
                                "replay-detected"
                            }
                            rvoip_auth_core::sig9421::Sig9421Error::StaleTimestamp(_) => {
                                "stale-timestamp"
                            }
                            rvoip_auth_core::sig9421::Sig9421Error::UnknownKeyid(_) => {
                                "unknown-keyid"
                            }
                            rvoip_auth_core::sig9421::Sig9421Error::UnsupportedAlgorithm(_) => {
                                "unsupported-algorithm"
                            }
                            rvoip_auth_core::sig9421::Sig9421Error::MalformedSignature(_)
                            | rvoip_auth_core::sig9421::Sig9421Error::MalformedEnvelope
                            | rvoip_auth_core::sig9421::Sig9421Error::MissingEnvelopeId
                            | rvoip_auth_core::sig9421::Sig9421Error::InvalidEnvelopeTimestamp => {
                                "malformed-signature"
                            }
                            _ => "invalid-signature",
                        };
                        warn!(
                            transport = %self.transport,
                            envelope = env.msg_type.diagnostic_label(),
                            env_id_bytes = env.id.len(),
                            %reason,
                            "uctp.coordinator: sig9421 verify rejected envelope"
                        );
                        return self
                            .emit_error(env.id.clone(), 401, "auth", reason)
                            .await
                            .or_else(|_| Ok(()));
                    }
                }
                None if required => {
                    warn!(
                        transport = %self.transport,
                        envelope = env.msg_type.diagnostic_label(),
                        env_id_bytes = env.id.len(),
                        "uctp.coordinator: required signature missing"
                    );
                    return self
                        .emit_error(env.id.clone(), 401, "auth", "signature-required")
                        .await
                        .or_else(|_| Ok(()));
                }
                None => {} // unsigned + not required → continue.
            }
        }

        // AuthHello/AuthResponse are necessarily accepted before a principal
        // exists, but still need replay protection so the handshake cannot be
        // repeated. Their bounded cache admission is the sole pre-auth
        // exception. Unknown extension types are ignored without consuming a
        // replay slot; all other types are recorded after auth/scope below.
        let replay_checked_pre_auth = matches!(
            &env.msg_type,
            MessageType::AuthHello | MessageType::AuthResponse
        );
        if replay_checked_pre_auth && !self.record_replay_id(&env, true) {
            return Ok(());
        }

        // Correlated replies are delivered only after version, signature,
        // principal/scope, and replay checks for the authenticated owner of
        // this per-peer coordinator. This closes the former path
        // that allowed an unauthenticated or invalidly signed reply to reach a
        // local waiter before any security gate ran.
        let matches_waiter = env
            .in_reply_to
            .as_deref()
            .is_some_and(|request_id| self.pending.has_waiter(request_id));
        if matches_waiter {
            if !self.require_authenticated(&env).await? {
                return Ok(());
            }
            // A correlated reply is a sign of life like any other envelope.
            self.peer_seen().await?;
            if !self.require_scope(&env).await? {
                return Ok(());
            }
            if !self.require_resource_authorization(&env).await? {
                return Ok(());
            }
            if !replay_checked_pre_auth && !self.record_replay_id(&env, false) {
                return Ok(());
            }
            return match self.pending.deliver(env) {
                Ok(()) => Ok(()),
                Err(_) => Ok(()), // waiter timed out between check and delivery
            };
        }
        // Explicit profile commands share the wire/auth gates but retain their
        // complete application context, including recipients and request IDs.
        // The branch is opt-in: without an installed handler, a `profile`
        // payload field is ordinary data and the envelope keeps its legacy
        // dispatch path below. Handshake (`auth.*`) envelopes and the
        // non-command `ack` / `error` types never reach a profile: a
        // `profile` field on them is ordinary data, so it cannot turn the
        // pre-auth handshake into a 401.
        let profile_request = self
            .application_handler
            .get()
            .filter(|_| is_profile_eligible(&env.msg_type))
            .and_then(|handler| {
                env.payload
                    .get("profile")
                    .and_then(|v| v.as_str())
                    .map(|profile| (Arc::clone(handler), handler.profile() == profile))
            });
        if let Some((handler, profile_matches)) = profile_request {
            if !self.require_authenticated(&env).await? {
                return Ok(());
            }
            // Application-profile traffic keeps the peer reachable too.
            self.peer_seen().await?;
            if !self.require_resource_authorization(&env).await? {
                return Ok(());
            }
            if !profile_matches {
                return self
                    .emit_error(env.id, 501, "capability", "unsupported-application-profile")
                    .await;
            }
            let Some(principal) = self.authenticated_principal() else {
                return Ok(());
            };
            if !principal.has_scope(handler.required_scope()) {
                return self
                    .emit_error(env.id, 403, "auth", "insufficient-scope")
                    .await;
            }
            let context = crate::application::ApplicationContext {
                principal,
                outbound: self.out_tx.clone(),
                closed: self.cancel.child_token(),
            };
            let request_id = env.id.clone();
            let cid = env.cid.clone();
            let sid = env.sid.clone();
            let connid = env.connid.clone();
            let profile = handler.profile();
            let bound = self.caps.application_handler_timeout;
            let concurrency = self.caps.application_handler_concurrency.max(1);
            if concurrency > 1 {
                // Concurrent dispatch: the handler runs on its own task and
                // sends its single reply when it completes, so the driver keeps
                // reading and a later command of the same connection (e.g. a
                // cancellation) is dispatched while the first is pending.
                // In-flight calls are bounded; a saturated connection is
                // refused explicitly instead of queueing behind a long handler.
                let slots = Arc::clone(
                    self.application_handler_slots
                        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(concurrency))),
                );
                let permit = match slots.try_acquire_owned() {
                    Ok(permit) => permit,
                    Err(_) => {
                        return self
                            .emit_error_full(
                                request_id,
                                429,
                                "transient",
                                "application-handler-busy",
                                sid,
                                connid,
                            )
                            .await;
                    }
                };
                let is_replay = !self.record_replay_id(&env, false);
                let this = Arc::clone(self);
                let cancel = self.cancel.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let work = async move {
                        if is_replay {
                            handler.replay(context, env).await
                        } else {
                            handler.handle(context, env).await
                        }
                    };
                    // Dropped as soon as the connection starts closing (`abort`,
                    // `shutdown`, driver failure), so an in-flight call never
                    // outlives its connection even if it ignores `closed`.
                    let outcome = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return,
                        result = tokio::time::timeout(
                            bound,
                            futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(work)),
                        ) => result,
                    };
                    let mut reply = match outcome {
                        Ok(Ok(Ok(reply))) => reply,
                        Ok(Ok(Err(error))) => UctpEnvelope::new(
                            MessageType::Error,
                            serde_json::json!({
                                "code": error.code, "category": "application", "reason": error.reason
                            }),
                        ),
                        Ok(Err(_panic)) => {
                            warn!(
                                transport = %this.transport,
                                profile,
                                "uctp.coordinator: application handler panicked"
                            );
                            let _ = this
                                .emit_error_full(
                                    request_id,
                                    500,
                                    "transient",
                                    "application-handler-panic",
                                    sid,
                                    connid,
                                )
                                .await;
                            return;
                        }
                        Err(_elapsed) => {
                            warn!(
                                transport = %this.transport,
                                profile,
                                timeout_ms = bound.as_millis() as u64,
                                "uctp.coordinator: application handler timed out"
                            );
                            let _ = this
                                .emit_error_full(
                                    request_id,
                                    504,
                                    "transient",
                                    "application-handler-timeout",
                                    sid,
                                    connid,
                                )
                                .await;
                            return;
                        }
                    };
                    reply.in_reply_to = Some(request_id);
                    if reply.cid.is_none() {
                        reply.cid = cid;
                    }
                    if reply.sid.is_none() {
                        reply.sid = sid;
                    }
                    if reply.connid.is_none() {
                        reply.connid = connid;
                    }
                    if let Err(error) = this.send_out(reply).await {
                        // The peer closed while the handler was running; the
                        // reply has nowhere to go.
                        debug!(
                            transport = %this.transport,
                            %error,
                            "uctp.coordinator: application reply dropped (peer closed)"
                        );
                    }
                });
                return Ok(());
            }
            let result = if self.record_replay_id(&env, false) {
                tokio::time::timeout(bound, handler.handle(context, env)).await
            } else {
                tokio::time::timeout(bound, handler.replay(context, env)).await
            };
            let mut reply = match result {
                Ok(Ok(reply)) => reply,
                Err(_elapsed) => {
                    warn!(
                        transport = %self.transport,
                        profile,
                        timeout_ms = bound.as_millis() as u64,
                        "uctp.coordinator: application handler timed out"
                    );
                    return self
                        .emit_error_full(
                            request_id,
                            504,
                            "transient",
                            "application-handler-timeout",
                            sid,
                            connid,
                        )
                        .await;
                }
                Ok(Err(error)) => UctpEnvelope::new(
                    MessageType::Error,
                    serde_json::json!({
                        "code": error.code, "category": "application", "reason": error.reason
                    }),
                ),
            };
            reply.in_reply_to = Some(request_id);
            if reply.cid.is_none() {
                reply.cid = cid;
            }
            if reply.sid.is_none() {
                reply.sid = sid;
            }
            if reply.connid.is_none() {
                reply.connid = connid;
            }
            return self.send_out(reply).await;
        }
        match env.msg_type.clone() {
            // Auth envelopes are the one class that runs pre-auth — the
            // four-envelope handshake from CONVERSATION_PROTOCOL.md §5.1
            // (`auth.hello → auth.challenge → auth.response → auth.session`)
            // is exactly how peers establish auth state.
            MessageType::AuthHello => self.handle_auth_hello(env).await,
            MessageType::AuthResponse => self.handle_auth_response(env).await,
            // §3.2 of the spec: silently ignore unknown types — applies
            // regardless of auth so a forward-compat extension envelope
            // sent before auth completes can't be misread as a 401 trigger.
            MessageType::Unknown(_) => Ok(()),
            // Everything else: refuse from un-authed peers (plan §7 G1).
            other => {
                if !self.require_authenticated(&env).await? {
                    return Ok(());
                }
                if !self.require_scope(&env).await? {
                    return Ok(());
                }
                if !self.require_resource_authorization(&env).await? {
                    return Ok(());
                }
                if !self.record_replay_id(&env, false) {
                    return Ok(());
                }
                if other != MessageType::AuthKeepalive {
                    self.peer_seen().await?;
                }
                match other {
                    MessageType::AuthKeepalive => self.handle_auth_keepalive(env).await,
                    // Logout: the current session token must not resume.
                    MessageType::AuthBye => self.revoke_session_token().await,
                    MessageType::SessionInvite => self.handle_session_invite(env).await,
                    MessageType::SessionAccept => self.handle_session_accept(env).await,
                    MessageType::SessionCancel => self.handle_session_cancel(env).await,
                    MessageType::SessionReject => self.handle_session_reject(env).await,
                    MessageType::SessionEnd | MessageType::ConnectionEnd => {
                        self.handle_end(env).await
                    }
                    MessageType::ConnectionOffer => self.handle_connection_offer(env).await,
                    MessageType::ConnectionAnswer => self.handle_connection_answer(env).await,
                    MessageType::ConnectionReady => self.handle_connection_ready(env).await,
                    MessageType::ConnectionUpdate => self.handle_connection_update(env).await,
                    MessageType::StreamSubscribe => self.handle_stream_subscribe(env).await,
                    MessageType::StreamUnsubscribe => self.handle_stream_unsubscribe(env).await,
                    MessageType::DtmfSend => self.handle_dtmf_send(env).await,
                    MessageType::MessageSend => self.handle_message_send(env).await,
                    MessageType::ConnectionQuality => self.handle_connection_quality(env).await,
                    MessageType::AuthRefresh => self.handle_auth_refresh(env).await,
                    MessageType::IdentityStepUpResponse => self.handle_step_up_response(env).await,
                    // `identity.step-up-request` is server→client per
                    // CONVERSATION_PROTOCOL.md §5.8 — silently drop on
                    // the inbound dispatcher (the server does not
                    // expect to receive its own request shape).
                    MessageType::IdentityStepUpRequest => Ok(()),
                    MessageType::ConversationCreate => self.handle_conversation_create(env).await,
                    MessageType::ConversationList => self.handle_conversation_list(env).await,
                    MessageType::ConversationClose => self.handle_conversation_close(env).await,
                    _ => Ok(()),
                }
            }
        }
    }

    /// P12.6 — handle an inbound `identity.step-up-response` envelope:
    /// emit [`UctpSessionEvent::StepUpResponse`] so the substrate
    /// adapter can forward it to the orchestrator as
    /// `AdapterEvent::StepUpResponse`. The credential verification +
    /// `IdentityAssuranceChanged` emission happen on the orchestrator
    /// side via [`rvoip_core::Orchestrator::complete_step_up`].
    async fn handle_step_up_response(&self, env: UctpEnvelope) -> Result<()> {
        let payload: payloads::control::IdentityStepUpResponse =
            match serde_json::from_value(env.payload.clone()) {
                Ok(p) => p,
                Err(_) => {
                    return self
                        .emit_error(env.id.clone(), 400, "protocol", "malformed-payload")
                        .await
                        .or_else(|_| Ok(()));
                }
            };
        if env.connid.is_some() && !self.require_connection_binding(&env).await? {
            return Ok(());
        }
        let connid = env
            .connid
            .as_ref()
            .map(|c| crate::ids::ConnectionId::from_string(c.clone()));
        self.emit_event(UctpSessionEvent::StepUpResponse {
            connid,
            method: payload.method,
            credential: payload.credential,
        })
        .await
    }

    async fn handle_conversation_create(&self, env: UctpEnvelope) -> Result<()> {
        let payload: payloads::conversation::ConversationCreate = match env.decode_payload() {
            Ok(payload) => payload,
            Err(_) => {
                return self
                    .emit_error(env.id.clone(), 400, "protocol", "malformed-payload")
                    .await
                    .or_else(|_| Ok(()));
            }
        };
        let (reply, response) = tokio::sync::oneshot::channel();
        self.emit_event(UctpSessionEvent::ConversationCreate {
            env_id: env.id.clone(),
            cid: env.cid.clone(),
            tenant_id: payload.tenant_id,
            policy: payload.policy,
            idle_close_secs: payload.idle_close_secs,
            metadata: payload.metadata,
            initial_participants: payload.initial_participants,
            reply,
        })
        .await?;
        let Some(opened) = self
            .await_conversation_reply::<ConversationOpenedReply>(
                env.id.clone(),
                env.cid.clone(),
                response,
            )
            .await?
        else {
            return Ok(());
        };
        let body = payloads::conversation::ConversationOpened {
            tenant_id: opened.tenant_id,
            policy: opened.policy,
            idle_close_secs: opened.idle_close_secs,
            participants: opened.participants,
            opened_at: opened.opened_at,
            metadata: opened.metadata,
        };
        let envelope =
            UctpEnvelope::new(MessageType::ConversationOpened, serde_json::to_value(body)?)
                .with_in_reply_to(env.id)
                .with_cid(opened.cid);
        self.send_out(envelope).await
    }

    async fn handle_conversation_list(&self, env: UctpEnvelope) -> Result<()> {
        let payload: payloads::conversation::ConversationList = match env.decode_payload() {
            Ok(payload) => payload,
            Err(_) => {
                return self
                    .emit_error(env.id.clone(), 400, "protocol", "malformed-payload")
                    .await
                    .or_else(|_| Ok(()));
            }
        };
        let (reply, response) = tokio::sync::oneshot::channel();
        self.emit_event(UctpSessionEvent::ConversationList {
            env_id: env.id.clone(),
            filter: payload.filter,
            cursor: payload.cursor,
            limit: payload.limit,
            reply,
        })
        .await?;
        let Some(list) = self
            .await_conversation_reply::<ConversationListReply>(env.id.clone(), None, response)
            .await?
        else {
            return Ok(());
        };
        for opened in list.conversations {
            let cid = opened.cid.clone();
            let body = payloads::conversation::ConversationOpened {
                tenant_id: opened.tenant_id,
                policy: opened.policy,
                idle_close_secs: opened.idle_close_secs,
                participants: opened.participants,
                opened_at: opened.opened_at,
                metadata: opened.metadata,
            };
            let envelope =
                UctpEnvelope::new(MessageType::ConversationOpened, serde_json::to_value(body)?)
                    .with_in_reply_to(env.id.clone())
                    .with_cid(cid);
            self.send_out(envelope).await?;
        }
        let ack = payloads::control::Ack {
            details: match list.next_cursor {
                Some(cursor) => serde_json::json!({ "next_cursor": cursor }),
                None => serde_json::Value::Null,
            },
        };
        let envelope = UctpEnvelope::new(MessageType::Ack, serde_json::to_value(ack)?)
            .with_in_reply_to(env.id);
        self.send_out(envelope).await
    }

    async fn handle_conversation_close(&self, env: UctpEnvelope) -> Result<()> {
        let payload: payloads::conversation::ConversationClose = match env.decode_payload() {
            Ok(payload) => payload,
            Err(_) => {
                return self
                    .emit_error(env.id.clone(), 400, "protocol", "malformed-payload")
                    .await
                    .or_else(|_| Ok(()));
            }
        };
        let (reply, response) = tokio::sync::oneshot::channel();
        self.emit_event(UctpSessionEvent::ConversationClose {
            env_id: env.id.clone(),
            cid: env.cid.clone(),
            reason_code: payload.reason_code,
            reason: payload.reason,
            reply,
        })
        .await?;
        let Some(closed) = self
            .await_conversation_reply::<ConversationClosedReply>(
                env.id.clone(),
                env.cid.clone(),
                response,
            )
            .await?
        else {
            return Ok(());
        };
        let body = payloads::conversation::ConversationClosed {
            reason_code: closed.reason_code,
            reason: closed.reason,
            closed_at: closed.closed_at,
        };
        let envelope =
            UctpEnvelope::new(MessageType::ConversationClosed, serde_json::to_value(body)?)
                .with_in_reply_to(env.id)
                .with_cid(closed.cid);
        self.send_out(envelope).await
    }

    async fn await_conversation_reply<T>(
        &self,
        env_id: String,
        _cid: Option<String>,
        response: tokio::sync::oneshot::Receiver<std::result::Result<T, UctpError>>,
    ) -> Result<Option<T>> {
        match tokio::time::timeout(self.caps.signaling_send_timeout, response).await {
            Ok(Ok(Ok(value))) => Ok(Some(value)),
            Ok(Ok(Err(UctpError::NotFound(reason)))) => {
                self.emit_error_full(env_id, 404, "not-found", reason, None, None)
                    .await?;
                Ok(None)
            }
            Ok(Ok(Err(UctpError::Forbidden(reason)))) => {
                self.emit_error_full(env_id, 403, "auth", reason, None, None)
                    .await?;
                Ok(None)
            }
            Ok(Ok(Err(_))) | Ok(Err(_)) | Err(_) => {
                self.emit_error_full(
                    env_id,
                    503,
                    "transient",
                    "conversation-handler-unavailable",
                    None,
                    None,
                )
                .await?;
                Ok(None)
            }
        }
    }

    /// P12.6 — build and send an `identity.step-up-request` envelope
    /// to the peer, asking them to re-auth at `required` assurance.
    /// Public so substrate adapters (rvoip-quic, rvoip-webtransport,
    /// rvoip-websocket) can wire `ConnectionAdapter::send_step_up_request`
    /// straight through to the coordinator owning the connection.
    pub async fn send_step_up_request(
        &self,
        connid: Option<String>,
        required: &str,
        allowed_methods: Vec<String>,
        reason: Option<String>,
    ) -> Result<()> {
        let payload = payloads::control::IdentityStepUpRequest {
            required: required.into(),
            allowed_methods,
            reason,
        };
        let mut env = UctpEnvelope::new(
            MessageType::IdentityStepUpRequest,
            serde_json::to_value(payload)?,
        );
        if let Some(c) = connid {
            env = env.with_connid(c);
        }
        self.send_out(env).await
    }

    /// Snapshot the complete principal established by the current peer auth
    /// handshake. Protocol adapters use this additive accessor to enrich
    /// route events without changing the legacy UCTP event shape.
    pub fn authenticated_principal(&self) -> Option<AuthenticatedPrincipal> {
        match &*self.peer_auth.lock() {
            PeerAuthState::Authenticated { principal, .. } => Some(principal.clone()),
            PeerAuthState::Unauthenticated => None,
        }
    }

    /// Return aggregate resource counts without exposing tenant or call IDs.
    pub fn resource_snapshot(&self) -> UctpResourceSnapshot {
        UctpResourceSnapshot {
            sessions: self.sessions.len(),
            connections: self.connections.len(),
            pending_replies: self.pending.len(),
            authenticated: matches!(*self.peer_auth.lock(), PeerAuthState::Authenticated { .. }),
        }
    }

    /// When the authenticated peer was last heard from: authentication, its
    /// latest valid `auth.keepalive`, and, when
    /// [`UctpCoordinatorCaps::keepalive_idle_timeout`] is set, its latest
    /// authenticated envelope of any kind. Without the idle check, ordinary
    /// envelopes are not timestamped, so they cost nothing extra. `None`
    /// before authentication.
    pub fn last_seen(&self) -> Option<Instant> {
        self.reachability.lock().last_seen
    }

    /// Record the initial authentication as the first sign of life. No
    /// event: the peer has never been reported unreachable.
    fn mark_authenticated_seen(&self) {
        let mut reachability = self.reachability.lock();
        reachability.last_seen = Some(Instant::now());
        reachability.reachable = true;
    }

    fn authenticated_participant_id(&self) -> Option<String> {
        match &*self.peer_auth.lock() {
            PeerAuthState::Authenticated { participant_id, .. } => Some(participant_id.clone()),
            PeerAuthState::Unauthenticated => None,
        }
    }

    /// Per-envelope liveness: refreshes [`Self::last_seen`] only while the
    /// idle check is on, so the default path does no clock read or lock.
    #[inline]
    async fn peer_seen(&self) -> Result<()> {
        if self.caps.keepalive_idle_timeout.is_none() {
            return Ok(());
        }
        self.record_seen().await
    }

    /// Refresh liveness for an authenticated peer and report a return from
    /// unreachable.
    async fn record_seen(&self) -> Result<()> {
        let now = Instant::now();
        let returned = {
            let mut reachability = self.reachability.lock();
            reachability.last_seen = Some(now);
            !std::mem::replace(&mut reachability.reachable, true)
        };
        if returned && self.caps.keepalive_idle_timeout.is_some() {
            self.emit_event(UctpSessionEvent::ReachabilityChanged {
                reachable: true,
                last_seen: now,
                participant_id: self.authenticated_participant_id(),
            })
            .await?;
        }
        Ok(())
    }

    /// Driver tick: report the peer unreachable once it has been silent for
    /// [`UctpCoordinatorCaps::keepalive_idle_timeout`].
    async fn check_reachability(&self) -> Result<()> {
        let Some(timeout) = self.caps.keepalive_idle_timeout else {
            return Ok(());
        };
        let lost = {
            let mut reachability = self.reachability.lock();
            match reachability.last_seen {
                Some(last_seen) if reachability.reachable && last_seen.elapsed() >= timeout => {
                    reachability.reachable = false;
                    Some(last_seen)
                }
                _ => None,
            }
        };
        if let Some(last_seen) = lost {
            metrics::counter!(
                "uctp_peer_unreachable_total",
                "transport" => self.transport
            )
            .increment(1);
            self.emit_event(UctpSessionEvent::ReachabilityChanged {
                reachable: false,
                last_seen,
                participant_id: self.authenticated_participant_id(),
            })
            .await?;
        }
        Ok(())
    }

    /// `auth.keepalive` (CONVERSATION_PROTOCOL.md §5.2): the token must
    /// match the latest issued `session_token` (compared in constant time).
    /// A match refreshes liveness and is acknowledged with `ack`; a mismatch
    /// gets `401 auth/invalid-session-token` and does not count as liveness.
    /// Revoke the peer's current session token so it can no longer resume
    /// (CONVERSATION_PROTOCOL.md §5.2). Runs on `auth.bye` and on
    /// [`Self::shutdown`]; call it before closing a peer deliberately. A
    /// transport that simply drops keeps its token, so the client can
    /// resume. No-op without a session token store.
    pub async fn revoke_session_token(&self) -> Result<()> {
        let Some(store) = self.caps.session_token_store.as_ref() else {
            return Ok(());
        };
        let token = match &*self.peer_auth.lock() {
            PeerAuthState::Authenticated { session_token, .. } => session_token.clone(),
            PeerAuthState::Unauthenticated => return Ok(()),
        };
        store.remove(&token).await;
        Ok(())
    }

    async fn handle_auth_keepalive(&self, env: UctpEnvelope) -> Result<()> {
        let presented = match env.decode_payload::<payloads::auth::AuthKeepalive>() {
            Ok(payload) => payload.session_token,
            Err(_) => String::new(),
        };
        let valid = match &*self.peer_auth.lock() {
            PeerAuthState::Authenticated { session_token, .. } => {
                use subtle::ConstantTimeEq;
                !presented.is_empty()
                    && bool::from(session_token.as_bytes().ct_eq(presented.as_bytes()))
            }
            PeerAuthState::Unauthenticated => false,
        };
        if !valid {
            return self
                .emit_error(env.id, 401, "auth", "invalid-session-token")
                .await;
        }
        self.record_seen().await?;
        let ack =
            UctpEnvelope::new(MessageType::Ack, serde_json::Value::Null).with_in_reply_to(env.id);
        self.send_out(ack).await
    }

    /// Returns `true` if the peer has completed the auth handshake.
    /// Otherwise emits an `error 401 auth/unauthenticated` envelope
    /// (correlated to the offending envelope's id and carrying its sid
    /// / connid for caller diagnostics) and returns `false` so the
    /// caller can short-circuit the handler.
    async fn require_authenticated(&self, env: &UctpEnvelope) -> Result<bool> {
        let is_authed = match &*self.peer_auth.lock() {
            PeerAuthState::Authenticated { principal, .. } => principal
                .expires_at
                .map(|expiry| expiry > chrono::Utc::now())
                .unwrap_or(true),
            PeerAuthState::Unauthenticated => false,
        };
        if is_authed {
            return Ok(true);
        }
        warn!(
            transport = %self.transport,
            envelope = env.msg_type.diagnostic_label(),
            "uctp.coordinator: refusing envelope from un-authed peer"
        );
        self.emit_error_full(
            env.id.clone(),
            401,
            "auth",
            "unauthenticated",
            env.sid.clone(),
            env.connid.clone(),
        )
        .await?;
        Ok(false)
    }

    async fn require_scope(&self, env: &UctpEnvelope) -> Result<bool> {
        let Some(required_scope) = self.caps.scope_policy.required_scope(&env.msg_type) else {
            return Ok(true);
        };
        let authorized = match &*self.peer_auth.lock() {
            PeerAuthState::Authenticated { principal, .. } => {
                principal.has_scope(required_scope) && !principal.is_expired()
            }
            PeerAuthState::Unauthenticated => false,
        };
        if authorized {
            return Ok(true);
        }
        warn!(
            transport = %self.transport,
            envelope = env.msg_type.diagnostic_label(),
            required_scope_present = !required_scope.is_empty(),
            "uctp.coordinator: refusing envelope without required scope"
        );
        self.emit_error_full(
            env.id.clone(),
            403,
            "auth",
            "insufficient-scope",
            env.sid.clone(),
            env.connid.clone(),
        )
        .await?;
        Ok(false)
    }

    /// Revalidate stateful authority for a Session that has already crossed
    /// the wire-to-core binding boundary. Initial Session invites have no
    /// binding yet and are authorized by `resolve_session` in their handler.
    async fn require_resource_authorization(&self, env: &UctpEnvelope) -> Result<bool> {
        let (Some(bindings), Some(sid)) = (self.resource_bindings.get(), env.sid.as_ref()) else {
            return Ok(true);
        };
        let wire_sid = SessionId::from_string(sid.clone());
        if bindings.core_session(&wire_sid).is_none() {
            return Ok(true);
        }
        if let Err(error) = bindings.reauthorize_bound_session(&wire_sid) {
            warn!(
                transport = %self.transport,
                envelope = env.msg_type.diagnostic_label(),
                code = error.code,
                "uctp.coordinator: bound Session authorization is no longer valid"
            );
            self.emit_error_full(
                env.id.clone(),
                error.code,
                "auth",
                &error.reason,
                env.sid.clone(),
                env.connid.clone(),
            )
            .await?;
            return Ok(false);
        }
        Ok(true)
    }

    fn authenticated_participant(&self) -> Option<String> {
        match &*self.peer_auth.lock() {
            PeerAuthState::Authenticated { participant_id, .. } => Some(participant_id.clone()),
            PeerAuthState::Unauthenticated => None,
        }
    }

    /// Validate that a connection-scoped envelope addresses the Session that
    /// created the wire Connection ID. Returns `false` after emitting a
    /// deterministic protocol error when the binding is missing or mismatched.
    async fn require_connection_binding(&self, env: &UctpEnvelope) -> Result<bool> {
        let Some(connid_str) = env.connid.as_deref() else {
            self.emit_error_full(
                env.id.clone(),
                400,
                "protocol",
                "missing-connid",
                env.sid.clone(),
                None,
            )
            .await?;
            return Ok(false);
        };
        let connid = ConnectionId::from_string(connid_str.to_owned());
        let Some(expected_sid) = self
            .connection_sessions
            .get(&connid)
            .map(|entry| entry.clone())
        else {
            self.not_found(env, "unknown-connid").await?;
            return Ok(false);
        };
        let Some(sid_str) = env.sid.as_deref() else {
            self.emit_error_full(
                env.id.clone(),
                400,
                "protocol",
                "missing-sid",
                None,
                env.connid.clone(),
            )
            .await?;
            return Ok(false);
        };
        if expected_sid.as_str() != sid_str {
            self.emit_error_full(
                env.id.clone(),
                403,
                "auth",
                "connection-session-mismatch",
                env.sid.clone(),
                env.connid.clone(),
            )
            .await?;
            return Ok(false);
        }
        Ok(true)
    }

    fn remove_connection_resources(&self, connid: &ConnectionId) -> Option<SessionId> {
        let sid = self.connection_sessions.remove(connid).map(|(_, sid)| sid);
        if let Some((_, machine)) = self.connections.remove(connid) {
            if let Some(sid) = sid.as_ref() {
                for stream_id in machine.lock().stream_ids() {
                    self.subscription_handler
                        .unregister_publisher(sid, &stream_id, connid);
                }
            }
        }
        if let Some(sid) = sid.as_ref() {
            self.subscription_handler.unregister_connection(sid, connid);
        }
        sid
    }

    fn remove_session_resources(&self, sid: &SessionId) {
        let connection_ids = self
            .connection_sessions
            .iter()
            .filter_map(|entry| (entry.value() == sid).then(|| entry.key().clone()))
            .collect::<Vec<_>>();
        for connection_id in connection_ids {
            self.remove_connection_resources(&connection_id);
        }
        self.sessions.remove(sid);
        self.handshake_started.remove(sid);
        if let Some(bindings) = self.resource_bindings.get() {
            bindings.remove_session(sid);
        }
        self.refresh_gauges();
    }

    /// Retire one locally-owned Session without waiting for a cooperative peer.
    ///
    /// Substrate adapters call this after best-effort transmission of a local
    /// `session.reject` or `session.end`. Removing the authoritative state
    /// synchronously prevents a peer that ignores the terminal envelope from
    /// retaining Session/Connection/subscription capacity indefinitely.
    /// Repeated calls are idempotent.
    pub fn retire_local_session(&self, sid: &SessionId) {
        self.remove_session_resources(sid);
    }

    fn clear_all_resources(&self) {
        let session_ids = self
            .sessions
            .iter()
            .map(|entry| entry.key().clone())
            .collect::<Vec<_>>();
        for session_id in session_ids {
            self.remove_session_resources(&session_id);
        }
        let orphan_connections = self
            .connections
            .iter()
            .map(|entry| entry.key().clone())
            .collect::<Vec<_>>();
        for connection_id in orphan_connections {
            self.remove_connection_resources(&connection_id);
        }
        self.connection_sessions.clear();
        self.handshake_started.clear();
        // Binding cleanup is deliberately last: connection/subscription
        // handlers need the canonical mappings above for exact removal.
        if let Some(bindings) = self.resource_bindings.get() {
            bindings.clear();
        }
        *self.peer_auth.lock() = PeerAuthState::Unauthenticated;
        self.refresh_gauges();
    }

    fn emit_transport_closed_best_effort(&self) {
        for session_id in self
            .sessions
            .iter()
            .map(|entry| entry.key().clone())
            .collect::<Vec<_>>()
        {
            let _ = self.events_tx.try_send(UctpSessionEvent::SessionEnded {
                sid: session_id,
                reason: "transport-closed".into(),
            });
        }
    }

    fn mark_shutdown_complete(&self) {
        self.shutdown_complete.store(true, Ordering::Release);
        self.shutdown_notify.notify_waiters();
    }

    fn mark_driver_complete(&self) {
        self.driver_complete.store(true, Ordering::Release);
        self.driver_notify.notify_waiters();
    }

    async fn wait_for_driver_complete(&self) {
        loop {
            let notified = self.driver_notify.notified();
            if self.driver_complete.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    async fn wait_for_shutdown_complete(&self) {
        loop {
            let notified = self.shutdown_notify.notified();
            if self.shutdown_complete.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    async fn send_out(&self, env: UctpEnvelope) -> Result<()> {
        let span = debug_span!(
            "uctp.envelope.out",
            r#type = env.msg_type.diagnostic_label(),
            id_bytes = env.id.len(),
            in_reply_to_present = env.in_reply_to.is_some(),
            in_reply_to_bytes = env.in_reply_to.as_ref().map_or(0, String::len),
            transport = %self.transport,
        );
        self.send_out_inner(env).instrument(span).await
    }

    async fn send_out_inner(&self, env: UctpEnvelope) -> Result<()> {
        let msg_type_label = env.msg_type.diagnostic_label().to_string();
        self.metric("uctp_envelopes_total", "out", &msg_type_label);
        // Backpressure (§3.5): signaling channel never drops; await
        // with a soft timeout. If the substrate writer is wedged for
        // longer than `caps.signaling_send_timeout`, treat the
        // connection as unrecoverable: log, trigger shutdown, and
        // surface Closed. (Plan D2 — was a hard-coded const; now
        // configurable per-coordinator via [`UctpCoordinatorCaps`].)
        match tokio::time::timeout(self.caps.signaling_send_timeout, self.out_tx.send(env)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(UctpError::Closed),
            Err(_) => {
                warn!(
                    transport = %self.transport,
                    "uctp.coordinator: signaling send timed out — triggering shutdown"
                );
                metrics::counter!(
                    "uctp_envelope_errors_total",
                    "code" => "503".to_string(),
                    "transport" => self.transport
                )
                .increment(1);
                self.cancel.cancel();
                Err(UctpError::Closed)
            }
        }
    }

    async fn emit_event(&self, event: UctpSessionEvent) -> Result<()> {
        match tokio::time::timeout(self.caps.signaling_send_timeout, self.events_tx.send(event))
            .await
        {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(UctpError::Closed),
            Err(_) => {
                metrics::counter!(
                    "uctp_event_delivery_failures_total",
                    "reason" => "timeout",
                    "transport" => self.transport
                )
                .increment(1);
                self.cancel.cancel();
                Err(UctpError::Closed)
            }
        }
    }

    async fn emit_error(
        &self,
        in_reply_to: String,
        code: u16,
        category: &str,
        reason: &str,
    ) -> Result<()> {
        self.emit_error_full(in_reply_to, code, category, reason, None, None)
            .await
    }

    async fn emit_error_full(
        &self,
        in_reply_to: String,
        code: u16,
        category: &str,
        reason: &str,
        sid: Option<String>,
        connid: Option<String>,
    ) -> Result<()> {
        let payload = payloads::control::Error {
            code,
            category: category.into(),
            reason: reason.into(),
            details: serde_json::Value::Null,
        };
        metrics::counter!(
            "uctp_envelope_errors_total",
            "code" => code.to_string(),
            "transport" => self.transport
        )
        .increment(1);
        let mut env = UctpEnvelope::new(MessageType::Error, serde_json::to_value(payload)?)
            .with_in_reply_to(in_reply_to);
        if let Some(s) = sid {
            env = env.with_sid(s);
        }
        if let Some(c) = connid {
            env = env.with_connid(c);
        }
        self.send_out(env).await
    }

    /// Emit `error 505 version-not-supported` for an envelope whose
    /// `v` field is outside the set this server understands. The reply
    /// includes `details.supported = [1]` so the peer can downgrade.
    /// See CONVERSATION_PROTOCOL.md §11.2.
    async fn emit_version_not_supported(&self, env: &UctpEnvelope) -> Result<()> {
        let payload = payloads::control::Error {
            code: 505,
            category: "protocol".into(),
            reason: "version-not-supported".into(),
            details: serde_json::json!({ "supported": [1u8] }),
        };
        metrics::counter!(
            "uctp_envelope_errors_total",
            "code" => "505".to_string(),
            "transport" => self.transport
        )
        .increment(1);
        let mut reply = UctpEnvelope::new(MessageType::Error, serde_json::to_value(payload)?)
            .with_in_reply_to(env.id.clone());
        if let Some(s) = env.sid.clone() {
            reply = reply.with_sid(s);
        }
        if let Some(c) = env.connid.clone() {
            reply = reply.with_connid(c);
        }
        self.send_out(reply).await
    }

    /// Emit `error 404 not-found` for an envelope addressed to an unknown
    /// session or connection id, per plan §3.5. Returns `Ok(())` so
    /// callers can `return self.not_found(...).await` in a single line.
    async fn not_found(&self, env: &UctpEnvelope, kind: &'static str) -> Result<()> {
        self.emit_error_full(
            env.id.clone(),
            404,
            "not-found",
            kind,
            env.sid.clone(),
            env.connid.clone(),
        )
        .await
    }

    // --- Handlers ---

    async fn handle_auth_hello(&self, env: UctpEnvelope) -> Result<()> {
        let _payload: payloads::auth::AuthHello = env.decode_payload()?;
        let challenge = payloads::auth::AuthChallenge {
            nonce: EnvelopeId::new().to_string(),
            accepted_methods: vec!["bearer".into()],
            server_capabilities: {
                let mut caps = serde_json::to_value(crate::UCTP_COMPATIBILITY)?;
                if let Some(handler) = self.application_handler.get() {
                    caps["application_profiles"] = serde_json::json!([handler.profile()]);
                }
                caps
            },
        };
        let reply = UctpEnvelope::new(MessageType::AuthChallenge, serde_json::to_value(challenge)?)
            .with_in_reply_to(env.id);
        self.send_out(reply).await
    }

    /// Record the token just issued in `session` with the configured
    /// [`crate::session_token::SessionTokenStore`], and forget the token it
    /// replaces. No-op without a store.
    async fn store_session_token(
        &self,
        previous: PeerAuthState,
        session: &payloads::auth::AuthSession,
    ) {
        let Some(store) = self.caps.session_token_store.as_ref() else {
            return;
        };
        if let PeerAuthState::Authenticated { session_token, .. } = previous {
            store.remove(&session_token).await;
        }
        let principal = match &*self.peer_auth.lock() {
            PeerAuthState::Authenticated { principal, .. } => principal.clone(),
            PeerAuthState::Unauthenticated => return,
        };
        store
            .insert(
                &session.session_token,
                crate::session_token::StoredSessionToken::new(principal, session.expires_at),
            )
            .await;
    }

    async fn handle_auth_response(&self, env: UctpEnvelope) -> Result<()> {
        let payload: payloads::auth::AuthResponse = env.decode_payload()?;
        // Gap plan §5.1 — AAuth routing. When the peer signals
        // `method = "aauth"` and the coordinator was constructed with
        // an AAuth validator, run the dual-token check; the bearer
        // path stays for every other method (oauth2-dpop, passkey,
        // plain bearer, ...).
        // Set for `session-resume`: the store to consume the token from once
        // every check has passed.
        let mut resume_store = None;
        let validation = if payload.method == crate::session_token::SESSION_RESUME_METHOD {
            // §5.2 reconnect: the credential is a session_token issued on an
            // earlier connection. Each token resumes once. Peek now; the
            // token is consumed only after the owner and resource-binding
            // checks pass, so a refused resume leaves it usable.
            let Some(store) = self.caps.session_token_store.clone() else {
                metrics::counter!(
                    "uctp_session_resumes_total",
                    "outcome" => "not-configured",
                    "transport" => self.transport
                )
                .increment(1);
                return self
                    .emit_error(env.id, 401, "auth", "session-resume-not-configured")
                    .await;
            };
            match store.get(&payload.credential).await {
                Some(record) => {
                    resume_store = Some(store);
                    Ok(record.principal)
                }
                None => {
                    metrics::counter!(
                        "uctp_session_resumes_total",
                        "outcome" => "invalid",
                        "transport" => self.transport
                    )
                    .increment(1);
                    warn!(
                        error_class = "session-resume",
                        "auth.response: session token unknown, used or expired"
                    );
                    return self
                        .emit_error(env.id, 401, "auth", "invalid-session-token")
                        .await;
                }
            }
        } else if payload.method == "aauth" {
            let aauth_span = info_span!(
                "uctp.auth.aauth",
                transport = %self.transport,
            );
            match self.aauth.as_ref() {
                Some(validator) => {
                    validator
                        .validate_principal(
                            &payload.credential,
                            payload.actor_token.as_deref().unwrap_or_default(),
                        )
                        .instrument(aauth_span)
                        .await
                }
                None => {
                    warn!(
                        transport = %self.transport,
                        "auth.aauth: rejected — no AAuthValidator configured"
                    );
                    return self
                        .emit_error(env.id, 401, "auth", "aauth-not-configured")
                        .await;
                }
            }
        } else {
            let bearer_span = info_span!(
                "uctp.auth.bearer",
                method_class = auth_method_diagnostic_class(&payload.method),
                method_present = !payload.method.is_empty(),
                method_bytes = payload.method.len(),
                transport = %self.transport,
            );
            self.bearer
                .validate_principal(&payload.credential)
                .instrument(bearer_span)
                .await
        };
        let validation = validation
            .and_then(with_effective_uctp_expiry)
            .and_then(|principal| {
                let existing_owner = match &*self.peer_auth.lock() {
                    PeerAuthState::Authenticated { principal, .. } => {
                        Some(principal.ownership_key())
                    }
                    PeerAuthState::Unauthenticated => None,
                };
                if existing_owner
                    .as_ref()
                    .is_some_and(|owner| owner != &principal.ownership_key())
                {
                    Err(BearerAuthError::Invalid(
                        "auth.response changes the authenticated peer owner".into(),
                    ))
                } else {
                    Ok(principal)
                }
            });
        match validation {
            Ok(principal) => {
                if let Some(bindings) = self.resource_bindings.get() {
                    if let Err(error) = bindings.authenticate(principal.clone()) {
                        warn!(
                            error_class = "resource-binding-authorization",
                            status_code = error.code,
                            "auth.bearer: resource binding rejected principal"
                        );
                        return self
                            .emit_error(
                                env.id,
                                error.code,
                                resource_binding_error_category(error.code),
                                &error.reason,
                            )
                            .await;
                    }
                }
                if let Some(store) = resume_store {
                    // Consume the token now, and check expiry again: an
                    // external store's take may not.
                    let taken = store
                        .take(&payload.credential)
                        .await
                        .filter(|record| !record.is_expired_at(chrono::Utc::now()));
                    let outcome = if taken.is_some() {
                        "resumed"
                    } else {
                        "invalid"
                    };
                    metrics::counter!(
                        "uctp_session_resumes_total",
                        "outcome" => outcome,
                        "transport" => self.transport
                    )
                    .increment(1);
                    if taken.is_none() {
                        return self
                            .emit_error(env.id, 401, "auth", "invalid-session-token")
                            .await;
                    }
                }
                let assurance = principal.assurance.clone();
                let session = payloads::auth::AuthSession {
                    identity_id: principal.subject.clone(),
                    participant_id: principal.subject.clone(),
                    session_token: format!("tok_{}", uuid::Uuid::new_v4().simple()),
                    expires_at: principal
                        .expires_at
                        .expect("effective UCTP principals always have a finite expiry"),
                    assurance: assurance_label(&assurance).into(),
                    reachability: Vec::new(),
                };
                // Flip the per-peer auth gate (plan §7 G1). Subsequent
                // session/connection/stream envelopes from this peer now
                // pass `require_authenticated`.
                let previous = std::mem::replace(
                    &mut *self.peer_auth.lock(),
                    PeerAuthState::Authenticated {
                        identity_id: session.identity_id.clone(),
                        participant_id: session.participant_id.clone(),
                        assurance: assurance.clone(),
                        principal,
                        session_token: session.session_token.clone(),
                    },
                );
                self.store_session_token(previous, &session).await;
                self.mark_authenticated_seen();
                let reply =
                    UctpEnvelope::new(MessageType::AuthSession, serde_json::to_value(&session)?)
                        .with_in_reply_to(env.id);
                self.send_out(reply).await?;
                self.emit_event(UctpSessionEvent::Authenticated {
                    identity_id: session.identity_id,
                    participant_id: session.participant_id,
                    assurance,
                })
                .await
            }
            Err(_) => {
                warn!(
                    error_class = "credential-validation",
                    "auth.bearer: validation failed"
                );
                self.emit_error(env.id, 401, "auth", "bearer-validation-failed")
                    .await
            }
        }
    }

    async fn handle_session_invite(&self, env: UctpEnvelope) -> Result<()> {
        let mut payload: payloads::session::SessionInvite = env.decode_payload()?;
        let sid_str = env.sid.clone().ok_or(UctpError::MissingField("sid"))?;
        let sid = SessionId::from_string(sid_str.clone());

        let span = info_span!(
            "uctp.session.invite",
            sid = ?CorrelationIdDiagnostic::new(sid.as_str()),
            sender_present = !payload.from.is_empty(),
            transport = %self.transport,
        );

        let participant = self
            .authenticated_participant()
            .ok_or_else(|| UctpError::Auth(BearerAuthError::Invalid("missing principal".into())))?;
        if payload.from != participant {
            warn!(
                transport = %self.transport,
                asserted_sender_present = !payload.from.is_empty(),
                authenticated_participant_present = !participant.is_empty(),
                "uctp.coordinator: replacing untrusted session sender identity"
            );
            metrics::counter!(
                "uctp_payload_identity_overrides_total",
                "field" => "session.from",
                "transport" => self.transport
            )
            .increment(1);
            payload.from = participant;
        }

        // A retransmit may carry a new envelope ID while retaining the same
        // Session ID. Treat the Session ID as the idempotency key: re-emitting
        // `InboundInvite` would make every substrate allocate another core
        // route for the same wire Session.
        if self.sessions.contains_key(&sid) {
            debug!(
                transport = %self.transport,
                sid = ?CorrelationIdDiagnostic::new(sid.as_str()),
                "uctp.coordinator: ignoring duplicate session.invite"
            );
            return Ok(());
        }

        // D1: per-peer Session cap. A peer that floods invites can
        // balloon the `sessions` DashMap; refuse new sessions over the
        // configured cap with `error 429 too-many-sessions`.
        if self.sessions.len() >= self.caps.max_sessions_per_peer {
            warn!(
                transport = %self.transport,
                limit = self.caps.max_sessions_per_peer,
                "uctp.coordinator: refusing session.invite — peer over session cap"
            );
            return self
                .emit_error_full(
                    env.id.clone(),
                    429,
                    "rate-limit",
                    "too-many-sessions",
                    Some(sid_str),
                    None,
                )
                .await;
        }

        // Resolve and authorize the untrusted wire Session ID before any
        // Session machine, handshake timer, or adapter-visible event exists.
        // The substrate event pump repeats this call idempotently to obtain
        // the canonical ID needed for its core Route.
        if let Some(bindings) = self.resource_bindings.get() {
            if let Err(error) = bindings.bind_session(&sid) {
                warn!(
                    transport = %self.transport,
                    wire_sid = ?CorrelationIdDiagnostic::new(sid.as_str()),
                    code = error.code,
                    reason_present = !error.reason.is_empty(),
                    reason_bytes = error.reason.len(),
                    error_class = "resource-binding-authorization",
                    "uctp.coordinator: Session resource authorization rejected invite"
                );
                return self
                    .emit_error_full(
                        env.id,
                        error.code,
                        resource_binding_error_category(error.code),
                        &error.reason,
                        Some(sid_str),
                        None,
                    )
                    .await;
            }
        }

        self.sessions
            .entry(sid.clone())
            .or_insert_with(|| Mutex::new(SessionMachine::new_inviting()));
        self.handshake_started
            .entry(sid.clone())
            .or_insert_with(Instant::now);
        self.refresh_gauges();

        self.emit_event(UctpSessionEvent::InboundInvite {
            cid: env.cid,
            sid,
            from: payload.from,
            to: payload.to,
            medium: payload.medium,
            intent: payload.intent,
            capabilities_offer: payload.capabilities_offer,
        })
        .instrument(span)
        .await
    }

    async fn handle_session_accept(&self, env: UctpEnvelope) -> Result<()> {
        let sid_str = env.sid.clone().ok_or(UctpError::MissingField("sid"))?;
        let sid = SessionId::from_string(sid_str);
        let known = self.sessions.contains_key(&sid);
        if !known {
            return self.not_found(&env, "unknown-sid").await;
        }
        let applied = {
            let machine = self.sessions.get(&sid).expect("contains_key just true");
            let mut m = machine.lock();
            m.apply(SessionInput::AcceptReceived).is_ok()
        };
        if applied {
            // Handshake duration histogram (§3.9).
            if let Some((_, started)) = self.handshake_started.remove(&sid) {
                metrics::histogram!(
                    "uctp_handshake_duration_seconds",
                    "transport" => self.transport,
                    "outcome" => "ok"
                )
                .record(started.elapsed().as_secs_f64());
            }
            self.emit_event(UctpSessionEvent::SessionConnected { sid })
                .await?;
        }
        Ok(())
    }

    async fn handle_session_cancel(&self, env: UctpEnvelope) -> Result<()> {
        let sid_str = env.sid.clone().ok_or(UctpError::MissingField("sid"))?;
        let sid = SessionId::from_string(sid_str);
        let known = self.sessions.contains_key(&sid);
        if !known {
            return self.not_found(&env, "unknown-sid").await;
        }
        let applied = {
            let machine = self.sessions.get(&sid).expect("contains_key just true");
            let mut m = machine.lock();
            m.apply(SessionInput::CancelReceived).is_ok()
        };
        if applied {
            self.emit_event(UctpSessionEvent::SessionEnded {
                sid: sid.clone(),
                reason: "cancelled".into(),
            })
            .await?;
            self.remove_session_resources(&sid);
        }
        Ok(())
    }

    /// `session.reject` (CONVERSATION_PROTOCOL.md §7.2): the peer refuses a
    /// Session that has not been answered. The Session ends with reason
    /// `rejected`; a reject for an answered Session is refused with
    /// `409 protocol/session-not-pending` (use `session.end`).
    async fn handle_session_reject(&self, env: UctpEnvelope) -> Result<()> {
        let Some(sid_str) = env.sid.clone() else {
            return self
                .emit_error_full(env.id, 400, "protocol", "missing-sid", None, env.connid)
                .await;
        };
        let _payload: payloads::session::SessionReject = env.decode_payload()?;
        let sid = SessionId::from_string(sid_str);
        let Some(applied) = self
            .sessions
            .get(&sid)
            .map(|machine| machine.lock().apply(SessionInput::CancelReceived).is_ok())
        else {
            return self.not_found(&env, "unknown-sid").await;
        };
        if !applied {
            return self
                .emit_error_full(
                    env.id,
                    409,
                    "protocol",
                    "session-not-pending",
                    env.sid,
                    env.connid,
                )
                .await;
        }
        self.handshake_started.remove(&sid);
        self.emit_event(UctpSessionEvent::SessionEnded {
            sid: sid.clone(),
            reason: "rejected".into(),
        })
        .await?;
        self.remove_session_resources(&sid);
        Ok(())
    }

    async fn handle_connection_offer(&self, env: UctpEnvelope) -> Result<()> {
        let mut payload: payloads::connection::ConnectionOffer = env.decode_payload()?;
        let sid = SessionId::from_string(env.sid.clone().ok_or(UctpError::MissingField("sid"))?);
        if !self.sessions.contains_key(&sid) {
            return self.not_found(&env, "unknown-sid").await;
        }
        let connid_str = env
            .connid
            .clone()
            .ok_or(UctpError::MissingField("connid"))?;
        let connid = ConnectionId::from_string(connid_str.clone());

        // Broadcast subscriber credentials deliberately retain the minimum
        // `uctp:session` scope needed to establish a receiving Connection.
        // That must not also make them publishers: reject the complete offer
        // before creating connection state or allocating media resources when
        // any stream direction could send media toward the server.
        let receive_only = self.authenticated_principal().is_some_and(|principal| {
            principal
                .scopes
                .iter()
                .any(|scope| scope == UCTP_RECEIVE_ONLY_SCOPE)
        });
        if receive_only
            && payload
                .streams_offered
                .iter()
                .any(|stream| stream.direction != "recvonly")
        {
            return self
                .emit_error_full(
                    env.id.clone(),
                    403,
                    "auth",
                    "receive-only-credential",
                    env.sid.clone(),
                    Some(connid_str),
                )
                .await;
        }

        if payload.streams_offered.len() > self.caps.max_streams_per_connection {
            return self
                .emit_error_full(
                    env.id.clone(),
                    429,
                    "rate-limit",
                    "too-many-streams",
                    env.sid.clone(),
                    Some(connid_str),
                )
                .await;
        }

        if let Some(existing_sid) = self.connection_sessions.get(&connid) {
            if existing_sid.as_str() != sid.as_str() {
                return self
                    .emit_error_full(
                        env.id.clone(),
                        403,
                        "auth",
                        "connection-session-mismatch",
                        env.sid.clone(),
                        Some(connid_str),
                    )
                    .await;
            }
        } else if self.connections.len() >= self.caps.max_connections_per_peer {
            return self
                .emit_error_full(
                    env.id.clone(),
                    429,
                    "rate-limit",
                    "too-many-connections",
                    env.sid.clone(),
                    Some(connid_str),
                )
                .await;
        }

        let participant = self
            .authenticated_participant()
            .ok_or_else(|| UctpError::Auth(BearerAuthError::Invalid("missing principal".into())))?;
        if payload.by_participant != participant {
            warn!(
                transport = %self.transport,
                asserted_participant_present = !payload.by_participant.is_empty(),
                authenticated_participant_present = !participant.is_empty(),
                "uctp.coordinator: replacing untrusted publisher identity"
            );
            metrics::counter!(
                "uctp_payload_identity_overrides_total",
                "field" => "connection.by_participant",
                "transport" => self.transport
            )
            .increment(1);
            payload.by_participant = participant;
        }

        // §8.1 capability negotiation: walk the offer's streams against
        // the local descriptor. Spec §11.2 488 fires when no stream's
        // codec_preferences overlap with what we support. We borrow
        // String -> &str for the StreamOffer<'a> view that
        // negotiate_streams expects.
        let preferences: Vec<Vec<String>> = payload
            .streams_offered
            .iter()
            .map(|s| s.codec_preferences.clone())
            .collect();
        let offers: Vec<StreamOffer<'_>> = payload
            .streams_offered
            .iter()
            .zip(preferences.iter())
            .map(|(s, prefs)| StreamOffer {
                id: s.id.as_str(),
                kind: s.kind.as_str(),
                direction: s.direction.as_str(),
                codec_preferences: prefs.as_slice(),
            })
            .collect();

        match negotiate_streams(offers, &self.local_descriptor) {
            NegotiationOutcome::NotAcceptable488 => {
                metrics::counter!(
                    "uctp_capability_negotiations_total",
                    "outcome" => "488",
                    "transport" => self.transport
                )
                .increment(1);
                // Spec §11.2: emit error 488 in_reply_to the offer. The
                // connection machine is NOT created — the negotiation
                // failed before any state would have been useful.
                return self
                    .emit_error_full(
                        env.id.clone(),
                        488,
                        "capability",
                        "incompatible-capabilities",
                        env.sid.clone(),
                        Some(connid_str),
                    )
                    .await;
            }
            NegotiationOutcome::Ok(negotiated) => {
                // Re-offers replace pending (not-yet-announced) streams, but
                // they do not reset handles already allocated by prior
                // `connection.ready` envelopes. Enforce the cap against the
                // resulting allocation count so a peer cannot add another
                // capped batch with every fresh envelope ID.
                let opened_streams = self
                    .connections
                    .get(&connid)
                    .map(|machine| machine.lock().opened_stream_count())
                    .unwrap_or(0);
                if opened_streams.saturating_add(negotiated.len())
                    > self.caps.max_streams_per_connection
                {
                    return self
                        .emit_error_full(
                            env.id.clone(),
                            429,
                            "rate-limit",
                            "too-many-streams",
                            env.sid.clone(),
                            Some(connid_str.clone()),
                        )
                        .await;
                }

                // C5: open the per-Connection lifetime span here so
                // every subsequent envelope on this connid nests under
                // it. The span lives on the ConnectionMachine and
                // closes when the machine is dropped from
                // `connections` at end-of-call.
                let lifetime_span = info_span!(
                    "uctp.connection.lifetime",
                    connid = ?CorrelationIdDiagnostic::new(connid.as_str()),
                    sid = ?CorrelationIdDiagnostic::optional(env.sid.as_deref()),
                    transport = %self.transport,
                );
                let _lifetime_enter = lifetime_span.clone().entered();

                // Enter the negotiate span synchronously — the rest of
                // this handler does no awaits, so `.entered()` is safe.
                let _span = info_span!(
                    "uctp.connection.negotiate",
                    connid = ?CorrelationIdDiagnostic::new(connid.as_str()),
                    transport = %self.transport,
                )
                .entered();
                // Build the AcceptedStream set: zip the
                // `negotiated` results back against the offer to
                // preserve kind/direction. All streams in one offer
                // share the same publisher (`by_participant`), which
                // we stamp onto each AcceptedStream so the
                // subscription handler can resolve `from_participant`
                // queries against any of them.
                let publisher_participant = payload.by_participant.clone();
                let accepted: Vec<super::connection::AcceptedStream> = negotiated
                    .into_iter()
                    .map(|n| super::connection::AcceptedStream {
                        strm_id: n.stream_id,
                        kind: n.kind,
                        direction: n.direction,
                        chosen_codec: n.chosen_codec,
                        participant: publisher_participant.clone(),
                    })
                    .collect();
                let chosen_codec = accepted
                    .first()
                    .and_then(|stream| stream.chosen_codec.clone());
                let machine_ref = self.connections.entry(connid.clone()).or_insert_with(|| {
                    Mutex::new(ConnectionMachine::new_negotiating_with_span(
                        lifetime_span.clone(),
                    ))
                });
                machine_ref.lock().set_pending_streams(accepted);
                drop(machine_ref);
                self.connection_sessions.insert(connid.clone(), sid.clone());
                self.refresh_gauges();
                metrics::counter!(
                    "uctp_capability_negotiations_total",
                    "outcome" => "ok",
                    "transport" => self.transport
                )
                .increment(1);
                // `EnteredSpan` is !Send; close both synchronous tracing
                // scopes before awaiting event delivery on the spawned driver.
                drop(_span);
                drop(_lifetime_enter);
                self.emit_event(UctpSessionEvent::ConnectionOpened {
                    sid,
                    connid,
                    chosen_codec,
                })
                .await
            }
        }
    }

    async fn handle_connection_answer(&self, env: UctpEnvelope) -> Result<()> {
        if !self.require_connection_binding(&env).await? {
            return Ok(());
        }
        let connid_str = env
            .connid
            .clone()
            .ok_or(UctpError::MissingField("connid"))?;
        let connid = ConnectionId::from_string(connid_str);
        if !self.connections.contains_key(&connid) {
            return self.not_found(&env, "unknown-connid").await;
        }
        // C5: do the state transition inside `lifetime.in_scope` so
        // this handler's tracing nests under the per-Connection span.
        // No `.entered()` guard here — `in_scope` confines the span to
        // a sync closure that holds the MutexGuard, which is safe
        // because the closure doesn't await.
        let machine = self.connections.get(&connid).expect("just checked");
        let lifetime = machine.lock().lifetime_span();
        lifetime.in_scope(|| {
            let mut m = machine.lock();
            let _ = m.apply(ConnectionInput::AnswerReceived);
        });
        Ok(())
    }

    /// Handle `connection.update` (CONVERSATION_PROTOCOL.md §7.4).
    ///
    /// Supported actions (gap plan §4.2):
    /// - `"renegotiate-media"` — runs the §8.1 negotiation algorithm
    ///   against the requested `codec_preferences` and the local
    ///   capability descriptor. On overlap, replies with a
    ///   `connection.update` envelope carrying the chosen codec under
    ///   the same action label. On no overlap, replies with `error 488
    ///   not-acceptable`.
    /// - `"hold"`, `"resume"` — emit [`UctpSessionEvent::PeerHold`] /
    ///   [`UctpSessionEvent::PeerResume`] and `ack`. The adapters stop
    ///   sending server media to a held peer until it resumes.
    /// - `"mute"`, `"unmute"` — emit `ack`.
    /// - Unknown actions — emit `ack` for forward-compat (peers may
    ///   send v1 actions we don't yet recognize).
    ///
    /// Pre-§4.2 the coordinator silently dropped `connection.update`
    /// envelopes; the adapter-level `renegotiate_media` (still a
    /// `NotImplemented` stub at the moment per §4.2 carryover) is the
    /// driver-side counterpart of this handler.
    async fn handle_connection_update(&self, env: UctpEnvelope) -> Result<()> {
        let payload: payloads::connection::ConnectionUpdate = env.decode_payload()?;
        if !self.require_connection_binding(&env).await? {
            return Ok(());
        }
        let connid_str = env
            .connid
            .clone()
            .ok_or(UctpError::MissingField("connid"))?;
        let connid = ConnectionId::from_string(connid_str.clone());
        if !self.connections.contains_key(&connid) {
            return self.not_found(&env, "unknown-connid").await;
        }

        match payload.action.as_str() {
            "renegotiate-media" => {
                let prefs = payload.codec_preferences.clone();
                let stream_ids: Vec<String> = if payload.streams.is_empty() {
                    vec!["strm_audio".into()]
                } else {
                    payload.streams.clone()
                };
                let offers: Vec<StreamOffer<'_>> = stream_ids
                    .iter()
                    .map(|sid| StreamOffer {
                        id: sid.as_str(),
                        kind: "audio",
                        direction: "send-recv",
                        codec_preferences: prefs.as_slice(),
                    })
                    .collect();

                match negotiate_streams(offers, &self.local_descriptor) {
                    NegotiationOutcome::NotAcceptable488 => {
                        metrics::counter!(
                            "uctp_capability_renegotiations_total",
                            "outcome" => "488",
                            "transport" => self.transport
                        )
                        .increment(1);
                        return self
                            .emit_error_full(
                                env.id.clone(),
                                488,
                                "capability",
                                "incompatible-capabilities",
                                env.sid.clone(),
                                Some(connid_str),
                            )
                            .await;
                    }
                    NegotiationOutcome::Ok(results) => {
                        metrics::counter!(
                            "uctp_capability_renegotiations_total",
                            "outcome" => "ok",
                            "transport" => self.transport
                        )
                        .increment(1);
                        // Echo the chosen codec(s) back. The body is a
                        // `connection.update` reply with the same action
                        // label plus the chosen codec under
                        // `codec_preferences` (a single-element list —
                        // the negotiation collapsed the preference
                        // ordering to one). Peers that initiated the
                        // renegotiation use this to drive their
                        // adapter-side codec swap.
                        let chosen: Vec<String> =
                            results.into_iter().filter_map(|r| r.chosen_codec).collect();
                        let reply_payload = payloads::connection::ConnectionUpdate {
                            action: "renegotiate-media".into(),
                            streams: stream_ids,
                            codec_preferences: chosen,
                            details: serde_json::Value::Null,
                        };
                        let mut reply = UctpEnvelope::new(
                            MessageType::ConnectionUpdate,
                            serde_json::to_value(reply_payload)?,
                        )
                        .with_in_reply_to(env.id.clone())
                        .with_connid(connid_str);
                        if let Some(s) = env.sid.clone() {
                            reply = reply.with_sid(s);
                        }
                        return self.send_out(reply).await;
                    }
                }
            }
            action @ (crate::substrate::HOLD_ACTION | crate::substrate::RESUME_ACTION) => {
                // §7.4 hold/resume. Surface it to the adapter (which gates
                // server media and tells the orchestrator), then ack exactly
                // as before so existing peers see no wire change.
                let Some(sid) = self
                    .connection_sessions
                    .get(&connid)
                    .map(|entry| entry.clone())
                else {
                    return self.not_found(&env, "unknown-connid").await;
                };
                let event = if action == crate::substrate::HOLD_ACTION {
                    UctpSessionEvent::PeerHold {
                        sid,
                        connid: connid.clone(),
                    }
                } else {
                    UctpSessionEvent::PeerResume {
                        sid,
                        connid: connid.clone(),
                    }
                };
                self.emit_event(event).await?;
                let ack = UctpEnvelope::new(MessageType::Ack, serde_json::Value::Null)
                    .with_in_reply_to(env.id.clone());
                let ack = if let Some(s) = env.sid.clone() {
                    ack.with_sid(s)
                } else {
                    ack
                };
                return self.send_out(ack.with_connid(connid_str)).await;
            }
            crate::substrate::TRANSFER_ACTION => {
                // §7.4 transfer: the peer asks for this Connection to be
                // transferred. Validate the target, surface it, then ack.
                let Some(sid) = self
                    .connection_sessions
                    .get(&connid)
                    .map(|entry| entry.clone())
                else {
                    return self.not_found(&env, "unknown-connid").await;
                };
                let request =
                    match crate::substrate::UctpTransferRequest::from_details(&payload.details) {
                        Ok(request) => request,
                        Err(_) => {
                            return self
                                .emit_error_full(
                                    env.id.clone(),
                                    400,
                                    "protocol",
                                    "invalid-transfer-target",
                                    env.sid.clone(),
                                    Some(connid_str),
                                )
                                .await;
                        }
                    };
                metrics::counter!(
                    "uctp_transfer_requests_total",
                    "kind" => if request.is_attended() { "attended" } else { "blind" },
                    "transport" => self.transport
                )
                .increment(1);
                self.emit_event(UctpSessionEvent::PeerTransferRequested {
                    sid,
                    connid: connid.clone(),
                    request,
                })
                .await?;
                return self.ack_connection_update(&env, connid_str).await;
            }
            crate::substrate::TRANSFER_STATUS_ACTION => {
                let Some(sid) = self
                    .connection_sessions
                    .get(&connid)
                    .map(|entry| entry.clone())
                else {
                    return self.not_found(&env, "unknown-connid").await;
                };
                let Some((status_code, reason)) =
                    crate::substrate::parse_transfer_status(&payload.details)
                else {
                    return self
                        .emit_error_full(
                            env.id.clone(),
                            400,
                            "protocol",
                            "invalid-transfer-status",
                            env.sid.clone(),
                            Some(connid_str),
                        )
                        .await;
                };
                self.emit_event(UctpSessionEvent::PeerTransferStatus {
                    sid,
                    connid: connid.clone(),
                    status_code,
                    reason,
                })
                .await?;
                return self.ack_connection_update(&env, connid_str).await;
            }
            // Forward-compat: ack any other (or unknown) action.
            _ => {
                let ack = UctpEnvelope::new(MessageType::Ack, serde_json::Value::Null)
                    .with_in_reply_to(env.id.clone());
                let ack = if let Some(s) = env.sid.clone() {
                    ack.with_sid(s)
                } else {
                    ack
                };
                let ack = ack.with_connid(connid_str);
                return self.send_out(ack).await;
            }
        }
    }

    async fn ack_connection_update(&self, env: &UctpEnvelope, connid: String) -> Result<()> {
        let mut ack = UctpEnvelope::new(MessageType::Ack, serde_json::Value::Null)
            .with_in_reply_to(env.id.clone());
        if let Some(s) = env.sid.clone() {
            ack = ack.with_sid(s);
        }
        self.send_out(ack.with_connid(connid)).await
    }

    fn allocate_peer_stream_local_ids(&self, count: usize) -> Result<Vec<u16>> {
        let mut next = self.next_stream_local_id.lock();
        let count = u32::try_from(count).map_err(|_| UctpError::StreamHandleExhausted)?;
        let end = (*next)
            .checked_add(count)
            .ok_or(UctpError::StreamHandleExhausted)?;
        if end > u16::MAX as u32 + 1 {
            return Err(UctpError::StreamHandleExhausted);
        }
        let ids = (*next..end).map(|value| value as u16).collect();
        *next = end;
        Ok(ids)
    }

    async fn bind_media_streams(
        &self,
        sid: &SessionId,
        connid: &ConnectionId,
        streams: &[super::connection::AcceptedStream],
    ) -> Result<Vec<u16>> {
        if streams.is_empty() {
            return Ok(Vec::new());
        }
        let ids = if self.external_media_binding.load(Ordering::Acquire) {
            let (reply, response) = tokio::sync::oneshot::channel();
            self.emit_event(UctpSessionEvent::BindMediaStreams {
                sid: sid.clone(),
                connid: connid.clone(),
                streams: streams.to_vec(),
                reply,
            })
            .await?;
            tokio::time::timeout(self.caps.signaling_send_timeout, response)
                .await
                .map_err(|_| UctpError::Timeout)?
                .map_err(|_| UctpError::Closed)??
        } else {
            self.allocate_peer_stream_local_ids(streams.len())?
        };

        if ids.len() != streams.len() {
            return Err(UctpError::InvalidStreamBinding("binding-count-mismatch"));
        }
        for (index, local_id) in ids.iter().enumerate() {
            if *local_id == 0 {
                return Err(UctpError::InvalidStreamBinding("zero-local-id"));
            }
            if ids[..index].contains(local_id) {
                return Err(UctpError::InvalidStreamBinding(
                    "duplicate-local-id-in-binding",
                ));
            }
        }
        // Validate the complete batch before reserving any ID. A malformed
        // external response must not poison otherwise valid IDs and prevent a
        // corrected `connection.ready` retry.
        let mut announced = self.announced_stream_local_ids.lock();
        if ids.iter().any(|local_id| announced.contains_key(local_id)) {
            return Err(UctpError::InvalidStreamBinding(
                "peer-local-id-already-announced",
            ));
        }
        for local_id in &ids {
            announced.insert(*local_id, connid.clone());
        }
        Ok(ids)
    }

    async fn handle_connection_ready(&self, env: UctpEnvelope) -> Result<()> {
        if !self.require_connection_binding(&env).await? {
            return Ok(());
        }
        let connid_str = env
            .connid
            .clone()
            .ok_or(UctpError::MissingField("connid"))?;
        let connid = ConnectionId::from_string(connid_str.clone());
        let sid_str = env.sid.clone().ok_or(UctpError::MissingField("sid"))?;
        let sid = SessionId::from_string(sid_str.clone());
        if !self.connections.contains_key(&connid) {
            return self.not_found(&env, "unknown-connid").await;
        }
        // Apply the state transitions and drain pending streams while
        // holding the per-machine lock. Drop the lock before any
        // outbound send so we don't hold it across awaits.
        // C5: capture the lifetime span at the same time so the
        // outbound `stream.opened` emissions and the publisher
        // registration calls below nest under it.
        let (pending, lifetime_span) = {
            let machine = self.connections.get(&connid).expect("just checked");
            let mut m = machine.lock();
            let _ = m.apply(ConnectionInput::ReadyReceived);
            // Allocate stream_local_ids for the streams that survived
            // negotiation. The first call returns the set; subsequent
            // calls (duplicate connection.ready) return empty.
            (m.take_pending_streams(), m.lifetime_span())
        };

        let local_ids = match self.bind_media_streams(&sid, &connid, &pending).await {
            Ok(ids) => ids,
            Err(error) => {
                if let Some(machine) = self.connections.get(&connid) {
                    machine.lock().restore_pending_streams(pending);
                }
                return Err(error);
            }
        };
        if let Some(machine) = self.connections.get(&connid) {
            let mut machine = machine.lock();
            for (stream, local_id) in pending.iter().zip(&local_ids) {
                if let Err(error) = machine.bind_stream(
                    *local_id,
                    crate::ids::StreamId::from_string(stream.strm_id.clone()),
                ) {
                    machine.restore_pending_streams(pending.clone());
                    return Err(error);
                }
            }
        }
        // C5: wrap the async tail under the per-Connection lifetime
        // span via `.instrument`. A sync `.entered()` guard isn't
        // Send-safe across the `send_out(...).await` in the loop
        // below, so the future-based approach is correct here.
        async move {
            if let Some(machine) = self.sessions.get(&sid) {
                let mut m = machine.lock();
                // Idempotent: ConnectionReady on an already-Active session
                // is a no-op.
                let _ = m.apply(SessionInput::ConnectionReady);
            }

            // Emit `stream.opened` per allocated stream and register
            // the publisher in whatever subscription handler is
            // configured. CONVERSATION_PROTOCOL.md §7.4: server
            // announces the stream_local_id here.
            for (stream, local_id) in pending.into_iter().zip(local_ids) {
                let stream_info = payloads::stream::StreamInfo {
                    strm_id: stream.strm_id.clone(),
                    kind: stream.kind.clone(),
                    codec: stream
                        .chosen_codec
                        .as_ref()
                        .map(|c| serde_json::json!({ "name": c }))
                        .unwrap_or(serde_json::Value::Null),
                    direction: stream.direction.clone(),
                    stream_local_id: local_id,
                    opened_at: chrono::Utc::now(),
                };
                let opened_env = UctpEnvelope::new(
                    MessageType::StreamOpened,
                    serde_json::to_value(payloads::stream::StreamOpened {
                        stream: stream_info,
                    })?,
                )
                .with_sid(sid_str.clone())
                .with_connid(connid_str.clone());
                self.send_out(opened_env).await?;
                let codec = stream
                    .chosen_codec
                    .as_ref()
                    .map(|name| rvoip_core::capability::CodecInfo::from_name_with_defaults(name));
                // `recvonly` is the subscriber-side receive path. Registering
                // it as a publisher would let a receive-only credential
                // create a misleading shared-registry row even though it is
                // not authorized to publish media.
                if stream.direction != "recvonly" {
                    self.subscription_handler.register_publisher(
                        super::subscription::PublisherInfo {
                            sid: &sid,
                            strm_id: &stream.strm_id,
                            connection: &connid,
                            participant: &stream.participant,
                            kind: &stream.kind,
                            codec,
                        },
                    );
                }
            }

            self.emit_event(UctpSessionEvent::ConnectionConnected { sid, connid })
                .await
        }
        .instrument(lifetime_span)
        .await
    }

    async fn handle_stream_subscribe(&self, env: UctpEnvelope) -> Result<()> {
        let mut payload: payloads::stream::StreamSubscribe = env.decode_payload()?;
        if !self.require_connection_binding(&env).await? {
            return Ok(());
        }
        if let Some(participant) = self.authenticated_participant() {
            payload.by_participant = participant;
        }
        let sid_str = env.sid.clone().ok_or(UctpError::MissingField("sid"))?;
        let connid_str = env
            .connid
            .clone()
            .ok_or(UctpError::MissingField("connid"))?;
        let sid = SessionId::from_string(sid_str);
        let subscriber = ConnectionId::from_string(connid_str);

        match self
            .subscription_handler
            .subscribe(&sid, &subscriber, &payload)
        {
            SubscriptionOutcome::Ok => {
                let ack = UctpEnvelope::new(
                    MessageType::Ack,
                    serde_json::to_value(payloads::control::Ack::default())?,
                )
                .with_in_reply_to(env.id)
                .with_sid(sid.to_string())
                .with_connid(subscriber.to_string());
                self.send_out(ack).await
            }
            SubscriptionOutcome::Reject { code, reason } => {
                self.emit_error_full(
                    env.id.clone(),
                    code,
                    if code == 404 {
                        "not-found"
                    } else {
                        "transient"
                    },
                    &reason,
                    Some(sid.to_string()),
                    Some(subscriber.to_string()),
                )
                .await
            }
        }
    }

    async fn handle_stream_unsubscribe(&self, env: UctpEnvelope) -> Result<()> {
        let payload: payloads::stream::StreamUnsubscribe = env.decode_payload()?;
        if !self.require_connection_binding(&env).await? {
            return Ok(());
        }
        let sid_str = env.sid.clone().ok_or(UctpError::MissingField("sid"))?;
        let connid_str = env
            .connid
            .clone()
            .ok_or(UctpError::MissingField("connid"))?;
        let sid = SessionId::from_string(sid_str);
        let subscriber = ConnectionId::from_string(connid_str);

        match self
            .subscription_handler
            .unsubscribe(&sid, &subscriber, &payload)
        {
            SubscriptionOutcome::Ok => {
                let ack = UctpEnvelope::new(
                    MessageType::Ack,
                    serde_json::to_value(payloads::control::Ack::default())?,
                )
                .with_in_reply_to(env.id)
                .with_sid(sid.to_string())
                .with_connid(subscriber.to_string());
                self.send_out(ack).await
            }
            SubscriptionOutcome::Reject { code, reason } => {
                self.emit_error_full(
                    env.id.clone(),
                    code,
                    if code == 404 {
                        "not-found"
                    } else {
                        "transient"
                    },
                    &reason,
                    Some(sid.to_string()),
                    Some(subscriber.to_string()),
                )
                .await
            }
        }
    }

    async fn handle_end(&self, env: UctpEnvelope) -> Result<()> {
        match env.msg_type.clone() {
            MessageType::ConnectionEnd => self.handle_connection_end(env).await,
            MessageType::SessionEnd => self.handle_session_end(env).await,
            _ => Ok(()),
        }
    }

    /// End exactly one Connection. The protocol permits a connid-only
    /// envelope, so derive its Session from the immutable binding table and
    /// validate an optional sid when one is supplied.
    async fn handle_connection_end(&self, env: UctpEnvelope) -> Result<()> {
        let Some(connid_str) = env.connid.as_deref() else {
            return self
                .emit_error_full(env.id, 400, "protocol", "missing-connid", env.sid, None)
                .await;
        };
        let connid = ConnectionId::from_string(connid_str.to_owned());
        let Some(sid) = self
            .connection_sessions
            .get(&connid)
            .map(|entry| entry.clone())
        else {
            return self.not_found(&env, "unknown-connid").await;
        };
        if env
            .sid
            .as_deref()
            .is_some_and(|asserted_sid| asserted_sid != sid.as_str())
        {
            return self
                .emit_error_full(
                    env.id,
                    403,
                    "auth",
                    "connection-session-mismatch",
                    env.sid,
                    env.connid,
                )
                .await;
        }

        if let Some(machine) = self.connections.get(&connid) {
            let _ = machine.lock().apply(ConnectionInput::EndReceived);
        }
        self.remove_connection_resources(&connid);
        self.refresh_gauges();
        self.emit_event(UctpSessionEvent::ConnectionEnded {
            sid,
            connid,
            reason: "peer-ended".into(),
        })
        .await
    }

    /// End a Session and every Connection it owns. This remains distinct from
    /// `connection.end`, which must never remove sibling Connections.
    async fn handle_session_end(&self, env: UctpEnvelope) -> Result<()> {
        let Some(sid_str) = env.sid.as_deref() else {
            return self
                .emit_error_full(env.id, 400, "protocol", "missing-sid", None, env.connid)
                .await;
        };
        let sid = SessionId::from_string(sid_str.to_owned());
        if !self.sessions.contains_key(&sid) {
            return self.not_found(&env, "unknown-sid").await;
        }
        if env.connid.is_some() && !self.require_connection_binding(&env).await? {
            return Ok(());
        }

        let asserted_connection = env
            .connid
            .as_deref()
            .map(|connid| ConnectionId::from_string(connid.to_owned()));
        if let Some(connid) = asserted_connection.as_ref() {
            if let Some(machine) = self.connections.get(connid) {
                let _ = machine.lock().apply(ConnectionInput::EndReceived);
            }
        }
        if let Some(machine) = self.sessions.get(&sid) {
            let mut machine = machine.lock();
            let _ = machine.apply(SessionInput::EndReceived);
            let _ = machine.apply(SessionInput::LastConnectionEnded);
        }
        if let Some(connid) = asserted_connection {
            self.emit_event(UctpSessionEvent::ConnectionEnded {
                sid: sid.clone(),
                connid,
                reason: "peer-ended".into(),
            })
            .await?;
        }
        self.emit_event(UctpSessionEvent::SessionEnded {
            sid: sid.clone(),
            reason: "peer-ended".into(),
        })
        .await?;
        self.remove_session_resources(&sid);
        Ok(())
    }

    /// Handle inbound `dtmf.send` (peer pressed digits) per
    /// CONVERSATION_PROTOCOL.md §7.5. Emits `UctpSessionEvent::Dtmf`
    /// so the adapter can translate to `AdapterEvent::Dtmf` and the
    /// orchestrator surfaces it on the event bus as
    /// `Event::DtmfReceived`. Plan C2.
    ///
    /// An envelope addressed to an unknown connid produces `error 404
    /// not-found/unknown-connid` to match the rest of the connection-
    /// scoped handlers.
    async fn handle_dtmf_send(&self, env: UctpEnvelope) -> Result<()> {
        let payload: payloads::control::DtmfSend = env.decode_payload()?;
        if !self.require_connection_binding(&env).await? {
            return Ok(());
        }
        let connid_str = env
            .connid
            .clone()
            .ok_or(UctpError::MissingField("connid"))?;
        let connid = ConnectionId::from_string(connid_str);
        if !self.connections.contains_key(&connid) {
            return self.not_found(&env, "unknown-connid").await;
        }
        self.emit_event(UctpSessionEvent::Dtmf {
            connid,
            digits: payload.digits,
            duration_ms: payload.duration_ms,
            method: payload.method,
        })
        .await
    }

    async fn handle_message_send(&self, env: UctpEnvelope) -> Result<()> {
        let payload: payloads::message::MessageSend = match env.decode_payload() {
            Ok(payload) => payload,
            Err(_) => {
                return self
                    .emit_error(env.id.clone(), 400, "protocol", "malformed-data-message")
                    .await
                    .or_else(|_| Ok(()));
            }
        };
        let message = match payload.to_data_message() {
            Ok(message) => message,
            Err(payloads::message::MessagePayloadError::UnsupportedReliability) => {
                return self
                    .emit_error(env.id.clone(), 422, "capability", "unsupported-reliability")
                    .await
                    .or_else(|_| Ok(()));
            }
            Err(_) => {
                return self
                    .emit_error(env.id.clone(), 400, "protocol", "invalid-data-message")
                    .await
                    .or_else(|_| Ok(()));
            }
        };
        if !self.require_connection_binding(&env).await? {
            return Ok(());
        }
        let connid_str = env
            .connid
            .clone()
            .ok_or(UctpError::MissingField("connid"))?;
        let connid = ConnectionId::from_string(connid_str);
        if !self.connections.contains_key(&connid) {
            return self.not_found(&env, "unknown-connid").await;
        }
        self.emit_event(UctpSessionEvent::DataMessage { connid, message })
            .await
    }

    /// Handle inbound `auth.refresh` — plan D4. Validates the new
    /// credential, updates `PeerAuthState` on success, and replies
    /// with a fresh `auth.session` envelope. On validation failure
    /// the existing session is preserved (the peer can retry); a
    /// `401 auth/refresh-failed` error is returned but the gate
    /// stays open for envelopes still validating under the prior
    /// token, so a momentary refresh hiccup doesn't drop the call.
    async fn handle_auth_refresh(&self, env: UctpEnvelope) -> Result<()> {
        let payload: payloads::auth::AuthRefresh = env.decode_payload()?;
        let prior = match &*self.peer_auth.lock() {
            PeerAuthState::Authenticated {
                identity_id,
                participant_id,
                principal,
                ..
            } => Some((
                identity_id.clone(),
                participant_id.clone(),
                principal.ownership_key(),
            )),
            PeerAuthState::Unauthenticated => None,
        };
        let Some((identity_id, participant_id, prior_owner)) = prior else {
            return self.emit_error(env.id, 401, "auth", "refresh-failed").await;
        };

        let refresh_span = info_span!(
            "uctp.auth.refresh",
            method_class = auth_method_diagnostic_class(&payload.method),
            method_present = !payload.method.is_empty(),
            method_bytes = payload.method.len(),
            transport = %self.transport,
        );
        let validation = if payload.method == "aauth" {
            match self.aauth.as_ref() {
                Some(validator) => {
                    validator
                        .validate_principal(
                            &payload.credential,
                            payload.actor_token.as_deref().unwrap_or_default(),
                        )
                        .instrument(refresh_span)
                        .await
                }
                None => Err(BearerAuthError::Invalid(
                    "AAuth refresh requested without an AAuth validator".into(),
                )),
            }
        } else {
            self.bearer
                .validate_principal(&payload.credential)
                .instrument(refresh_span)
                .await
        }
        .and_then(with_effective_uctp_expiry)
        .and_then(|principal| {
            if principal.ownership_key() == prior_owner {
                Ok(principal)
            } else {
                Err(BearerAuthError::Invalid(
                    "refresh credential changes principal ownership".into(),
                ))
            }
        });
        match validation {
            Ok(principal) => {
                if let Some(bindings) = self.resource_bindings.get() {
                    if let Err(error) = bindings.authenticate(principal.clone()) {
                        warn!(
                            error_class = "resource-binding-authorization",
                            status_code = error.code,
                            "auth.refresh: resource binding rejected refreshed principal"
                        );
                        return self
                            .emit_error(
                                env.id,
                                error.code,
                                resource_binding_error_category(error.code),
                                &error.reason,
                            )
                            .await;
                    }
                }
                let assurance = principal.assurance.clone();
                let session = payloads::auth::AuthSession {
                    identity_id: identity_id.clone(),
                    participant_id: participant_id.clone(),
                    session_token: format!("tok_{}", uuid::Uuid::new_v4().simple()),
                    expires_at: principal
                        .expires_at
                        .expect("effective UCTP principals always have a finite expiry"),
                    assurance: assurance_label(&assurance).into(),
                    reachability: Vec::new(),
                };
                // Update the auth gate with the refreshed assurance.
                let previous = std::mem::replace(
                    &mut *self.peer_auth.lock(),
                    PeerAuthState::Authenticated {
                        identity_id: identity_id.clone(),
                        participant_id: participant_id.clone(),
                        assurance: assurance.clone(),
                        principal,
                        session_token: session.session_token.clone(),
                    },
                );
                self.store_session_token(previous, &session).await;
                let reply =
                    UctpEnvelope::new(MessageType::AuthSession, serde_json::to_value(&session)?)
                        .with_in_reply_to(env.id);
                self.send_out(reply).await?;
                self.emit_event(UctpSessionEvent::Authenticated {
                    identity_id,
                    participant_id,
                    assurance,
                })
                .await
            }
            Err(_) => {
                warn!(
                    error_class = "credential-validation",
                    "auth.refresh: validation failed; existing session preserved"
                );
                // 401 with a distinct reason so the peer can
                // distinguish a failed refresh from a failed initial
                // auth. Existing PeerAuthState is intentionally left
                // alone — the peer keeps using its current token
                // until it actually expires.
                self.emit_error(env.id, 401, "auth", "refresh-failed").await
            }
        }
    }

    /// Handle inbound `connection.quality` per CONVERSATION_PROTOCOL.md
    /// §10.3. The envelope carries a snapshot per Stream; this emits
    /// one `UctpSessionEvent::Quality` per Stream so adapters can
    /// translate to `AdapterEvent::Quality` and the orchestrator
    /// publishes `Event::MediaQuality`. Plan C2.
    ///
    /// `loss_pct` is preserved verbatim; `mos` is wrapped in `Some`
    /// (the wire payload's `mos` is `f32`, but the rvoip-core
    /// `QualitySnapshot::mos` is `Option<f32>` so consumers can
    /// distinguish "no MOS reported" from "MOS == 0.0").
    async fn handle_connection_quality(&self, env: UctpEnvelope) -> Result<()> {
        let payload: payloads::connection::ConnectionQuality = env.decode_payload()?;
        if !self.require_connection_binding(&env).await? {
            return Ok(());
        }
        let connid_str = env
            .connid
            .clone()
            .ok_or(UctpError::MissingField("connid"))?;
        let connid = ConnectionId::from_string(connid_str);
        if !self.connections.contains_key(&connid) {
            return self.not_found(&env, "unknown-connid").await;
        }
        for stream in payload.streams {
            let snapshot = rvoip_core::stream::QualitySnapshot {
                jitter_ms: stream.jitter_ms as f32,
                packet_loss_pct: stream.loss_pct,
                mos: Some(stream.mos),
                ..Default::default()
            };
            self.emit_event(UctpSessionEvent::Quality {
                connid: connid.clone(),
                strm_id: stream.strm_id,
                snapshot,
                rtt_ms: stream.rtt_ms,
                bitrate_bps: stream.bitrate_bps,
            })
            .await?;
        }
        Ok(())
    }
}

/// Whether an envelope type may be a profile command (CONVERSATION_PROTOCOL.md
/// §17.2): never a handshake (`auth.*`, known or not) or a non-command reply
/// (`ack`, `error`). Evaluated only when a handler is installed.
#[inline]
fn is_profile_eligible(msg_type: &MessageType) -> bool {
    !matches!(
        msg_type,
        MessageType::AuthHello
            | MessageType::AuthChallenge
            | MessageType::AuthResponse
            | MessageType::AuthSession
            | MessageType::AuthKeepalive
            | MessageType::AuthBye
            | MessageType::AuthRefresh
            | MessageType::Ack
            | MessageType::Error
    ) && !matches!(msg_type, MessageType::Unknown(kind) if kind.starts_with("auth."))
}

fn resource_binding_error_category(code: u16) -> &'static str {
    match code {
        401 | 403 => "auth",
        404 => "not-found",
        429 => "rate-limit",
        503 => "transient",
        _ => "protocol",
    }
}

/// Bounded auth method class for logs and traces. The wire value remains
/// available to routing, but unknown peer-controlled spellings never become
/// diagnostic fields or metric labels.
fn auth_method_diagnostic_class(method: &str) -> &'static str {
    match method {
        "bearer" => "bearer",
        "oauth2-dpop" => "oauth2-dpop",
        "passkey" => "passkey",
        "aauth" => "aauth",
        _ => "other",
    }
}

fn with_effective_uctp_expiry(
    mut principal: AuthenticatedPrincipal,
) -> std::result::Result<AuthenticatedPrincipal, BearerAuthError> {
    principal = ensure_principal_active(principal)?;
    if principal.expires_at.is_none() {
        principal.expires_at = Some(chrono::Utc::now() + chrono::Duration::hours(1));
    }
    Ok(principal)
}

/// Map a typed `IdentityAssurance` to the wire-format string used in
/// `auth.session.payload.assurance`.
fn assurance_label(a: &rvoip_core::identity::IdentityAssurance) -> &'static str {
    use rvoip_core::identity::IdentityAssurance::*;
    match a {
        Anonymous => "anonymous",
        Pseudonymous { .. } => "pseudonymous",
        Identified { .. } => "identified",
        TaskScoped { .. } => "task-scoped",
        UserAuthorized { .. } => "user-authorized",
        // D2 — DTLS fingerprint binding is key-binding without a
        // real-world identity, so on the wire it maps to "pseudonymous"
        // (matches `AssuranceLevel::from_core`).
        DtlsFingerprint { .. } => "pseudonymous",
    }
}

#[cfg(test)]
mod diagnostic_tests {
    use super::auth_method_diagnostic_class;

    #[test]
    fn auth_method_diagnostic_class_is_bounded_for_malicious_values() {
        for (method, expected) in [
            ("bearer", "bearer"),
            ("oauth2-dpop", "oauth2-dpop"),
            ("passkey", "passkey"),
            ("aauth", "aauth"),
            ("unknown", "other"),
        ] {
            assert_eq!(auth_method_diagnostic_class(method), expected);
        }

        let canary = "uctp-method-malicious-canary\r\nAuthorization: exposed";
        let rendered = auth_method_diagnostic_class(canary);
        assert_eq!(rendered, "other");
        assert!(!rendered.contains(canary));
    }
}
