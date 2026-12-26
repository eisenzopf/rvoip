//! High-level app/gateway API.
//!
//! This module composes the lower-level `rvoip-core`, SIP, and WebRTC
//! surfaces into a product-shaped server runtime. It is intentionally above
//! `rvoip-core`: the core crate remains transport-agnostic, while this facade
//! module is allowed to own adapter startup, SIP registrar resolution, browser
//! signaling, message callbacks, assignment policy, and voice escalation.

mod agent;
mod call;
mod control;
mod dial;
mod leg;
#[cfg(test)]
mod multi_call_tests;
#[cfg(test)]
mod old_names_tests;
mod routing;
mod uctp;
#[cfg(test)]
mod uctp_tests;

pub use agent::{Agent, AgentEndReason, ConnectedAgent};
pub use call::{Call, CallEndReason, CallId, CallState, CallerInfo};
pub use control::{CallRecording, TransferOutcome};
pub use dial::Dial;
pub use leg::{ConnectedLeg, LegEndReason};
/// The former name of [`UserDirectory`]. It will be removed in 0.7.
pub use routing::UserDirectory as EmployeeDirectory;
pub use routing::{
    AssignmentPolicy, CallDecision, CallRouter, IncomingCall, RejectReason, UserContact,
    UserDirectory,
};

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use axum::{
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Redirect},
    routing::get,
    Router,
};
use call::CallRegistry;
use dashmap::DashMap;
use rvoip_auth_core::BearerValidator;
use rvoip_core::adapter::ConnectionAdapter;
/// Why the app ends a call, for [`Call::end`].
pub use rvoip_core::adapter::EndReason;
use rvoip_core::config::Config as CoreConfig;
use rvoip_core::events::Event;
use rvoip_core::ids::{AiAttachmentId, ConnectionId, ConversationId, MessageId, TenantId};
use rvoip_core::inbound_admission::InboundAdmission;
use rvoip_core::operational_events::{
    OperationalEndReason, OperationalEvent, OperationalEventKind, OperationalEventStreamHealth,
    OperationalFailureReason,
};
use rvoip_core::orchestrator::Orchestrator;
use rvoip_core_traits::identity::{
    AuthenticatedPrincipal, AuthenticationMethod, IdentityAssurance,
};
use rvoip_sip::server::contact_resolver::{
    ContactRequest, ContactResolver, RegistrarContactResolver,
};
use rvoip_sip::{
    Config as LowSipConfig, IpNet, ProfiledSipAdapter, SipAdapter, SipEgressProfileRegistration,
    SipInboundContextPolicy, SipListenerAuthPolicy, SipNatConfig, SipProfileRevision, SipTlsMode,
    UnifiedCoordinator,
};
use rvoip_webrtc::{
    Nat1To1CandidateType, UdpPortRangeConfig, WebRtcAdapter, WebRtcConfig as LowWebRtcConfig,
    WebRtcServer, WebRtcServerBuilder,
};
use std::sync::atomic::{AtomicBool, Ordering};
use thiserror::Error;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc, Semaphore};

/// Result type returned by the high-level app API.
pub type AppResult<T> = std::result::Result<T, AppError>;

/// Error type returned by the high-level app API.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum AppError {
    /// A configured socket address could not be parsed.
    #[error("invalid bind address `{addr}`: {source}")]
    InvalidBind {
        /// The string address supplied by the caller.
        addr: String,
        /// The parser error.
        source: std::net::AddrParseError,
    },

    /// The user is on another call. Only a user reached through an
    /// existing WebRTC or UCTP connection is ever busy; a SIP phone answers
    /// busy itself.
    #[error("user `{0}` is on another call")]
    EmployeeBusy(String),

    /// The user was rung but never answered: no answer in time, declined,
    /// or the call to them failed.
    #[error("user `{employee}` did not answer: {reason}")]
    EmployeeUnavailable {
        /// The user's name.
        employee: String,
        /// Why, in fixed words that carry no caller data.
        reason: String,
    },

    /// The UCTP listener failed to start.
    #[error("UCTP error: {0}")]
    Uctp(String),

    /// A role, capability, or routing decision was rejected by policy.
    #[error("policy rejected request: {0}")]
    Policy(String),

    /// The assigned user cannot currently be reached for voice.
    #[error("no routeable voice contact for `{0}`")]
    NoVoiceContact(String),

    /// The target of [`Call::transfer`] did not take the call.
    #[error("the transfer failed with status {status_code}")]
    TransferFailed {
        /// The final SIP status the caller's phone reported.
        status_code: u16,
    },

    /// The call is over.
    #[error("the call has ended")]
    CallEnded,

    /// The call [`RvoipApp::dial`] placed was not answered.
    #[error("the call was not answered: {reason}")]
    NotAnswered {
        /// What went wrong, for a log.
        reason: String,
    },

    /// [`RvoipApp::adopt`] turned the caller away, and told the caller so; or
    /// the app is draining, full or over a quota and [`RvoipApp::dial`] did
    /// not place the call.
    #[error("the call was turned away: {0:?}")]
    CallRefused(RejectCause),

    /// The configured WebRTC server did not expose a WS signaling address.
    #[error("WebRTC WS signaling address is unavailable")]
    MissingWebRtcWsAddress,

    /// A WebRTC service failed.
    #[error("WebRTC error: {0}")]
    WebRtc(String),

    /// A SIP service failed.
    #[error("SIP error: {0}")]
    Sip(String),

    /// A SIP registrar contact lookup failed.
    #[error("SIP contact resolution failed: {0}")]
    ContactResolution(String),

    /// A core orchestration operation failed.
    #[error(transparent)]
    Core(#[from] rvoip_core::RvoipError),

    /// An I/O operation failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Logical application role.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Role {
    /// The former name of [`Role::Caller`].
    #[deprecated(since = "0.6.1", note = "use `Role::Caller`")]
    Customer,
    /// The former name of [`Role::User`].
    #[deprecated(since = "0.6.1", note = "use `Role::User`")]
    Employee,
}

// Constants, because renaming the variants would break code written for 0.6.0.
// They become the variants in 0.7.
#[allow(deprecated, non_upper_case_globals)]
impl Role {
    /// Whoever connects to the app to start a call.
    pub const Caller: Self = Self::Customer;
    /// A named person or service of the app that callers are connected to.
    pub const User: Self = Self::Employee;
}

/// Application-level capability.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Capability {
    /// Text messages.
    Text,
    /// Realtime voice.
    Voice,
    /// Realtime video.
    Video,
}

/// High-level transport family used by app routing policy.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Transport {
    /// Browser/native WebRTC.
    WebRtc,
    /// SIP signaling and RTP media.
    Sip,
    /// UCTP over one of its substrates.
    Uctp,
}

/// Static HTTP server configuration for app demos and browser clients.
#[derive(Clone, Debug)]
pub struct HttpConfig {
    bind: String,
    static_root: Option<PathBuf>,
}

impl HttpConfig {
    /// Bind a static HTTP service to `addr`.
    pub fn bind(addr: impl Into<String>) -> Self {
        Self {
            bind: addr.into(),
            static_root: None,
        }
    }

    /// Serve files from `root`.
    pub fn serve_static(mut self, root: impl Into<PathBuf>) -> Self {
        self.static_root = Some(root.into());
        self
    }
}

/// WebRTC server configuration for the app layer.
///
/// # Chat
///
/// A client chats over one DataChannel labelled `rvoip-messages` that it opens
/// with the `rvoip.data.v1` subprotocol. Both directions then use that channel
/// and the envelope of [`rvoip_webrtc::data_message`].
///
/// Plain text on an `rvoip-chat` or `rvoip-messages` channel without that
/// subprotocol is also accepted, but replies are always enveloped. They arrive
/// on an `rvoip-messages` channel that the server opens, never on the plain
/// one, so such a client has to listen for new channels.
#[derive(Clone)]
pub struct WebRtcConfig {
    ws_bind: String,
    media: LowWebRtcConfig,
    role_capabilities: RoleCapabilities,
    escalation_command: String,
    ws_auth: Option<Arc<dyn rvoip_webrtc::signaling::auth::WsAuthHook>>,
}

impl std::fmt::Debug for WebRtcConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WebRtcConfig")
            .field("ws_bind", &self.ws_bind)
            .field("media", &self.media)
            .field("role_capabilities", &self.role_capabilities)
            .field("escalation_command", &self.escalation_command)
            .field("ws_auth_present", &self.ws_auth.is_some())
            .finish()
    }
}

impl WebRtcConfig {
    /// Bind WebRTC WebSocket signaling to `addr`.
    pub fn ws(addr: impl Into<String>) -> Self {
        Self {
            ws_bind: addr.into(),
            media: LowWebRtcConfig::loopback(),
            role_capabilities: RoleCapabilities::default(),
            escalation_command: "CALL_ASSIGNED_EMPLOYEE".into(),
            ws_auth: None,
        }
    }

    /// Enforce `hook` during every WebSocket signaling upgrade.
    ///
    /// The authenticated principal the hook produces is retained on the
    /// connection and surfaces through inbound admission, so an app owner
    /// can attribute a WebRTC leg to the tenant and subject that presented
    /// the credential. Without a hook the listener stays open, which is
    /// only acceptable behind a trusted edge.
    pub fn ws_auth(mut self, hook: Arc<dyn rvoip_webrtc::signaling::auth::WsAuthHook>) -> Self {
        self.ws_auth = Some(hook);
        self
    }

    /// Bind each WebRTC peer to one UDP socket from an inclusive media range.
    ///
    /// This is the production alternative to the loopback-only ephemeral
    /// socket retained by [`Self::ws`]. Cloud and one-to-one NAT deployments
    /// should pair this with [`Self::nat_1to1_ip`].
    pub fn media_udp_port_range(mut self, bind_ip: IpAddr, port_start: u16, port_end: u16) -> Self {
        self.media.udp_bind = format!("{bind_ip}:0");
        self.media.udp_port_range = Some(UdpPortRangeConfig {
            bind_ip,
            port_start,
            port_end,
        });
        self
    }

    /// Advertise a public ICE host candidate for a one-to-one NAT mapping.
    ///
    /// The peer still binds on the address selected by
    /// [`Self::media_udp_port_range`]; only the ICE candidate exposed to the
    /// browser is rewritten to `public_ip`.
    pub fn nat_1to1_ip(mut self, public_ip: IpAddr) -> Self {
        self.media.nat_1to1_ips = vec![public_ip.to_string()];
        self.media.nat_1to1_candidate_type = Nat1To1CandidateType::Host;
        self
    }

    /// Allow `role` to use the supplied capabilities over WebRTC.
    pub fn allow<I>(mut self, role: Role, capabilities: I) -> Self
    where
        I: IntoIterator<Item = Capability>,
    {
        self.role_capabilities.allow(role, capabilities);
        self
    }

    /// Configure the inbound text command that asks the app to start voice.
    pub fn escalation_command(mut self, command: impl Into<String>) -> Self {
        self.escalation_command = command.into();
        self
    }
}

/// SIP server and registrar configuration for the app layer.
#[derive(Clone)]
pub struct SipConfig {
    bind: String,
    domain: String,
    sip_advertised_addr: Option<SocketAddr>,
    media_public_addr: Option<SocketAddr>,
    media_port_range: Option<(u16, u16)>,
    role_capabilities: RoleCapabilities,
    registrar_users: HashMap<String, String>,
    tenant: Option<String>,
    /// `(CIDR, subject)` pairs. A request whose source IP falls inside a
    /// trusted CIDR is admitted with the corresponding principal.
    trusted_trunks: Vec<(String, String)>,
    /// `X-*` headers to capture into the inbound context.
    captured_headers: Vec<String>,
    /// Playout smoothing and packet-loss concealment for inbound audio.
    playout: Option<rvoip_sip::PlayoutConfig>,
    /// STUN server used to discover the advertised address, when asked.
    stun_server: Option<SocketAddr>,
    /// SRTP posture: whether to offer it, and whether to insist on it.
    srtp: SipMediaSecurity,
    /// Optional SIP-TLS listener address and identity.
    tls_listener: Option<SipTlsListenerConfig>,
    /// Optional public address advertised by the SIP-TLS listener.
    tls_advertised_addr: Option<SocketAddr>,
    /// Optional additional client trust root for outbound SIP-TLS.
    tls_extra_ca_path: Option<PathBuf>,
    /// Explicit RTP payload types offered by the SIP media leg.
    offered_codecs: Option<Vec<u8>>,
    /// ICE posture (RFC 8445).
    ice: rvoip_sip::SipIcePolicy,
    /// Independently configured outbound children selected by an immutable
    /// profile revision on each originate request.
    egress_profiles: Vec<SipEgressProfileConfig>,
    /// Fail-closed production posture for remote registered SIP endpoints.
    remote_endpoint_profile: bool,
    /// Per-source request budget applied ahead of every other admission
    /// check; a source over budget is dropped without a response.
    source_rate_limit: Option<rvoip_sip::SipSourceRateLimit>,
    /// Receives every listener admission decision, for counting.
    ingress_observer: Option<Arc<dyn rvoip_sip::SipIngressObserver>>,
    #[cfg(feature = "sip-policy")]
    sip_ingress_policy: Option<rvoip_sip::IngressPolicy>,
}

impl std::fmt::Debug for SipConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SipConfig")
            .field("bind", &self.bind)
            .field("domain_present", &!self.domain.is_empty())
            .field(
                "sip_advertised_configured",
                &self.sip_advertised_addr.is_some(),
            )
            .field("media_public_configured", &self.media_public_addr.is_some())
            .field("media_port_range", &self.media_port_range)
            .field("role_capabilities", &self.role_capabilities)
            .field("registrar_user_count", &self.registrar_users.len())
            .field("tenant_present", &self.tenant.is_some())
            .field("trusted_trunk_count", &self.trusted_trunks.len())
            .field("captured_header_count", &self.captured_headers.len())
            .field("playout_configured", &self.playout.is_some())
            .field("stun_configured", &self.stun_server.is_some())
            .field("srtp", &self.srtp)
            .field("ice", &self.ice)
            .field("tls_listener", &self.tls_listener)
            .field(
                "tls_advertised_configured",
                &self.tls_advertised_addr.is_some(),
            )
            .field("tls_extra_ca_configured", &self.tls_extra_ca_path.is_some())
            .field(
                "offered_codec_count",
                &self.offered_codecs.as_ref().map_or(0, Vec::len),
            )
            .field("egress_profile_count", &self.egress_profiles.len())
            .field("remote_endpoint_profile", &self.remote_endpoint_profile)
            .finish()
    }
}

/// SIP-TLS listener identity used by the high-level application facade.
///
/// Paths name operator-managed files and are passed directly to the lower
/// SIP runtime. Debug output reports only whether each item is configured so
/// secret-bearing deployment paths do not leak into routine diagnostics.
#[derive(Clone)]
struct SipTlsListenerConfig {
    bind: SocketAddr,
    cert_path: PathBuf,
    key_path: PathBuf,
}

impl std::fmt::Debug for SipTlsListenerConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SipTlsListenerConfig")
            .field("bind", &self.bind)
            .field("cert_configured", &true)
            .field("key_configured", &true)
            .finish()
    }
}

/// One provider-neutral outbound SIP child installed beside the listener.
///
/// The revision is the only value carried by a call. Credentials, TLS roots,
/// codec policy, NAT behavior, and allowed initial headers stay in this
/// process-local configuration and are never projected into core metadata.
#[derive(Clone)]
pub struct SipEgressProfileConfig {
    revision: SipProfileRevision,
    config: LowSipConfig,
    nat: SipNatConfig,
    allowed_initial_headers: Vec<String>,
    sip_message: bool,
}

impl std::fmt::Debug for SipEgressProfileConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SipEgressProfileConfig")
            .field("revision", &"[redacted]")
            .field(
                "allowed_initial_header_count",
                &self.allowed_initial_headers.len(),
            )
            .field("sip_message", &self.sip_message)
            .finish()
    }
}

impl SipEgressProfileConfig {
    /// Define one exact outbound child from an already validated opaque
    /// revision and low-level SIP configuration.
    pub fn new(revision: SipProfileRevision, config: LowSipConfig) -> Self {
        Self {
            revision,
            config,
            nat: SipNatConfig::default(),
            allowed_initial_headers: Vec::new(),
            sip_message: false,
        }
    }

    /// Replace the child's RTP/NAT policy.
    #[must_use]
    pub const fn nat(mut self, nat: SipNatConfig) -> Self {
        self.nat = nat;
        self
    }

    /// Allow exactly these extra headers on the initial INVITE. Header names
    /// are validated again while the child is constructed.
    pub fn allow_initial_headers<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.allowed_initial_headers
            .extend(names.into_iter().map(Into::into));
        self
    }

    /// Permit transport-neutral data messages to use SIP MESSAGE on this
    /// child.
    #[must_use]
    pub const fn allow_sip_message(mut self, allowed: bool) -> Self {
        self.sip_message = allowed;
        self
    }
}

/// How much media encryption a SIP listener insists on.
///
/// The default is `Disabled`, which is what every release before this did
/// and what a LAN PBX or a lab wants. A trunk crossing the public internet
/// should be `Required`: `Preferred` will silently carry a call in the clear
/// when the far end declines, which is exactly the case where the operator
/// most needs to know.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SipMediaSecurity {
    /// Carry media as plaintext RTP.
    #[default]
    Disabled,
    /// Offer SRTP, but carry the call unencrypted if the peer declines.
    Preferred,
    /// Offer SRTP and fail the call rather than fall back to plaintext RTP.
    Required,
}

impl SipConfig {
    /// Discover the advertised address from a STUN server at startup.
    ///
    /// A SIP listener behind NAT must advertise the address the far end can
    /// reach, not the one it bound. `advertised_addr` states that address
    /// statically; this learns it instead, which is what a deployment whose
    /// public address is not known ahead of time needs.
    ///
    /// This is deliberately **not** ICE. Full ICE (RFC 8445) negotiates
    /// candidate pairs with connectivity checks, and a carrier SIP trunk
    /// does not offer it — the far end expects one reachable media address.
    /// What ICE's server-reflexive step actually buys here is knowing that
    /// address, and that is a STUN binding request. Browser legs, where ICE
    /// genuinely applies, are served by the WebRTC transport.
    ///
    /// A static `advertised_addr` wins if both are set: an operator who
    /// named an address meant it.
    #[must_use]
    pub const fn discover_advertised_addr(mut self, stun_server: SocketAddr) -> Self {
        self.stun_server = Some(stun_server);
        self
    }

    /// Smooth inbound audio and conceal lost packets.
    ///
    /// A carrier trunk delivers audio in bursts and loses packets; without
    /// this those are heard directly as clicks and dropouts. Trusted trunks
    /// enable the default policy automatically; this method customizes it.
    #[must_use]
    pub fn playout(mut self, config: rvoip_sip::PlayoutConfig) -> Self {
        self.playout = Some(config);
        self
    }

    /// Disable inbound playout smoothing explicitly.
    ///
    /// This is useful for a controlled LAN or packet-perfect lab. Call it
    /// after [`Self::trusted_trunk`] when overriding that carrier-safe default.
    #[must_use]
    pub fn disable_playout(mut self) -> Self {
        self.playout = None;
        self
    }

    /// Set the media-encryption posture for this listener.
    #[must_use]
    pub const fn media_security(mut self, security: SipMediaSecurity) -> Self {
        self.srtp = security;
        self
    }

    /// Enable a SIP-TLS listener with the certificate and private key it
    /// presents to peers.
    ///
    /// The lower SIP runtime validates and loads both files before startup;
    /// a missing, unreadable, or mismatched identity therefore fails the app
    /// build instead of silently falling back to plaintext signalling.
    pub fn tls_listener(
        mut self,
        bind: SocketAddr,
        cert_path: impl Into<PathBuf>,
        key_path: impl Into<PathBuf>,
    ) -> Self {
        self.tls_listener = Some(SipTlsListenerConfig {
            bind,
            cert_path: cert_path.into(),
            key_path: key_path.into(),
        });
        self
    }

    /// Override the public address advertised by the SIP-TLS listener.
    ///
    /// App construction fails when an advertised TLS address is supplied
    /// without a listener identity. Builder call order does not matter.
    pub fn tls_advertised_addr(mut self, advertised: SocketAddr) -> Self {
        self.tls_advertised_addr = Some(advertised);
        self
    }

    /// Add a PEM CA bundle to the system roots used for outbound SIP-TLS.
    pub fn tls_extra_ca(mut self, ca_path: impl Into<PathBuf>) -> Self {
        self.tls_extra_ca_path = Some(ca_path.into());
        self
    }

    /// Set the ordered RTP payload types offered by SIP media negotiation.
    ///
    /// The lower runtime rejects an empty list, duplicates, unavailable
    /// feature-gated codecs, and offers with no supported audio codec.
    pub fn offered_codecs<I>(mut self, payload_types: I) -> Self
    where
        I: IntoIterator<Item = u8>,
    {
        self.offered_codecs = Some(payload_types.into_iter().collect());
        self
    }

    /// Set the ICE posture (RFC 8445).
    ///
    /// `Lite` answers connectivity checks on this listener's reachable
    /// address — the mode for a server on a public or 1:1-NAT address, and
    /// it requires that address to be known (`advertised_addr`,
    /// `media_public_addr`, or STUN discovery). `Full` runs the whole
    /// agent — gathering, checks, nomination — for endpoints behind NAT
    /// and for reaching peers that are. Peers that never offer ICE are
    /// completely unaffected either way: the SDP default path is unchanged.
    #[must_use]
    pub const fn ice(mut self, policy: rvoip_sip::SipIcePolicy) -> Self {
        self.ice = policy;
        self
    }

    /// Bind the SIP listener/registrar to `addr`.
    pub fn bind(addr: impl Into<String>) -> Self {
        Self {
            bind: addr.into(),
            domain: "callcenter.local".into(),
            sip_advertised_addr: None,
            media_public_addr: None,
            media_port_range: None,
            role_capabilities: RoleCapabilities::default(),
            registrar_users: HashMap::new(),
            tenant: None,
            trusted_trunks: Vec::new(),
            captured_headers: Vec::new(),
            stun_server: None,
            ice: rvoip_sip::SipIcePolicy::Disabled,
            // Both off by default: unchanged behaviour for every existing
            // caller, and a deployment that wants smoothing or encryption
            // says so rather than inheriting it.
            playout: None,
            srtp: SipMediaSecurity::Disabled,
            source_rate_limit: None,
            ingress_observer: None,
            #[cfg(feature = "sip-policy")]
            sip_ingress_policy: None,
            tls_listener: None,
            tls_advertised_addr: None,
            tls_extra_ca_path: None,
            offered_codecs: None,
            egress_profiles: Vec::new(),
            remote_endpoint_profile: false,
        }
    }

    /// Ownership namespace for every identity this listener admits.
    ///
    /// Required by [`Self::trusted_trunk`]: an enabled listener policy without
    /// a tenant fails closed rather than admitting an unowned principal.
    pub fn tenant(mut self, tenant: impl Into<String>) -> Self {
        self.tenant = Some(tenant.into());
        self
    }

    /// Trust calls arriving from `cidr` and give them `subject` as their
    /// identity.
    ///
    /// This is the carrier-trunk model: a trunk authenticates by source
    /// address rather than by digest, so nothing else gives those calls a
    /// principal. Without a principal the SIP adapter captures no inbound
    /// context at all, which means **the dialed number is unavailable** and
    /// DID-based routing cannot work.
    ///
    /// `cidr` is parsed at build time; an invalid one fails startup rather
    /// than silently trusting nothing.
    pub fn trusted_trunk(mut self, cidr: impl Into<String>, subject: impl Into<String>) -> Self {
        self.trusted_trunks.push((cidr.into(), subject.into()));
        self.playout.get_or_insert_default();
        self
    }

    /// Drop requests from any source that exceeds `limit`, trusted trunks
    /// included, before any other admission check. Takes effect with the
    /// listener admission policy, i.e. once a trusted trunk is configured.
    pub fn source_rate_limit(mut self, limit: rvoip_sip::SipSourceRateLimit) -> Self {
        self.source_rate_limit = Some(limit);
        self
    }

    /// Report every listener admission decision to `observer`.
    pub fn ingress_observer(mut self, observer: Arc<dyn rvoip_sip::SipIngressObserver>) -> Self {
        self.ingress_observer = Some(observer);
        self
    }

    /// Screen incoming SIP on the app's native receive paths before listener authentication.
    #[cfg(feature = "sip-policy")]
    pub fn with_sip_ingress_policy(mut self, policy: rvoip_sip::IngressPolicy) -> Self {
        self.sip_ingress_policy = Some(policy);
        self
    }

    /// Capture these headers from the inbound INVITE into the connection's
    /// context, readable via `Orchestrator::take_inbound_context`.
    ///
    /// Only `X-*` headers are eligible. `From`, `To` and `P-Asserted-Identity`
    /// are rejected by design — a peer-supplied identity header is a claim, not
    /// a fact, and admitting one would let whoever is on the trunk influence
    /// routing.
    pub fn capture_headers<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.captured_headers
            .extend(names.into_iter().map(Into::into));
        self
    }

    /// Set the SIP AOR domain/realm.
    pub fn domain(mut self, domain: impl Into<String>) -> Self {
        self.domain = domain.into();
        self
    }

    /// Advertise a concrete peer-facing SIP address while retaining the
    /// configured bind address.
    ///
    /// The address is used for SIP Via/Contact generation, and its IP is used
    /// for RTP SDP. This is required when binding SIP to an unspecified
    /// address such as `0.0.0.0`.
    pub fn advertised_addr(mut self, address: SocketAddr) -> Self {
        self.sip_advertised_addr = Some(address);
        self
    }

    /// Override the peer-facing RTP address placed in SDP.
    ///
    /// Port `0` keeps each locally allocated RTP port while replacing only
    /// the advertised IP. When omitted, [`Self::advertised_addr`] supplies
    /// its IP as the media default.
    pub fn media_public_addr(mut self, address: SocketAddr) -> Self {
        self.media_public_addr = Some(address);
        self
    }

    /// Restrict locally allocated SIP RTP/RTCP ports to the inclusive range.
    ///
    /// The low-level SIP configuration validates the bounds when the app is
    /// built. Keeping this optional preserves its established defaults while
    /// allowing a deployment firewall and the actual media listener to share
    /// one explicit contract.
    #[must_use]
    pub const fn media_ports(mut self, start: u16, end: u16) -> Self {
        self.media_port_range = Some((start, end));
        self
    }

    /// Allow `role` to use the supplied capabilities over SIP.
    pub fn allow<I>(mut self, role: Role, capabilities: I) -> Self
    where
        I: IntoIterator<Item = Capability>,
    {
        self.role_capabilities.allow(role, capabilities);
        self
    }

    /// Configure demo registrar users as `(username, password)` pairs.
    pub fn registrar_users<I, U, P>(mut self, users: I) -> Self
    where
        I: IntoIterator<Item = (U, P)>,
        U: Into<String>,
        P: Into<String>,
    {
        self.registrar_users = users
            .into_iter()
            .map(|(user, password)| (user.into(), password.into()))
            .collect();
        self
    }

    /// Install one immutable outbound SIP profile. The app registers one
    /// composite SIP adapter, so adding profiles does not create a second
    /// transport owner in the orchestrator.
    pub fn egress_profile(mut self, profile: SipEgressProfileConfig) -> Self {
        self.egress_profiles.push(profile);
        self
    }

    /// Require the qualified remote-endpoint posture: SIP Outbound over an
    /// exact TLS flow, required SRTP, and a reachable public media address.
    ///
    /// Flow routes are process-local by design. A multi-replica deployment
    /// must keep calls for an AOR on the registrar process that accepted its
    /// REGISTER; after restart the stale capability fails closed and the UA
    /// must re-register.
    #[must_use]
    pub const fn remote_endpoint_profile(mut self) -> Self {
        self.remote_endpoint_profile = true;
        self
    }
}

/// A UCTP listener over WebSocket.
///
/// Every peer authenticates with a bearer token, checked by the validator.
/// A peer that then invites a Session is a caller. It goes through the same
/// admission as SIP and WebRTC callers, unless
/// [`RvoipAppBuilder::uctp_role`] says it is a user: a user is
/// added to the directory, reachable by [`Call::connect_user`], and never
/// becomes a call.
///
/// The listener needs TLS unless it is bound to a loopback address. Use
/// [`Self::tls`], or [`Self::allow_plaintext`] when TLS ends in front of the
/// app, for example at a load balancer.
#[derive(Clone)]
pub struct UctpConfig {
    bind: String,
    validator: Arc<dyn BearerValidator>,
    tls: Option<Arc<rustls::ServerConfig>>,
    allow_plaintext: bool,
}

impl UctpConfig {
    /// Listen for UCTP over WebSocket on `bind`, checking each peer's bearer
    /// token with `validator`.
    pub fn websocket(bind: impl Into<String>, validator: Arc<dyn BearerValidator>) -> Self {
        Self {
            bind: bind.into(),
            validator,
            tls: None,
            allow_plaintext: false,
        }
    }

    /// Serve `wss://` with this TLS configuration.
    #[must_use]
    pub fn tls(mut self, config: Arc<rustls::ServerConfig>) -> Self {
        self.tls = Some(config);
        self
    }

    /// Serve plain `ws://` on an address that is not loopback.
    ///
    /// Only for a deployment where TLS ends in front of the app. Bearer
    /// tokens and messages otherwise cross the network in the clear.
    #[must_use]
    pub const fn allow_plaintext(mut self) -> Self {
        self.allow_plaintext = true;
        self
    }
}

impl std::fmt::Debug for UctpConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("UctpConfig")
            .field("bind", &self.bind)
            .field("tls", &self.tls.is_some())
            .field("allow_plaintext", &self.allow_plaintext)
            .finish_non_exhaustive()
    }
}

/// Decides whether an authenticated UCTP peer is a user or a caller.
pub(crate) type UctpRoleHook = Arc<dyn Fn(&AuthenticatedPrincipal) -> Role + Send + Sync>;

/// User admission policy.
#[derive(Clone, Debug, Default)]
pub struct UserPolicy {
    users: HashSet<String>,
}

impl UserPolicy {
    /// Allow exactly the named users.
    pub fn named<I, S>(users: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            users: users.into_iter().map(Into::into).collect(),
        }
    }

    /// Returns true when `user` is allowed.
    pub fn allows(&self, user: &str) -> bool {
        self.users.is_empty() || self.users.contains(user)
    }
}

/// Caller admission policy.
#[derive(Clone, Debug)]
pub struct CallerPolicy {
    transports: HashSet<Transport>,
}

impl CallerPolicy {
    /// Allow callers to use only SIP.
    pub fn sip_only() -> Self {
        Self::only([Transport::Sip])
    }

    /// Allow callers to use only WebRTC.
    pub fn webrtc_only() -> Self {
        Self::only([Transport::WebRtc])
    }

    /// Allow callers to use exactly the supplied transports.
    pub fn only<I>(transports: I) -> Self
    where
        I: IntoIterator<Item = Transport>,
    {
        Self {
            transports: transports.into_iter().collect(),
        }
    }

    /// Returns true when callers may use `transport`.
    pub fn allows(&self, transport: Transport) -> bool {
        self.transports.contains(&transport)
    }
}

impl Default for CallerPolicy {
    fn default() -> Self {
        Self::webrtc_only()
    }
}

/// The former name of [`UserPolicy`].
#[deprecated(since = "0.6.1", note = "use `UserPolicy`")]
pub type EmployeePolicy = UserPolicy;

/// The former name of [`UserContact`].
#[deprecated(since = "0.6.1", note = "use `UserContact`")]
pub type EmployeeContact = UserContact;

/// The former name of [`CallerPolicy`].
#[deprecated(since = "0.6.1", note = "use `CallerPolicy`")]
pub type CustomerPolicy = CallerPolicy;

/// Voice transport preference policy.
#[derive(Clone, Debug)]
pub struct VoiceRoutingPolicy {
    transports: Vec<Transport>,
}

impl VoiceRoutingPolicy {
    /// Prefer the supplied transport order when escalating to voice.
    pub fn prefer<I>(transports: I) -> Self
    where
        I: IntoIterator<Item = Transport>,
    {
        Self {
            transports: transports.into_iter().collect(),
        }
    }

    /// The transports to try, most preferred first.
    pub fn transports(&self) -> &[Transport] {
        &self.transports
    }
}

impl Default for VoiceRoutingPolicy {
    fn default() -> Self {
        Self::prefer([Transport::Sip, Transport::WebRtc, Transport::Uctp])
    }
}

/// Message delivered to a high-level app callback.
#[derive(Clone, Debug)]
pub struct AppMessage {
    /// Core message identifier.
    pub message_id: MessageId,
    /// Conversation that received the message.
    pub conversation_id: ConversationId,
    /// Text body decoded from the inbound message.
    pub text: String,
}

/// Something that happened to a call, from [`RvoipApp::subscribe_events`].
///
/// The stream is for observing, not for running calls: a subscriber that
/// falls behind misses events (its receiver reports how many). Per-call logic
/// belongs in [`RvoipAppBuilder::on_call`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct AppEvent {
    /// The call. A caller the app turned away has one too.
    pub call_id: CallId,
    /// When it happened.
    pub at: chrono::DateTime<chrono::Utc>,
    /// What happened.
    pub kind: AppEventKind,
}

/// What an [`AppEvent`] reports.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum AppEventKind {
    /// A caller was accepted into a Conversation of its own, or someone
    /// called with [`RvoipApp::dial`] answered.
    /// [`RvoipApp::call`] has its [`Call`].
    CallAccepted {
        /// Transport-independent connection identifier used by bridges and
        /// extensions such as `rvoip::vapi`.
        connection_id: ConnectionId,
        /// Transport that accepted the caller.
        transport: Transport,
    },
    /// The app turned a caller away. No Conversation was opened for it.
    CallRejected {
        /// The caller's connection.
        connection_id: ConnectionId,
        /// Why.
        cause: RejectCause,
    },
    /// A conversation was created for a call.
    ConversationStarted {
        /// Conversation identifier.
        conversation_id: ConversationId,
        /// The user the router assigned the call to, if any.
        assigned_employee: Option<String>,
    },
    /// A message arrived in a call's conversation.
    MessageReceived {
        /// Conversation identifier.
        conversation_id: ConversationId,
        /// Message identifier.
        message_id: MessageId,
        /// Message text.
        text: String,
    },
    /// A call was assigned to a user, by the router or by
    /// [`Call::assign`].
    AssignmentChanged {
        /// Conversation identifier.
        conversation_id: ConversationId,
        /// The user.
        assigned_employee: String,
    },
    /// [`Call::connect_user`] started to reach a user.
    EscalationRequested {
        /// Conversation identifier.
        conversation_id: ConversationId,
        /// The user being reached.
        assigned_employee: String,
    },
    /// A voice bridge was established.
    CallEstablished {
        /// Conversation identifier.
        conversation_id: ConversationId,
        /// The user's leg.
        leg: ConnectedLeg,
    },
    /// [`Call::connect_user`] failed.
    CallFailed {
        /// Conversation identifier.
        conversation_id: ConversationId,
        /// The user who was not reached.
        assigned_employee: String,
        /// Failure reason.
        reason: String,
    },
    /// A user who was connected to the call left it. Follows the leg's
    /// `CallEstablished`.
    EmployeeLeft {
        /// The user.
        employee: String,
        /// Why the leg ended.
        reason: LegEndReason,
    },
    /// An AI agent joined the call, through [`Call::connect_agent`].
    AgentConnected,
    /// The AI agent on the call left it. Follows its `AgentConnected`.
    AgentLeft {
        /// Why.
        reason: AgentEndReason,
    },
    /// The call is over and the app has let go of it: its slot is free and
    /// [`RvoipApp::call`] no longer finds it.
    CallEnded {
        /// Why it ended.
        reason: CallEndReason,
        /// How long it lasted, from when the app opened it.
        duration: Duration,
    },
}

/// Why the app turned a caller away.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RejectCause {
    /// The app is draining. SIP `503`.
    Draining,
    /// The app already runs [`RvoipAppBuilder::max_calls`] calls. SIP `503`.
    CallLimit,
    /// The caller's tenant is over a core quota. SIP `503`.
    TenantQuota,
    /// Callers may not use this transport. SIP `403`, or `488` for a
    /// transport the app cannot take calls on.
    Transport,
    /// The [`CallRouter`] turned the caller away.
    Router(RejectReason),
    /// The router did not decide in time, panicked, or assigned a user
    /// the app does not allow. SIP `503`.
    RouterFailed,
    /// The call's Conversation or Session could not be opened. SIP `500`.
    Failed,
    /// The former name of [`RejectCause::User`].
    #[deprecated(since = "0.6.1", note = "use `RejectCause::User`")]
    Employee,
}

#[allow(deprecated, non_upper_case_globals)]
impl RejectCause {
    /// A UCTP peer is a user the app does not allow, or
    /// [`RvoipAppBuilder::uctp_role`] panicked on it. UCTP `403`.
    ///
    /// A constant until 0.7, like [`Role::User`].
    pub const User: Self = Self::Employee;
}

/// How [`RvoipApp::adopt`] sets up a call.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct CallSetup {
    pub(crate) assign_to: Option<String>,
}

impl CallSetup {
    /// A call with no assignment.
    pub fn new() -> Self {
        Self::default()
    }

    /// Assign the call to `user`, who must be allowed by the app's
    /// [`UserPolicy`].
    #[must_use]
    pub fn assign_to(mut self, user: impl Into<String>) -> Self {
        self.assign_to = Some(user.into());
        self
    }
}

/// Resolved addresses for a running app.
#[derive(Clone, Debug, Default)]
pub struct RvoipAppAddresses {
    /// Static HTTP address, when configured.
    pub http: Option<SocketAddr>,
    /// WebRTC WS signaling address, when configured.
    pub webrtc_ws: Option<SocketAddr>,
    /// SIP listener/registrar address, when configured.
    pub sip: Option<SocketAddr>,
    /// UCTP WebSocket listener address, when configured.
    pub uctp: Option<SocketAddr>,
}

/// Resolved voice target for a user.
#[derive(Clone, Debug)]
pub enum ResolvedVoiceContact {
    /// A SIP AOR resolved through the live registrar.
    Sip {
        /// User SIP address-of-record.
        aor: String,
        /// Dialable registered contact URI.
        contact_uri: String,
    },
    /// A currently active transport connection.
    ActiveConnection {
        /// Transport family.
        transport: Transport,
        /// Connection identifier.
        connection_id: ConnectionId,
    },
}

type BoxedHandlerFuture = Pin<Box<dyn Future<Output = AppResult<()>> + Send + 'static>>;
type MessageHandler = Arc<dyn Fn(Call, AppMessage) -> BoxedHandlerFuture + Send + Sync + 'static>;

type CallHandler = Arc<dyn Fn(Call) -> BoxedHandlerFuture + Send + Sync + 'static>;

/// How this app delivers inbound admission and lifecycle to its owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum IngressMode {
    /// The app runs the calls. It takes each inbound connection from core's
    /// admission gate and learns that a connection ended from core's
    /// operational event stream; neither loses events. Text messages come
    /// from core's broadcast, which can fall behind, so after a gap each call
    /// reads its stored messages again.
    Convenience,
    /// The owning application is the single correctness consumer: it decides
    /// every inbound admission through the gate and reads lifecycle from the
    /// backpressured operational stream. Losing either receiver degrades the
    /// runtime and stops new admission instead of dropping work.
    Authoritative,
}

/// Requests the authoritative ingress composition on [`RvoipAppBuilder`].
///
/// The two correctness primitives must be installed before any adapter is
/// registered, which the convenience `build` path cannot do on its own —
/// this configuration is how an application asks for that ordering.
#[derive(Clone, Copy, Debug)]
pub struct AuthoritativeIngressConfig {
    /// Bounded number of undecided inbound admissions. Backpressure, not
    /// loss: adapters wait for a permit.
    pub admission_capacity: usize,
    /// How long one presented admission may remain undecided.
    pub admission_decision_timeout: Duration,
    /// Bounded capacity of the authoritative operational event stream.
    pub operational_capacity: usize,
    /// Run core in bounded lifecycle mode, sized from
    /// [`RvoipAppBuilder::max_calls`], so that the calls passed to
    /// [`RvoipApp::adopt`] are released when they end. Core then keeps a
    /// Conversation only until it is closed and released, so an owner that
    /// opens its own Conversations must release them too. Off by default:
    /// core keeps every Conversation, including those of adopted calls.
    pub bounded_lifecycles: bool,
}

impl AuthoritativeIngressConfig {
    /// Bounded capacities with a decision deadline.
    #[must_use]
    pub const fn new(
        admission_capacity: usize,
        admission_decision_timeout: Duration,
        operational_capacity: usize,
    ) -> Self {
        Self {
            admission_capacity,
            admission_decision_timeout,
            operational_capacity,
            bounded_lifecycles: false,
        }
    }

    /// Turn on [`Self::bounded_lifecycles`].
    #[must_use]
    pub const fn with_bounded_lifecycles(mut self) -> Self {
        self.bounded_lifecycles = true;
        self
    }
}

impl Default for AuthoritativeIngressConfig {
    fn default() -> Self {
        Self {
            admission_capacity: 64,
            admission_decision_timeout: Duration::from_secs(5),
            operational_capacity: 256,
            bounded_lifecycles: false,
        }
    }
}

/// The correctness receivers, taken exactly once by the owning application.
///
/// Dropping either receiver is not a way to opt out: core treats the loss as
/// a degraded runtime and refuses new admission, which is the whole point of
/// asking for this mode.
#[derive(Debug)]
pub struct AuthoritativeIngress {
    /// Undecided inbound connections awaiting this application's policy.
    pub admissions: mpsc::Receiver<InboundAdmission>,
    /// Lossless connection lifecycle for the same runtime.
    pub operational: mpsc::Receiver<OperationalEvent>,
}

/// Queryable readiness of the ingress path.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct IngressHealth {
    /// Which delivery contract this app was built with.
    pub mode: IngressMode,
    /// Core's view of its operational event stream. In both modes the
    /// stream is installed, so this is `Healthy` until it is lost.
    pub operational_stream: OperationalEventStreamHealth,
    /// False once a correctness boundary has been lost: the operational event
    /// stream is degraded and core refuses new calls. A readiness probe should
    /// fail on this rather than keep taking calls.
    pub admits_new_work: bool,
    /// True once core's observational broadcast has dropped events for this
    /// app. Sticky. Calls are not affected, because lifecycle comes from the
    /// operational stream and messages are read again from their history, but
    /// a subscriber of [`RvoipApp::subscribe_events`] may have missed events
    /// derived from the broadcast.
    pub observational_loss: bool,
}

/// Result of a bounded drain.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct DrainOutcome {
    /// Whether every retained lifecycle task finished within the budget
    /// (and, for [`RvoipApp::drain_for_shutdown`], every AI-attachment and
    /// transcription teardown too).
    pub completed: bool,
    /// Tasks still retained when the budget expired.
    pub remaining_tasks: usize,
    /// AI-attachment and transcription teardowns (provider streams still
    /// closing) left running when [`RvoipApp::drain_for_shutdown`] gave up
    /// on them. Always zero from [`RvoipApp::drain`], which leaves AI work
    /// running.
    pub ai_teardowns_remaining: usize,
    /// Sessions [`RvoipApp::drain_for_shutdown`] ended through the bounded
    /// shutdown. Always zero from [`RvoipApp::drain`].
    pub sessions_ended: usize,
    /// Sessions [`RvoipApp::drain_for_shutdown`] finalized without waiting
    /// for their Connections because their bounded shutdown did not finish
    /// in the budget. Always zero from [`RvoipApp::drain`].
    pub sessions_forced: usize,
    /// Recordings still held after [`RvoipApp::drain_for_shutdown`]. Always
    /// zero from [`RvoipApp::drain`], which leaves recordings running.
    pub recordings_remaining: usize,
    /// Tenants that still hold a Session, recording or AI quota slot after
    /// [`RvoipApp::drain_for_shutdown`]; zero when every slot returned.
    /// Always zero from [`RvoipApp::drain`].
    pub tenants_in_use: usize,
    /// Calls the app still held when the drain returned. [`RvoipApp::drain`]
    /// leaves calls running, so this is how many there are;
    /// [`RvoipApp::drain_for_shutdown`] waits for every call to end and be
    /// released, within its budget.
    pub calls_remaining: usize,
}

/// Concurrent calls an app accepts unless [`RvoipAppBuilder::max_calls`] says
/// otherwise.
const DEFAULT_MAX_CALLS: usize = 1_000;

/// How long a call's handler may go on after the call ends, unless
/// [`RvoipAppBuilder::hangup_grace`] says otherwise.
const DEFAULT_HANGUP_GRACE: Duration = Duration::from_secs(5);
/// How long a user's phone rings before the app gives up.
const DEFAULT_USER_RING_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a [`CallRouter`] may take to decide, unless
/// [`RvoipAppBuilder::router_timeout`] says otherwise.
const DEFAULT_ROUTER_TIMEOUT: Duration = Duration::from_secs(5);

/// Connections core may track for each call the app accepts: the caller, an
/// user, an AI agent, and one more that is joining or still leaving.
const CONNECTIONS_PER_CALL: usize = 4;

/// Connections core may track on top of that, so callers beyond the limit can
/// be told so.
const SPARE_CONNECTIONS: usize = 256;

/// How long a caller may wait in core's admission gate for the app to accept
/// or refuse it, on top of the router's time. The app decides at once; this
/// bounds a call whose Conversation cannot be opened.
const ADMISSION_DECISION_TIMEOUT: Duration = Duration::from_secs(10);

/// The tenant of a call whose caller has no authenticated tenant, unless
/// [`RvoipAppBuilder::tenant`] says otherwise.
const DEFAULT_TENANT: &str = "default";

/// Builder for [`RvoipApp`].
pub struct RvoipAppBuilder {
    http: Option<HttpConfig>,
    webrtc: Option<WebRtcConfig>,
    sip: Option<SipConfig>,
    uctp: Option<UctpConfig>,
    uctp_role: Option<UctpRoleHook>,
    users: UserPolicy,
    callers: CallerPolicy,
    router: Option<Arc<dyn CallRouter>>,
    fixed_assignment: Option<String>,
    router_timeout: Duration,
    directory: Option<Arc<dyn UserDirectory>>,
    voice_routing: VoiceRoutingPolicy,
    on_call: Option<CallHandler>,
    on_message: Option<MessageHandler>,
    hangup_grace: Duration,
    user_ring_timeout: Duration,
    authoritative_ingress: Option<AuthoritativeIngressConfig>,
    /// Cadence for the periodic media-quality heartbeat, when requested.
    media_quality_interval: Option<Duration>,
    max_calls: usize,
    tenant: Option<String>,
}

impl RvoipAppBuilder {
    /// Configure the optional static HTTP server.
    pub fn http(mut self, config: HttpConfig) -> Self {
        self.http = Some(config);
        self
    }

    /// Configure WebRTC signaling.
    pub fn webrtc(mut self, config: WebRtcConfig) -> Self {
        self.webrtc = Some(config);
        self
    }

    /// Configure SIP signaling and registration.
    pub fn sip(mut self, config: SipConfig) -> Self {
        self.sip = Some(config);
        self
    }

    /// Start a UCTP listener.
    ///
    /// Peers calling over UCTP are callers like any other, so [`Self::callers`]
    /// must allow [`Transport::Uctp`] for them to be taken.
    pub fn uctp(mut self, config: UctpConfig) -> Self {
        self.uctp = Some(config);
        self
    }

    /// Decide the role of each authenticated UCTP peer that invites a
    /// Session. Every peer is a [`Role::Caller`] unless this says otherwise.
    ///
    /// A user is known by its principal's subject, which
    /// [`Self::users`] must allow. It is added to the directory as an
    /// active connection, so [`Call::connect_user`] can bridge it into a
    /// call, and it is removed when it disconnects. It never becomes a call
    /// and takes no call slot. While the app drains, users are turned
    /// away like callers.
    ///
    /// The hook runs once per invite, before the caller waits for anything,
    /// so it should only look at the principal. A hook that panics turns the
    /// peer away. It does not apply in authoritative mode, where the owner
    /// admits every connection.
    pub fn uctp_role<F>(mut self, role: F) -> Self
    where
        F: Fn(&AuthenticatedPrincipal) -> Role + Send + Sync + 'static,
    {
        self.uctp_role = Some(Arc::new(role));
        self
    }

    /// Configure users.
    pub fn users(mut self, policy: UserPolicy) -> Self {
        self.users = policy;
        self
    }

    /// The former name of [`Self::users`].
    #[deprecated(since = "0.6.1", note = "use `users`")]
    pub fn employees(self, policy: UserPolicy) -> Self {
        self.users(policy)
    }

    /// Configure callers.
    pub fn callers(mut self, policy: CallerPolicy) -> Self {
        self.callers = policy;
        self
    }

    /// The former name of [`Self::callers`].
    #[deprecated(since = "0.6.1", note = "use `callers`")]
    pub fn customers(self, policy: CallerPolicy) -> Self {
        self.callers(policy)
    }

    /// Decide for each caller whether the app takes the call and who it is
    /// assigned to, for example with [`AssignmentPolicy::fixed`].
    ///
    /// Without a router every caller the limits allow is taken, and none is
    /// assigned. See [`CallRouter`].
    pub fn router<R: CallRouter + 'static>(mut self, router: R) -> Self {
        // A fixed assignment is checked against the user policy when the
        // app is built; any other router's choices are checked per call.
        self.fixed_assignment =
            match (&router as &dyn std::any::Any).downcast_ref::<AssignmentPolicy>() {
                Some(AssignmentPolicy::Fixed(user)) => Some(user.clone()),
                None => None,
            };
        self.router = Some(Arc::new(router));
        self
    }

    /// How long the router may take to decide for one caller (5 seconds by
    /// default). A caller it has not decided for by then is turned away as
    /// [`RejectReason::Unavailable`], never taken unassigned.
    #[must_use]
    pub const fn router_timeout(mut self, timeout: Duration) -> Self {
        self.router_timeout = timeout;
        self
    }

    /// Look users up in `directory` instead of the built-in one. See
    /// [`UserDirectory`].
    pub fn directory(mut self, directory: impl UserDirectory + 'static) -> Self {
        self.directory = Some(Arc::new(directory));
        self
    }

    /// Configure voice routing.
    pub fn voice_routing(mut self, policy: VoiceRoutingPolicy) -> Self {
        self.voice_routing = policy;
        self
    }

    /// Take authoritative ownership of inbound admission and lifecycle.
    ///
    /// `build` then installs the inbound admission gate and the operational
    /// event stream **before** registering any adapter — the ordering core
    /// requires and the convenience path cannot express — and hands both
    /// receivers back through [`RvoipApp::take_authoritative_ingress`].
    ///
    /// In this mode the app stops admitting inbound connections on the
    /// application's behalf: every inbound connection is presented as an
    /// [`InboundAdmission`] ticket for the owner to accept or reject, and
    /// the normalized inbound event follows acceptance. The app opens no
    /// Conversation and tracks no [`Call`] for these connections, so
    /// [`Self::on_call`], [`Self::on_message`], [`Self::max_calls`] and
    /// [`RvoipApp::calls`] do not apply to them.
    pub fn authoritative_ingress(mut self, config: AuthoritativeIngressConfig) -> Self {
        self.authoritative_ingress = Some(config);
        self
    }

    /// Publish per-connection media quality on a fixed cadence.
    ///
    /// Quality already reaches the application whenever the media layer
    /// reports it. This adds a steady heartbeat on top, which is what a
    /// dashboard wants: a call that has gone quiet still produces a reading,
    /// so a flat line means "no change" rather than "no data".
    ///
    /// Connections that have never been measured are skipped rather than
    /// averaged in as zeros, so the cadence never invents a perfect score.
    ///
    /// For SIP this also turns on the SIP layer's per-call sampler at the
    /// same cadence (`rvoip_sip::Config::media_quality_interval`), so SIP
    /// calls are measured and their RTCP-derived RTT and peer-reported loss
    /// and jitter reach `Event::MediaQuality` snapshots.
    #[must_use]
    pub const fn media_quality_interval(mut self, every: Duration) -> Self {
        self.media_quality_interval = Some(every);
        self
    }

    /// Accept at most `limit` calls at a time (1,000 by default).
    ///
    /// A caller beyond the limit is refused: with `503 Service Unavailable`
    /// on SIP, and with the equivalent elsewhere. A slot is free again once a
    /// call's connections have ended and its handler is done. In authoritative
    /// mode the owner decides what to admit and this limit does not apply.
    ///
    /// The limit also sizes core. Core's admission gate holds up to `limit`
    /// plus 256 undecided callers, its operational event queue four events
    /// per call plus 256, and its count of simultaneous call setups
    /// (`max_concurrent_setups`) is raised to at least `limit` plus 256, never
    /// lowered. That count also bounds core's per-connection tasks (four per
    /// setup), one of which watches each connection's media. So a larger
    /// limit also lets more calls be set up at the same moment.
    #[must_use]
    pub const fn max_calls(mut self, limit: usize) -> Self {
        self.max_calls = limit;
        self
    }

    /// The tenant of a call whose caller has no authenticated tenant
    /// (`"default"` unless set here).
    ///
    /// A call belongs to the tenant of its caller's authenticated principal
    /// when it has one, for example a trusted SIP trunk's
    /// [`SipConfig::tenant`], and to this tenant otherwise. Core's tenant
    /// quotas then apply to it: set them with
    /// [`Orchestrator::set_tenant_quotas`] on [`RvoipApp::orchestrator`]. A
    /// tenant without quotas is unlimited, apart from [`Self::max_calls`]. A
    /// caller over a quota is refused like one over the call limit.
    #[must_use]
    pub fn tenant(mut self, tenant: impl Into<String>) -> Self {
        self.tenant = Some(tenant.into());
        self
    }

    /// Handle each call.
    ///
    /// The handler runs once per accepted caller, in that call's own task, so
    /// a slow or failing handler affects no other call. It owns the call:
    ///
    /// - When it returns, the caller is hung up.
    /// - When it returns an error or panics, the caller is hung up too, and
    ///   [`Call::ended`] reports [`CallEndReason::HandlerFailed`].
    /// - When the caller hangs up first, [`Call::ended`] resolves and
    ///   [`Call::next_message`] returns `None`. The handler then has
    ///   [`Self::hangup_grace`] to finish before it is cancelled.
    ///
    /// Nothing else acts on the call: messages wait until the handler reads
    /// them, and the escalation command is an ordinary message.
    ///
    /// ```
    /// # use rvoip::app::RvoipApp;
    /// let builder = RvoipApp::builder().on_call(|call| async move {
    ///     call.send_text("Welcome. Say bye to leave.").await?;
    ///     while let Some(message) = call.next_message().await {
    ///         if message.text == "bye" {
    ///             break;
    ///         }
    ///         call.send_text(format!("You said {}", message.text)).await?;
    ///     }
    ///     Ok(())
    /// });
    /// ```
    ///
    /// Code that blocks its thread holds up whatever else runs on it; use
    /// `tokio::task::spawn_blocking` for that. An app has either this or
    /// [`Self::on_message`]; [`Self::build`] refuses both.
    pub fn on_call<F, Fut>(mut self, handler: F) -> Self
    where
        F: Fn(Call) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = AppResult<()>> + Send + 'static,
    {
        self.on_call = Some(Arc::new(move |call| Box::pin(handler(call))));
        self
    }

    /// How long a call's handler may go on once the call is over (5 seconds
    /// by default).
    ///
    /// The caller and any user are hung up right away; this is time to
    /// save a result or close other resources. The call keeps its slot until
    /// the handler is done. A handler that is still running then is cancelled
    /// at its next `.await`.
    #[must_use]
    pub const fn hangup_grace(mut self, grace: Duration) -> Self {
        self.hangup_grace = grace;
        self
    }

    /// How long [`Call::connect_user`] rings a SIP user before it
    /// gives up and stops the ringing (30 seconds by default).
    #[must_use]
    pub const fn user_ring_timeout(mut self, timeout: Duration) -> Self {
        self.user_ring_timeout = timeout;
        self
    }

    /// The former name of [`Self::user_ring_timeout`].
    #[deprecated(since = "0.6.1", note = "use `user_ring_timeout`")]
    #[must_use]
    pub const fn employee_ring_timeout(self, timeout: Duration) -> Self {
        self.user_ring_timeout(timeout)
    }

    /// Handle each text message, for apps that only answer messages.
    ///
    /// This is a shortcut for [`Self::on_call`]. The app's own handler reads
    /// the caller's messages in order, connects the assigned user on the
    /// escalation command, and calls this for everything else. The call goes
    /// on until the caller leaves or [`Call::end`] is called.
    ///
    /// It runs in the call's own task: the caller's next message waits for it,
    /// other calls do not. An error is logged and the call goes on; a panic
    /// ends the call. A message that core had received before a hangup is still
    /// handled, within [`Self::hangup_grace`], but can no longer be answered.
    pub fn on_message<F, Fut>(mut self, handler: F) -> Self
    where
        F: Fn(Call, AppMessage) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = AppResult<()>> + Send + 'static,
    {
        self.on_message = Some(Arc::new(move |call, msg| Box::pin(handler(call, msg))));
        self
    }

    /// Build and start configured services.
    pub async fn build(self) -> AppResult<RvoipApp> {
        let uctp_bind = match &self.uctp {
            Some(uctp) => Some(uctp::check_bind(uctp)?),
            None => None,
        };

        if let Some(user) = &self.fixed_assignment {
            if !self.users.allows(user) {
                return Err(AppError::Policy(format!(
                    "assigned user `{user}` is not allowed"
                )));
            }
        }

        if self.max_calls == 0 {
            return Err(AppError::Policy("max_calls must be at least 1".into()));
        }
        let tenant = self.tenant.unwrap_or_else(|| DEFAULT_TENANT.into());
        if tenant.trim().is_empty() {
            return Err(AppError::Policy(
                "the app's tenant must not be blank".into(),
            ));
        }
        let call_handler = match (self.on_call, self.on_message) {
            (Some(_), Some(_)) => {
                return Err(AppError::Policy(
                    "on_message is not used with on_call; read messages with Call::next_message"
                        .into(),
                ));
            }
            (Some(on_call), None) => on_call,
            (None, on_message) => call::message_handler(on_message),
        };
        let max_calls = self.max_calls.min(Semaphore::MAX_PERMITS);

        let mut core_config = CoreConfig::default();
        let app_owns_calls = self.authoritative_ingress.is_none();
        if app_owns_calls {
            // The app releases each call when it ends. A vCon per Session
            // would stay behind in core's in-memory store, which nothing can
            // read or empty.
            core_config.capture_session_vcon = false;
            // With the operational stream installed, core watches the media
            // of every connection that has a media graph with one retained
            // task. Its task budget is four per setup, so this keeps room for
            // all four connections of every call, and as much again for the
            // callers beyond the limit and work that is finishing. It also
            // allows as many calls to be set up at once. Only ever raised.
            core_config.max_concurrent_setups = core_config
                .max_concurrent_setups
                .max(max_calls.saturating_add(SPARE_CONNECTIONS));
        }
        let orchestrator = Orchestrator::new(core_config);
        let bounded = app_owns_calls
            || self
                .authoritative_ingress
                .is_some_and(|config| config.bounded_lifecycles);
        if bounded {
            // Without this core keeps every connection, Session and
            // Conversation it has ever seen. It must precede any adapter. An
            // authoritative owner opens its own Conversations, so whether to
            // release them is its decision
            // (`AuthoritativeIngressConfig::bounded_lifecycles`).
            orchestrator.configure_bounded_connection_lifecycles(
                max_calls
                    .saturating_mul(CONNECTIONS_PER_CALL)
                    .saturating_add(SPARE_CONNECTIONS),
            )?;
        }
        // Both correctness primitives reject installation once an adapter is
        // registered, so they are installed here, before any listener can
        // exist. When the app runs the calls it reads them itself; otherwise
        // the owner takes them.
        let app_ingress = if app_owns_calls {
            Some(AuthoritativeIngress {
                admissions: orchestrator.install_inbound_admission_gate(
                    max_calls.saturating_add(SPARE_CONNECTIONS),
                    // A router decides before the Conversation is opened.
                    if self.router.is_some() {
                        ADMISSION_DECISION_TIMEOUT.saturating_add(self.router_timeout)
                    } else {
                        ADMISSION_DECISION_TIMEOUT
                    },
                )?,
                operational: orchestrator.install_operational_event_stream(
                    max_calls
                        .saturating_mul(CONNECTIONS_PER_CALL)
                        .saturating_add(SPARE_CONNECTIONS),
                )?,
            })
        } else {
            None
        };
        let authoritative_ingress = match self.authoritative_ingress {
            Some(config) => {
                let admissions = orchestrator.install_inbound_admission_gate(
                    config.admission_capacity,
                    config.admission_decision_timeout,
                )?;
                let operational =
                    orchestrator.install_operational_event_stream(config.operational_capacity)?;
                Some(AuthoritativeIngress {
                    admissions,
                    operational,
                })
            }
            None => None,
        };
        let ingress_mode = if authoritative_ingress.is_some() {
            IngressMode::Authoritative
        } else {
            IngressMode::Convenience
        };
        // Started before any adapter, so the first call is already covered by
        // the heartbeat rather than waiting a full interval to appear.
        if let Some(every) = self.media_quality_interval {
            orchestrator.spawn_media_quality_sampler(every);
        }
        // Subscribe before any adapter starts a listener so an immediate
        // inbound call cannot race app admission-loop startup.
        let core_events = orchestrator.subscribe_events();
        let directory: Arc<dyn UserDirectory> = self
            .directory
            .unwrap_or_else(|| Arc::new(Directory::default()));
        let mut addresses = RvoipAppAddresses::default();
        let mut sip_coordinator = None;
        let mut contact_resolver = None;
        let mut webrtc_server = None;
        let mut webrtc_adapter = None;

        if let Some(sip) = self.sip {
            let user_voice = sip.role_capabilities.allows(Role::User, Capability::Voice);
            let caller_voice = self.callers.allows(Transport::Sip)
                && sip
                    .role_capabilities
                    .allows(Role::Caller, Capability::Voice);
            if !user_voice && !caller_voice {
                return Err(AppError::Policy(
                    "SIP is configured but neither user nor caller voice is allowed".into(),
                ));
            }
            let sip_addr = parse_socket_addr(&sip.bind)?;
            // Learn the reachable address before the listener starts, so the
            // very first INVITE already advertises somewhere answerable. A
            // static address wins: an operator who named one meant it.
            let mut sip = sip;
            if sip.sip_advertised_addr.is_none() {
                if let Some(stun_server) = sip.stun_server {
                    let discovered = discover_advertised_addr(stun_server, sip_addr).await?;
                    tracing::info!(%discovered, "SIP advertised address discovered via STUN");
                    sip.sip_advertised_addr = Some(discovered);
                }
            }
            let sip = sip;
            if sip.ice == rvoip_sip::SipIcePolicy::Lite
                && sip.sip_advertised_addr.is_none()
                && sip.media_public_addr.is_none()
                && sip.stun_server.is_none()
            {
                return Err(AppError::Policy(
                    "ice-lite requires a reachable address: set advertised_addr, \
                     media_public_addr, or discover_advertised_addr — lite answers \
                     checks but cannot traverse, so an unreachable candidate is a \
                     call that never gets audio"
                        .into(),
                ));
            }
            if sip_addr.ip().is_unspecified() && sip.sip_advertised_addr.is_none() {
                return Err(AppError::Policy(
                    "a concrete SIP advertised address is required for an unspecified bind: \
                     set advertised_addr, or discover_advertised_addr with a STUN server"
                        .into(),
                ));
            }
            if sip.tls_advertised_addr.is_some() && sip.tls_listener.is_none() {
                return Err(AppError::Policy(
                    "a SIP-TLS advertised address requires tls_listener with a certificate and key"
                        .into(),
                ));
            }
            validate_remote_endpoint_profile(&sip)?;
            let sip_addr = resolve_udp_bind_addr(sip_addr)?;
            let mut low_sip = make_low_sip_config(&sip, sip_addr);
            // The core heartbeat averages what each SIP media stream last
            // reported, and SIP streams report only when the SIP layer
            // samples them; without this the heartbeat skips every SIP call.
            if let Some(every) = self.media_quality_interval {
                low_sip.media_quality_interval = Some(every);
            }

            // A listener auth policy is what gives an inbound INVITE a
            // principal, and the SIP adapter captures no inbound context
            // without one — no dialed number, no custom headers. Left
            // unconfigured the listener stays disabled, preserving the
            // previous behaviour.
            let coordinator = if sip.trusted_trunks.is_empty() {
                UnifiedCoordinator::new(low_sip).await
            } else {
                let tenant = sip.tenant.clone().ok_or_else(|| {
                    AppError::Policy(
                        "a tenant is required when trusted trunks are configured: \
                         every admitted principal must have an owner"
                            .into(),
                    )
                })?;
                let mut policy = SipListenerAuthPolicy::enabled_for_tenant(&tenant)
                    .map_err(|error| AppError::Policy(error.to_string()))?;
                for (cidr, subject) in &sip.trusted_trunks {
                    let parsed: IpNet = cidr.parse().map_err(|_| {
                        AppError::Policy(format!(
                            "trusted trunk CIDR {cidr:?} is not valid, e.g. 203.0.113.0/24"
                        ))
                    })?;
                    policy =
                        policy.with_trusted_cidr(parsed, trusted_trunk_principal(subject, &tenant));
                }
                if let Some(limit) = sip.source_rate_limit {
                    policy = policy.with_source_rate_limit(limit);
                }
                if let Some(observer) = sip.ingress_observer.clone() {
                    policy = policy.with_ingress_observer(observer);
                }
                UnifiedCoordinator::new_with_listener_auth(low_sip, policy).await
            }
            .map_err(|error| AppError::Sip(error.to_string()))?;

            let registrar = if sip.remote_endpoint_profile {
                coordinator
                    .start_remote_endpoint_registration_server(&sip.domain, sip.registrar_users)
                    .await
            } else {
                coordinator
                    .start_registration_server(&sip.domain, sip.registrar_users)
                    .await
            }
            .map_err(|error| AppError::Sip(error.to_string()))?;

            // The default context policy captures no headers at all, so the
            // allowlist has to be installed explicitly or `metadata()` is
            // always empty. The Request-URI routing hint comes through either
            // way, provided a principal exists.
            let default_adapter = if sip.captured_headers.is_empty() {
                SipAdapter::new(Arc::clone(&coordinator)).await
            } else {
                let policy =
                    SipInboundContextPolicy::new(&sip.captured_headers).map_err(|error| {
                        AppError::Policy(format!(
                            "inbound header allowlist rejected: {error:?}. \
                         Only X-* headers are eligible."
                        ))
                    })?;
                SipAdapter::new_with_inbound_context_policy(Arc::clone(&coordinator), policy).await
            }
            .map_err(|error| AppError::Sip(error.to_string()))?;

            let mut registrations = Vec::with_capacity(sip.egress_profiles.len());
            for profile in sip.egress_profiles {
                match SipEgressProfileRegistration::from_config_and_nat(
                    profile.revision,
                    profile.config,
                    profile.nat,
                    profile.allowed_initial_headers,
                    profile.sip_message,
                )
                .await
                {
                    Ok(registration) => registrations.push(registration),
                    Err(error) => {
                        for registration in registrations {
                            let _ = registration.shutdown(Duration::from_secs(1)).await;
                        }
                        let _ = coordinator
                            .shutdown_gracefully(Some(Duration::from_secs(1)))
                            .await;
                        return Err(AppError::Sip(error.to_string()));
                    }
                }
            }
            let adapter: Arc<dyn ConnectionAdapter> = if registrations.is_empty() {
                default_adapter
            } else {
                ProfiledSipAdapter::new(default_adapter, registrations)
                    .map_err(|error| AppError::Sip(error.to_string()))?
            };
            orchestrator.register(adapter)?;
            if user_voice {
                for user in &self.users.users {
                    directory.contact_added(
                        user,
                        UserContact::SipAor(format!("sip:{user}@{}", sip.domain)),
                    );
                }
            }
            addresses.sip = Some(sip_addr);
            contact_resolver = Some(RegistrarContactResolver::new(registrar));
            sip_coordinator = Some(coordinator);
        }

        let escalation_command = if let Some(webrtc) = self.webrtc {
            if !self.callers.allows(Transport::WebRtc) {
                return Err(AppError::Policy(
                    "WebRTC is configured but callers are not allowed to use WebRTC".into(),
                ));
            }
            let caller_text = webrtc
                .role_capabilities
                .allows(Role::Caller, Capability::Text);
            let caller_voice = webrtc
                .role_capabilities
                .allows(Role::Caller, Capability::Voice);
            if !caller_text && !caller_voice {
                return Err(AppError::Policy(
                    "WebRTC caller text or voice is required for the app runtime".into(),
                ));
            }
            let mut config = webrtc.media;
            config.trickle_ice = false;
            let mut builder = WebRtcServerBuilder::new(config).with_ws(webrtc.ws_bind);
            if let Some(hook) = webrtc.ws_auth {
                builder = builder.with_ws_auth(hook);
            }
            let server = builder
                .build()
                .await
                .map_err(|error| AppError::WebRtc(error.to_string()))?;
            let adapter = server.adapter();
            let ws_addr = server.ws_addr().ok_or(AppError::MissingWebRtcWsAddress)?;
            orchestrator.register(adapter.clone() as Arc<dyn ConnectionAdapter>)?;
            addresses.webrtc_ws = Some(ws_addr);
            webrtc_adapter = Some(adapter);
            webrtc_server = Some(server);
            webrtc.escalation_command
        } else {
            "CALL_ASSIGNED_EMPLOYEE".into()
        };

        let uctp = match (self.uctp, uctp_bind) {
            (Some(config), Some(bind)) => {
                let adapter = uctp::start(config, bind, &orchestrator).await?;
                addresses.uctp = Some(adapter.local_addr());
                Some(uctp::UctpState::new(
                    adapter,
                    self.uctp_role
                        .unwrap_or_else(|| Arc::new(|_: &AuthenticatedPrincipal| Role::Caller)),
                ))
            }
            _ => None,
        };

        // Retain the initial receiver until the application subscribes. This
        // preserves events emitted between listener startup and the caller's
        // first `subscribe_events()` call.
        let (app_events, initial_app_events) = broadcast::channel(64);

        let state = Arc::new(AppState {
            orchestrator,
            directory,
            contact_resolver,
            webrtc_adapter: webrtc_adapter.clone(),
            uctp,
            tenant_id: TenantId::from_string(tenant),
            router: self.router,
            router_timeout: self.router_timeout,
            users: self.users,
            callers: self.callers,
            calls: CallRegistry::default(),
            call_slots: Arc::new(Semaphore::new(max_calls)),
            draining: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            #[cfg(test)]
            panic_after_accept: AtomicBool::new(false),
            #[cfg(test)]
            hold_events: tokio::sync::Mutex::new(()),
            #[cfg(test)]
            operational_seen: Default::default(),
            app_events: app_events.clone(),
            call_handler,
            hangup_grace: self.hangup_grace,
            user_ring_timeout: self.user_ring_timeout,
            legs: DashMap::new(),
            agents: DashMap::new(),
            leg_cleanups: Arc::default(),
            voice_routing: self.voice_routing,
            escalation_command,
            ingress_mode,
            observational_loss: AtomicBool::new(false),
        });
        let mut loops = vec![spawn_app_event_loop(Arc::clone(&state), core_events)];
        if let Some(ingress) = app_ingress {
            loops.extend(spawn_call_dispatcher(Arc::clone(&state), ingress));
        }

        // Built before the last fallible step, so that a failure drops it,
        // which stops everything already started.
        let mut app = RvoipApp {
            state,
            initial_events: StdMutex::new(Some(initial_app_events)),
            authoritative_ingress: StdMutex::new(authoritative_ingress),
            _webrtc_server: webrtc_server,
            _sip_coordinator: sip_coordinator,
            http_task: None,
            loops,
            addresses,
        };
        if let Some(http) = self.http {
            let ws_url = app
                .addresses
                .webrtc_ws
                .map(|addr| format!("ws://{addr}"))
                .unwrap_or_default();
            let (addr, task) = spawn_static_server(http, ws_url).await?;
            app.addresses.http = Some(addr);
            app.http_task = Some(task);
        }
        Ok(app)
    }
}

impl Default for RvoipAppBuilder {
    fn default() -> Self {
        Self {
            http: None,
            webrtc: None,
            sip: None,
            uctp: None,
            uctp_role: None,
            users: UserPolicy::default(),
            callers: CallerPolicy::default(),
            router: None,
            fixed_assignment: None,
            router_timeout: DEFAULT_ROUTER_TIMEOUT,
            directory: None,
            voice_routing: VoiceRoutingPolicy::default(),
            on_call: None,
            on_message: None,
            hangup_grace: DEFAULT_HANGUP_GRACE,
            user_ring_timeout: DEFAULT_USER_RING_TIMEOUT,
            authoritative_ingress: None,
            media_quality_interval: None,
            max_calls: DEFAULT_MAX_CALLS,
            tenant: None,
        }
    }
}

/// Running high-level rvoip gateway app.
pub struct RvoipApp {
    state: Arc<AppState>,
    initial_events: StdMutex<Option<broadcast::Receiver<AppEvent>>>,
    authoritative_ingress: StdMutex<Option<AuthoritativeIngress>>,
    _webrtc_server: Option<WebRtcServer>,
    _sip_coordinator: Option<Arc<UnifiedCoordinator>>,
    http_task: Option<tokio::task::JoinHandle<()>>,
    /// The app's event loops, stopped when the app is dropped.
    loops: Vec<tokio::task::AbortHandle>,
    addresses: RvoipAppAddresses,
}

impl RvoipApp {
    /// Start building an app.
    pub fn builder() -> RvoipAppBuilder {
        RvoipAppBuilder::default()
    }

    /// Take the correctness receivers, once, when built with
    /// [`RvoipAppBuilder::authoritative_ingress`].
    ///
    /// Returns `None` in convenience mode, and `None` on any later call —
    /// there is exactly one correctness consumer by construction.
    pub fn take_authoritative_ingress(&self) -> Option<AuthoritativeIngress> {
        self.authoritative_ingress
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    /// Current ingress readiness. Fail a readiness probe when
    /// [`IngressHealth::admits_new_work`] is false: a lost correctness
    /// boundary means this runtime can no longer promise that an accepted
    /// call was seen exactly once.
    pub fn ingress_health(&self) -> IngressHealth {
        let operational_stream = self.state.orchestrator.operational_event_stream_health();
        IngressHealth {
            mode: self.state.ingress_mode,
            operational_stream,
            admits_new_work: !matches!(operational_stream, OperationalEventStreamHealth::Degraded),
            observational_loss: self.state.observational_loss.load(Ordering::Relaxed),
        }
    }

    /// The live call with this id. A call leaves the app once its resources
    /// are released.
    pub fn call(&self, id: &CallId) -> Option<Call> {
        self.state.calls.get(id)
    }

    /// Every live call, in no particular order.
    pub fn calls(&self) -> Vec<Call> {
        self.state.calls.all()
    }

    /// Number of live calls.
    pub fn call_count(&self) -> usize {
        self.state.calls.len()
    }

    /// Hand a caller from the authoritative admission gate to the app, which
    /// runs its call like any other: its own Conversation and Session, the
    /// `on_call` or `on_message` handler, cleanup, and a slot under
    /// [`RvoipAppBuilder::max_calls`]. Returns the call once the caller is
    /// accepted. The router is not asked; `setup` says who the call is
    /// assigned to.
    ///
    /// Do not accept or reject the ticket yourself. The app turns the caller
    /// away, and returns [`AppError::CallRefused`], when it is draining or
    /// full, or when callers may not use this caller's transport. A setup
    /// that names a user the app does not allow turns the caller away
    /// too, with [`AppError::Policy`].
    ///
    /// The app learns that an adopted call's connections ended only from the
    /// operational stream, which the owner holds: pass every event to
    /// [`Self::observe_operational_event`]. Set
    /// [`AuthoritativeIngressConfig::bounded_lifecycles`] so that core
    /// releases the call when it ends.
    pub async fn adopt(&self, admission: InboundAdmission, setup: CallSetup) -> AppResult<Call> {
        call::adopt(&self.state, admission, setup).await
    }

    /// Call someone, and return the call once they answer.
    ///
    /// The app needs a SIP listener ([`RvoipAppBuilder::sip`]). Browsers cannot
    /// be called; they connect to the app.
    ///
    /// The call is like an inbound one, with the person called as its caller:
    /// it has the same controls, counts against
    /// [`RvoipAppBuilder::max_calls`], and can be connected to a user. No
    /// handler runs for it. It lasts until they hang up or you call
    /// [`Call::end`]; dropping the `Call` does not end it.
    ///
    /// If nobody answers in time, the call is declined or it cannot be placed,
    /// this returns an error and the call is gone. So it is when the future is
    /// dropped.
    ///
    /// In authoritative mode this needs the events passed to
    /// [`Self::observe_operational_event`], as [`Self::adopt`] does.
    pub async fn dial(&self, call: Dial) -> AppResult<Call> {
        dial::dial(&self.state, call).await
    }

    /// Tell the app about one event from the authoritative operational
    /// stream, so that it can end adopted calls and follow their user
    /// legs. Costs one map lookup for an event about another connection, and
    /// never waits. Does nothing in convenience mode, where the app reads the
    /// stream itself.
    pub fn observe_operational_event(&self, event: &OperationalEvent) {
        if self.state.ingress_mode == IngressMode::Authoritative {
            dispatch_operational_event(&self.state, event);
        }
    }

    /// Stop taking new calls, for a rolling deploy. Calls already in
    /// progress keep running in full: their messages, DTMF, user legs,
    /// AI attachments and transcriptions all go on, and they end and are
    /// released as usual.
    ///
    /// New callers are refused, and [`Self::adopt`] turns callers away. Waits,
    /// within `budget`, only for the app's own background hang-ups;
    /// [`DrainOutcome::calls_remaining`] says how many calls are still
    /// running. Wait for [`Self::call_count`] to reach zero, or call
    /// [`Self::drain_for_shutdown`] to end the rest.
    ///
    /// A UCTP listener closes its port. Peers already connected stay, and
    /// users among them stay reachable, but an invite from any of them
    /// is refused like a new caller.
    ///
    /// Core keeps working: this does not stop its adapter event handling,
    /// which [`Self::drain_for_shutdown`] does last.
    pub async fn drain(&self, budget: Duration) -> DrainOutcome {
        self.state.draining.store(true, Ordering::Release);
        if let Some(uctp) = &self.state.uctp {
            uctp.adapter.begin_drain();
        }
        let completed = tokio::time::timeout(budget, self.state.leg_cleanups.wait())
            .await
            .is_ok();
        DrainOutcome {
            completed,
            remaining_tasks: self.state.leg_cleanups.running(),
            ai_teardowns_remaining: 0,
            sessions_ended: 0,
            sessions_forced: 0,
            recordings_remaining: 0,
            tenants_in_use: 0,
            calls_remaining: self.state.calls.len(),
        }
    }

    /// End every call and shut the runtime down, within `budget`.
    ///
    /// New callers are refused, as with [`Self::drain`]. Then, through
    /// [`Orchestrator::drain_sessions`], new Sessions are refused, every live
    /// one is ended with its transport Connections under a time bound,
    /// recordings stop, and AI attachments and transcriptions are torn down
    /// through the bounded provider teardown, so every quota slot returns.
    /// Session draining gets three quarters of the budget. The app then waits
    /// for every call to be released, while core still handles the hang-ups
    /// that ending the Sessions caused. A UCTP listener then releases its
    /// users' Sessions and stops, disconnecting every peer. Last,
    /// prepared outbound connections and core's connection lifecycle tasks,
    /// including adapter event handling, are drained, within the rest of the
    /// budget.
    ///
    /// Terminal: adapter registration and new connection-side work are
    /// rejected afterwards.
    pub async fn drain_for_shutdown(&self, budget: Duration) -> DrainOutcome {
        self.state.draining.store(true, Ordering::Release);
        let uctp = self.state.uctp.as_ref();
        if let Some(uctp) = uctp {
            uctp.adapter.begin_drain();
        }
        let orchestrator = &self.state.orchestrator;
        let deadline = tokio::time::Instant::now() + budget;
        let sessions = orchestrator
            .drain_sessions(budget.saturating_mul(3) / 4)
            .await;
        let ai_teardowns_remaining = sessions.ai_teardowns_remaining;
        // Ending the Sessions ended every call. Each is released by its own
        // task, which needs core to see its connections end, so this comes
        // before core stops handling adapter events.
        let calls_released = tokio::time::timeout_at(deadline, async {
            self.state.calls.wait_empty().await;
            self.state.leg_cleanups.wait().await;
        })
        .await
        .is_ok();
        // Users' desks were Sessions too, so they are over; release
        // them, then stop the listener and every peer still on it.
        let uctp_stopped = match uctp {
            Some(uctp) => {
                uctp.close_all(orchestrator);
                tokio::time::timeout_at(deadline, async {
                    uctp.closed().await;
                    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                    uctp.adapter.shutdown(left).await
                })
                .await
                .unwrap_or(false)
            }
            None => true,
        };
        orchestrator.drain_prepared_outbound_connections().await;
        let lifecycle_completed =
            tokio::time::timeout_at(deadline, orchestrator.drain_connection_lifecycle_tasks())
                .await
                .is_ok();
        let calls_remaining = self.state.calls.len();
        DrainOutcome {
            completed: calls_released
                && uctp_stopped
                && lifecycle_completed
                && sessions.completed()
                && calls_remaining == 0,
            calls_remaining,
            remaining_tasks: orchestrator.connection_lifecycle_task_count()
                + self.state.leg_cleanups.running()
                + uctp.map_or(0, uctp::UctpState::closing),
            ai_teardowns_remaining,
            sessions_ended: sessions.sessions.len(),
            sessions_forced: sessions.sessions_forced.len(),
            recordings_remaining: sessions.recordings_remaining,
            tenants_in_use: sessions.tenants_in_use.len(),
        }
    }

    /// Subscribe to high-level app events.
    pub fn subscribe_events(&self) -> broadcast::Receiver<AppEvent> {
        self.initial_events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
            .unwrap_or_else(|| self.state.app_events.subscribe())
    }

    /// Resolved service addresses.
    pub fn addresses(&self) -> RvoipAppAddresses {
        self.addresses.clone()
    }

    /// Underlying orchestrator for diagnostics and advanced escape hatches.
    pub fn orchestrator(&self) -> Arc<Orchestrator> {
        Arc::clone(&self.state.orchestrator)
    }

    /// WebRTC adapter, when WebRTC is configured.
    pub fn webrtc_adapter(&self) -> Option<Arc<WebRtcAdapter>> {
        self.state.webrtc_adapter.clone()
    }

    /// UCTP WebSocket adapter, when UCTP is configured.
    pub fn uctp_adapter(&self) -> Option<Arc<rvoip_websocket::UctpWsAdapter>> {
        self.state
            .uctp
            .as_ref()
            .map(|uctp| Arc::clone(&uctp.adapter))
    }

    /// Register an already-authenticated user connection in the app directory.
    pub async fn register_user_connection(
        &self,
        user: impl Into<String>,
        transport: Transport,
        connection_id: ConnectionId,
    ) -> AppResult<()> {
        let user = user.into();
        match transport {
            Transport::Sip => Err(AppError::Policy(
                "SIP user reachability must come from REGISTER/contact resolution".into(),
            )),
            Transport::WebRtc | Transport::Uctp => {
                self.state.directory.contact_added(
                    &user,
                    UserContact::ActiveConnection {
                        transport,
                        connection_id,
                    },
                );
                Ok(())
            }
        }
    }

    /// The former name of [`Self::register_user_connection`].
    #[deprecated(since = "0.6.1", note = "use `register_user_connection`")]
    pub async fn register_employee_connection(
        &self,
        employee: impl Into<String>,
        transport: Transport,
        connection_id: ConnectionId,
    ) -> AppResult<()> {
        self.register_user_connection(employee, transport, connection_id)
            .await
    }

    /// Resolve the user voice route using the configured routing policy.
    pub async fn resolve_user_voice_contact(
        &self,
        user: impl AsRef<str>,
    ) -> AppResult<ResolvedVoiceContact> {
        self.state.resolve_user_voice_contact(user.as_ref()).await
    }

    /// The former name of [`Self::resolve_user_voice_contact`].
    #[deprecated(since = "0.6.1", note = "use `resolve_user_voice_contact`")]
    pub async fn resolve_employee_voice_contact(
        &self,
        employee: impl AsRef<str>,
    ) -> AppResult<ResolvedVoiceContact> {
        self.resolve_user_voice_contact(employee).await
    }

    /// Run until Ctrl-C.
    pub async fn run(&self) -> AppResult<()> {
        tokio::signal::ctrl_c().await?;
        Ok(())
    }
}

impl Drop for RvoipApp {
    /// Stop the app: its event loops end, core refuses new callers because
    /// nobody reads its admission gate, and every call ends as
    /// [`CallEndReason::AppStopped`] and is cleaned up by its own task, which
    /// hangs up its legs and releases it. A UCTP listener stops and
    /// disconnects its peers. Returns at once.
    fn drop(&mut self) {
        let state = &self.state;
        state.draining.store(true, Ordering::Release);
        state.stopped.store(true, Ordering::SeqCst);
        for task in &self.loops {
            task.abort();
        }
        if let Some(task) = &self.http_task {
            task.abort();
        }
        for call in state.calls.all() {
            call.stop();
        }
        if let Some(uctp) = &state.uctp {
            uctp.stop(&state.orchestrator);
        }
    }
}

#[derive(Clone, Debug, Default)]
struct RoleCapabilities {
    allowed: HashMap<Role, HashSet<Capability>>,
}

impl RoleCapabilities {
    fn allow<I>(&mut self, role: Role, capabilities: I)
    where
        I: IntoIterator<Item = Capability>,
    {
        self.allowed.entry(role).or_default().extend(capabilities);
    }

    fn allows(&self, role: Role, capability: Capability) -> bool {
        self.allowed
            .get(&role)
            .map(|caps| caps.contains(&capability))
            .unwrap_or(false)
    }
}

#[derive(Default)]
struct Directory {
    contacts: StdMutex<HashMap<String, Vec<UserContact>>>,
    /// Whose each active connection is, so that it can be removed when it
    /// ends.
    connections: DashMap<ConnectionId, String>,
}

impl Directory {
    fn add_sip_aor(&self, user: &str, aor: String) {
        let mut contacts = self.contacts.lock().expect("directory lock poisoned");
        let contacts = contacts.entry(user.to_string()).or_default();
        if !contacts
            .iter()
            .any(|contact| matches!(contact, UserContact::SipAor(known) if *known == aor))
        {
            contacts.push(UserContact::SipAor(aor));
        }
    }

    fn add_active_connection(&self, user: &str, transport: Transport, connection_id: ConnectionId) {
        let mut contacts = self.contacts.lock().expect("directory lock poisoned");
        self.connections
            .insert(connection_id.clone(), user.to_string());
        let contacts = contacts.entry(user.to_string()).or_default();
        contacts.retain(|contact| {
            !matches!(contact, UserContact::ActiveConnection { connection_id: known, .. }
                if *known == connection_id)
        });
        contacts.push(UserContact::ActiveConnection {
            transport,
            connection_id,
        });
    }

    /// Forget a user connection that has ended. Costs one map lookup
    /// for any other connection.
    fn forget_connection(&self, connection_id: &ConnectionId) {
        let Some((_, user)) = self.connections.remove(connection_id) else {
            return;
        };
        if let Some(contacts) = self
            .contacts
            .lock()
            .expect("directory lock poisoned")
            .get_mut(&user)
        {
            contacts.retain(|contact| {
                !matches!(contact, UserContact::ActiveConnection { connection_id: known, .. }
                    if known == connection_id)
            });
        }
    }

    /// The user's contact on the first transport the policy prefers. Of
    /// several connections on one transport, the newest wins.
    fn find(&self, user: &str, policy: &VoiceRoutingPolicy) -> Option<UserContact> {
        let contacts = self.contacts.lock().expect("directory lock poisoned");
        let contacts = contacts.get(user)?;
        for preferred in &policy.transports {
            if let Some(contact) = contacts.iter().rev().find(|contact| match contact {
                UserContact::SipAor(_) => preferred == &Transport::Sip,
                UserContact::ActiveConnection { transport, .. } => transport == preferred,
            }) {
                return Some(contact.clone());
            }
        }
        None
    }
}

#[async_trait::async_trait]
impl UserDirectory for Directory {
    async fn resolve(&self, user: &str, policy: &VoiceRoutingPolicy) -> Option<UserContact> {
        self.find(user, policy)
    }

    fn contact_added(&self, user: &str, contact: UserContact) {
        match contact {
            UserContact::SipAor(aor) => self.add_sip_aor(user, aor),
            UserContact::ActiveConnection {
                transport,
                connection_id,
            } => self.add_active_connection(user, transport, connection_id),
        }
    }

    fn connection_ended(&self, connection_id: &ConnectionId) {
        self.forget_connection(connection_id);
    }
}

/// The parts every call shares. Anything that belongs to one caller lives in
/// its [`Call`].
struct AppState {
    orchestrator: Arc<Orchestrator>,
    directory: Arc<dyn UserDirectory>,
    contact_resolver: Option<RegistrarContactResolver>,
    webrtc_adapter: Option<Arc<WebRtcAdapter>>,
    /// `None` unless UCTP is configured; nothing UCTP-specific runs then.
    uctp: Option<uctp::UctpState>,
    tenant_id: TenantId,
    /// `None` takes every caller the limits allow, unassigned, and costs
    /// nothing per call.
    router: Option<Arc<dyn CallRouter>>,
    router_timeout: Duration,
    users: UserPolicy,
    callers: CallerPolicy,
    calls: CallRegistry,
    /// One permit per call the app may still accept.
    call_slots: Arc<Semaphore>,
    draining: AtomicBool,
    /// The app was dropped: a call that is still being opened ends at once.
    stopped: AtomicBool,
    /// Makes a call's task panic once its caller is accepted.
    #[cfg(test)]
    panic_after_accept: AtomicBool,
    /// Stops the event loop while a test holds it.
    #[cfg(test)]
    hold_events: tokio::sync::Mutex<()>,
    /// What the operational event loop has handled, for measurements.
    #[cfg(test)]
    operational_seen: OperationalSeen,
    app_events: broadcast::Sender<AppEvent>,
    call_handler: CallHandler,
    hangup_grace: Duration,
    user_ring_timeout: Duration,
    /// User legs that are ringing or connected, by the user's
    /// connection. A user's existing connection is busy while it is here.
    legs: DashMap<ConnectionId, Arc<leg::LegSignal>>,
    /// AI agents built from providers, by their attachment.
    agents: DashMap<AiAttachmentId, Arc<agent::AgentSignal>>,
    leg_cleanups: Arc<leg::LegCleanups>,
    voice_routing: VoiceRoutingPolicy,
    escalation_command: String,
    ingress_mode: IngressMode,
    /// Sticky: core's observational broadcast dropped events for this app.
    /// Reported through [`RvoipApp::ingress_health`].
    observational_loss: AtomicBool,
}

impl AppState {
    fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }

    /// Publish to the observational stream. Having no subscriber is fine.
    fn emit(&self, call_id: CallId, kind: AppEventKind) {
        let _ = self.app_events.send(AppEvent {
            call_id,
            at: chrono::Utc::now(),
            kind,
        });
    }

    async fn resolve_user_voice_contact(&self, user: &str) -> AppResult<ResolvedVoiceContact> {
        match self.directory.resolve(user, &self.voice_routing).await {
            Some(UserContact::SipAor(aor)) => {
                let resolver = self
                    .contact_resolver
                    .as_ref()
                    .ok_or_else(|| AppError::NoVoiceContact(user.to_string()))?;
                let contact = resolver
                    .resolve_contact(&ContactRequest::Registered { aor: aor.clone() })
                    .await
                    .map_err(|error| AppError::ContactResolution(error.to_string()))?;
                Ok(ResolvedVoiceContact::Sip {
                    aor,
                    contact_uri: contact.uri,
                })
            }
            Some(UserContact::ActiveConnection {
                transport,
                connection_id,
            }) => Ok(ResolvedVoiceContact::ActiveConnection {
                transport,
                connection_id,
            }),
            None => Err(AppError::NoVoiceContact(user.to_string())),
        }
    }
}

fn spawn_app_event_loop(
    state: Arc<AppState>,
    core_events: broadcast::Receiver<Event>,
) -> tokio::task::AbortHandle {
    tokio::spawn(async move {
        if let Err(error) = run_app_event_loop(state, core_events).await {
            tracing::warn!(error = %error, "rvoip app event loop stopped");
        }
    })
    .abort_handle()
}

/// Read core's observational broadcast: messages, and Sessions that were ended
/// directly. Lifecycle comes from [`spawn_call_dispatcher`], which loses nothing;
/// this broadcast can fall behind, and then every call reads its stored
/// messages again. It never waits for a call or for application code.
async fn run_app_event_loop(
    state: Arc<AppState>,
    mut events: broadcast::Receiver<Event>,
) -> AppResult<()> {
    loop {
        let event = events.recv().await;
        #[cfg(test)]
        drop(state.hold_events.lock().await);
        match event {
            // Core also ends a Session when its last connection leaves. That
            // connection's own event says why, so leave those to it. An
            // explicit end hangs the caller up too, and its event reports
            // `SessionEnded`; this covers a Session ended with its
            // connections kept.
            Ok(Event::SessionEnded { session_id, .. }) => {
                if let Some(call) = state.calls.by_session(&session_id) {
                    if call.caller_is_connected() {
                        call.signal_end(CallEndReason::SessionEnded);
                    }
                }
            }
            Ok(Event::MessageReceived {
                conversation_id, ..
            }) => {
                if let Some(call) = state.calls.by_conversation(&conversation_id) {
                    call.signal_message();
                }
            }
            Ok(Event::AiTerminated {
                attachment_id,
                outcome,
                ..
            }) => agent::terminated(&state, &attachment_id, outcome),
            Ok(_) => {}
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                agent::find_ended(&state);
                state.observational_loss.store(true, Ordering::Relaxed);
                tracing::warn!(
                    skipped,
                    mode = ?state.ingress_mode,
                    "rvoip app fell behind core's event broadcast; calls read their messages again"
                );
                // The lost events may have included a message, or the end of
                // a call's Session.
                for call in state.calls.all() {
                    call.signal_message();
                    if call.session_is_over() && call.caller_is_connected() {
                        call.signal_end(CallEndReason::SessionEnded);
                    }
                }
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
    Ok(())
}

fn spawn_call_dispatcher(
    state: Arc<AppState>,
    ingress: AuthoritativeIngress,
) -> [tokio::task::AbortHandle; 2] {
    let AuthoritativeIngress {
        mut admissions,
        mut operational,
    } = ingress;
    let admitting = Arc::clone(&state);
    let admit = tokio::spawn(async move {
        while let Some(admission) = admissions.recv().await {
            call::admit(&admitting, admission);
        }
    });
    let dispatch = tokio::spawn(async move {
        while let Some(event) = operational.recv().await {
            dispatch_operational_event(&state, &event);
        }
    });
    [admit.abort_handle(), dispatch.abort_handle()]
}

/// Counts kept by the operational event loop in tests.
#[cfg(test)]
#[derive(Default)]
struct OperationalSeen {
    events: std::sync::atomic::AtomicUsize,
    media_activity: std::sync::atomic::AtomicUsize,
    /// The longest time between core creating an event and this loop
    /// reading it, in microseconds.
    peak_delay_us: std::sync::atomic::AtomicU64,
}

/// Tell a call that its caller left, or that ending its Session hung the
/// caller up, what keys they pressed and how a transfer went, and a user leg
/// that it was answered or ended. Core waits for this loop when its queue is full, and holds every other connection's events meanwhile, so it only
/// looks up a call and signals it.
fn dispatch_operational_event(state: &AppState, event: &OperationalEvent) {
    #[cfg(test)]
    {
        let seen = &state.operational_seen;
        seen.events.fetch_add(1, Ordering::Relaxed);
        if matches!(event.kind, OperationalEventKind::MediaActivity { .. }) {
            seen.media_activity.fetch_add(1, Ordering::Relaxed);
        }
        let delay = (chrono::Utc::now() - event.at)
            .num_microseconds()
            .unwrap_or(i64::MAX);
        seen.peak_delay_us
            .fetch_max(u64::try_from(delay).unwrap_or(0), Ordering::Relaxed);
    }
    let reason = match &event.kind {
        OperationalEventKind::Connected => {
            if let Some(leg) = state.legs.get(&event.connection_id) {
                leg.connected();
            }
            return;
        }
        OperationalEventKind::Ended { reason } => end_reason(*reason),
        OperationalEventKind::Failed { reason } => EndReason::Failed {
            detail: failure_text(*reason),
        },
        OperationalEventKind::Dtmf { digits, .. } => {
            control::signal(state, &event.connection_id, |call| {
                call.keys_pressed(digits)
            });
            return;
        }
        OperationalEventKind::TransferStatus { attempt_id, status } => {
            control::signal(state, &event.connection_id, |call| {
                call.transfer_status(attempt_id.as_ref(), status);
            });
            return;
        }
        _ => return,
    };
    state.directory.connection_ended(&event.connection_id);
    if let Some(uctp) = &state.uctp {
        uctp.leave(&state.orchestrator, &event.connection_id);
    }
    if let Some((_, leg)) = state.legs.remove(&event.connection_id) {
        leg.connection_ended(state, &event.connection_id, reason.clone());
    }
    if let Some(call) = state.calls.by_connection(&event.connection_id) {
        // Core stored every message that came before the end, so read them
        // all before the call ends.
        call.signal_message();
        call.signal_end(call.end_reason_for(&event.connection_id, reason));
    }
}

fn end_reason(reason: OperationalEndReason) -> EndReason {
    match reason {
        OperationalEndReason::Cancelled => EndReason::Cancelled,
        OperationalEndReason::Failed => EndReason::Failed {
            detail: "the connection failed".into(),
        },
        OperationalEndReason::Timeout => EndReason::Timeout,
        OperationalEndReason::BridgeTorn => EndReason::BridgeTorn,
        _ => EndReason::Normal,
    }
}

/// A fixed description of a failure. What the peer or the adapter said is not
/// passed on, so it cannot carry caller data.
fn failure_text(reason: OperationalFailureReason) -> String {
    match reason {
        OperationalFailureReason::SipResponse {
            status_code: 603,
            network_blocked: true,
        } => "SIP 603 Network Blocked".into(),
        OperationalFailureReason::SipResponse { status_code, .. } => format!("SIP {status_code}"),
        OperationalFailureReason::CoreReported => "rvoip ended the connection".into(),
        _ => "the connection failed".into(),
    }
}

#[derive(Clone)]
struct StaticState {
    caller_html: String,
    ws_url: String,
}

async fn spawn_static_server(
    config: HttpConfig,
    ws_url: String,
) -> AppResult<(SocketAddr, tokio::task::JoinHandle<()>)> {
    let bind = config.bind;
    let root = config.static_root.unwrap_or_else(|| PathBuf::from("."));
    let caller_html = load_caller_html(root).await?;
    let state = StaticState {
        caller_html,
        ws_url,
    };
    let app = Router::new()
        .route("/", get(|| async { Redirect::temporary("/customer.html") }))
        .route("/customer.html", get(serve_caller_html))
        .with_state(state);
    let listener = TcpListener::bind(bind.as_str()).await?;
    let addr = listener.local_addr()?;
    let task = tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, app).await {
            tracing::warn!(error = %error, "rvoip app static HTTP server stopped");
        }
    });
    Ok((addr, task))
}

async fn load_caller_html(root: PathBuf) -> AppResult<String> {
    let canonical_root = tokio::fs::canonicalize(root).await?;
    let caller_html = tokio::fs::canonicalize(canonical_root.join("customer.html")).await?;
    if !caller_html.starts_with(&canonical_root) {
        return Err(AppError::Policy(
            "the configured caller page resolves outside its static root".to_string(),
        ));
    }
    if !tokio::fs::metadata(&caller_html).await?.is_file() {
        return Err(AppError::Policy(
            "the configured caller page is not a regular file".to_string(),
        ));
    }
    Ok(tokio::fs::read_to_string(caller_html).await?)
}

async fn serve_caller_html(State(state): State<StaticState>) -> impl IntoResponse {
    let body = state.caller_html.replace("__RVOIP_WS_URL__", &state.ws_url);
    let mut headers = HeaderMap::new();
    headers.insert(
        "content-type",
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    (StatusCode::OK, headers, body).into_response()
}

/// The identity a call arriving from a trusted trunk is admitted with.
///
/// Trust here derives from network location, not from a presented credential,
/// so the method is `TrustedNetwork`; the listener records the matching range
/// in `trusted_network`. The scope is the minimum needed to attach a call.
#[cfg(feature = "sip")]
fn trusted_trunk_principal(subject: &str, tenant: &str) -> AuthenticatedPrincipal {
    AuthenticatedPrincipal {
        subject: subject.to_owned(),
        tenant: Some(tenant.to_owned()),
        scopes: vec!["call:attach".to_owned()],
        issuer: Some("rvoip-app-trusted-trunk".to_owned()),
        expires_at: None,
        method: AuthenticationMethod::TrustedNetwork,
        assurance: IdentityAssurance::Anonymous,
        trusted_network: None,
    }
}

/// Ask a STUN server what address it sees us from.
///
/// The probe binds an ephemeral socket on the same interface the SIP
/// listener will use rather than the listener's own port: the listener is
/// not up yet, and a NAT mapping learned from a different port is still the
/// right *address*, which is what the SDP needs. The port comes from the
/// listener's own configuration.
#[cfg(feature = "sip")]
async fn discover_advertised_addr(
    stun_server: SocketAddr,
    sip_addr: SocketAddr,
) -> Result<SocketAddr, AppError> {
    use rvoip_sip::StunClient;

    let probe_bind = SocketAddr::new(sip_addr.ip(), 0);
    let socket = tokio::net::UdpSocket::bind(probe_bind)
        .await
        .map_err(|error| {
            AppError::Policy(format!(
                "STUN discovery could not bind a probe socket: {error}"
            ))
        })?;
    let mapped = StunClient::new(std::sync::Arc::new(socket), stun_server)
        .discover()
        .await
        .map_err(|error| {
            // Fail the build rather than start a listener advertising an
            // address nobody can reach: a call that connects and carries no
            // audio is harder to diagnose than a service that refused to start.
            AppError::Policy(format!(
                "STUN discovery failed against {stun_server}: {error}"
            ))
        })?;
    Ok(SocketAddr::new(mapped.ip(), sip_addr.port()))
}

fn validate_remote_endpoint_profile(config: &SipConfig) -> AppResult<()> {
    if config.remote_endpoint_profile
        && (config.tls_listener.is_none()
            || config.srtp != SipMediaSecurity::Required
            || (config.media_public_addr.is_none() && config.sip_advertised_addr.is_none())
            || config.registrar_users.is_empty())
    {
        return Err(AppError::Policy(
            "remote SIP endpoint profile requires a TLS listener, required SRTP, \
             at least one registrar identity, and a reachable advertised media address"
                .into(),
        ));
    }
    Ok(())
}

fn make_low_sip_config(config: &SipConfig, bind: SocketAddr) -> LowSipConfig {
    let mut low = LowSipConfig::on("rvoip-gateway", bind.ip(), bind.port());
    #[cfg(feature = "sip-policy")]
    if let Some(policy) = &config.sip_ingress_policy {
        low = low.with_sip_ingress_policy(policy.clone());
    }
    if let Some((start, end)) = config.media_port_range {
        low = low.with_media_ports(start, end);
    }
    low.playout = config.playout;
    low.ice = config.ice;
    // `srtp_required` without `offer_srtp` is rejected as an invalid policy
    // downstream, so the two move together.
    match config.srtp {
        SipMediaSecurity::Disabled => {}
        SipMediaSecurity::Preferred => low.offer_srtp = true,
        SipMediaSecurity::Required => {
            low.offer_srtp = true;
            low.srtp_required = true;
        }
    }
    if let Some(listener) = &config.tls_listener {
        low.sip_tls_mode = SipTlsMode::ClientAndServer;
        low.tls_bind_addr = Some(listener.bind);
        low.tls_advertised_addr = config.tls_advertised_addr;
        low.tls_cert_path = Some(listener.cert_path.clone());
        low.tls_key_path = Some(listener.key_path.clone());
    }
    low.tls_extra_ca_path = config.tls_extra_ca_path.clone();
    if let Some(offered_codecs) = &config.offered_codecs {
        low.offered_codecs = offered_codecs.clone();
    }
    if let Some(advertised) = config.sip_advertised_addr {
        low = low
            .with_sip_advertised_addr(advertised)
            .with_media_public_addr(SocketAddr::new(advertised.ip(), 0));
    }
    if let Some(media_public) = config.media_public_addr {
        low = low.with_media_public_addr(media_public);
    }
    low
}

fn parse_socket_addr(addr: &str) -> AppResult<SocketAddr> {
    addr.parse().map_err(|source| AppError::InvalidBind {
        addr: addr.to_string(),
        source,
    })
}

fn resolve_udp_bind_addr(addr: SocketAddr) -> AppResult<SocketAddr> {
    if addr.port() != 0 {
        return Ok(addr);
    }
    let socket = std::net::UdpSocket::bind(addr)?;
    Ok(socket.local_addr()?)
}

#[cfg(test)]
mod tests {

    #[tokio::test]
    async fn static_caller_page_is_resolved_to_an_exact_file() {
        let root = std::env::temp_dir().join(format!(
            "rvoip-static-page-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        tokio::fs::create_dir(&root).await.expect("create root");
        tokio::fs::write(root.join("customer.html"), "safe")
            .await
            .expect("write page");

        let resolved = load_caller_html(root.clone())
            .await
            .expect("page under the configured root should load");
        assert_eq!(resolved, "safe");

        tokio::fs::remove_dir_all(root).await.expect("clean root");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn static_caller_page_refuses_a_symlink_escape() {
        use std::os::unix::fs::symlink;

        let nonce = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        );
        let root = std::env::temp_dir().join(format!("rvoip-static-root-{nonce}"));
        let outside = std::env::temp_dir().join(format!("rvoip-static-outside-{nonce}.html"));
        tokio::fs::create_dir(&root).await.expect("create root");
        tokio::fs::write(&outside, "outside")
            .await
            .expect("write outside page");
        symlink(&outside, root.join("customer.html")).expect("create symlink");

        let error = load_caller_html(root.clone())
            .await
            .expect_err("a caller page outside the configured root must be refused");
        assert!(matches!(error, AppError::Policy(message) if message.contains("outside")));

        tokio::fs::remove_dir_all(root).await.expect("clean root");
        tokio::fs::remove_file(outside)
            .await
            .expect("clean outside page");
    }

    /// ICE policy set on the builder must reach the coordinator, and a lite
    /// listener with no reachable address must refuse to build — lite
    /// answers checks but cannot traverse, so an unreachable candidate is a
    /// call that never gets audio.
    #[cfg(feature = "sip")]
    #[test]
    fn ice_policy_reaches_the_low_level_config() {
        let bind: SocketAddr = "127.0.0.1:5060".parse().expect("addr");
        let plain = make_low_sip_config(&SipConfig::bind("127.0.0.1:5060"), bind);
        assert_eq!(plain.ice, rvoip_sip::SipIcePolicy::Disabled);
        let full = make_low_sip_config(
            &SipConfig::bind("127.0.0.1:5060").ice(rvoip_sip::SipIcePolicy::Full),
            bind,
        );
        assert_eq!(full.ice, rvoip_sip::SipIcePolicy::Full);
    }

    #[cfg(feature = "sip")]
    #[tokio::test]
    async fn lite_without_a_reachable_address_refuses_to_build() {
        let result = RvoipApp::builder()
            .callers(CallerPolicy::sip_only())
            .users(UserPolicy::named(["thelve-runtime"]))
            .router(AssignmentPolicy::fixed("thelve-runtime"))
            .sip(
                SipConfig::bind("127.0.0.1:0")
                    .ice(rvoip_sip::SipIcePolicy::Lite)
                    .allow(Role::Caller, [Capability::Voice]),
            )
            .build()
            .await;
        assert!(
            matches!(result, Err(AppError::Policy(_))),
            "lite with no advertised, public, or discoverable address must refuse"
        );
    }

    /// A listener that cannot learn its reachable address must refuse to
    /// start. Advertising an unreachable one produces calls that connect and
    /// carry no audio, which is far harder to diagnose than a refusal.
    #[cfg(feature = "sip")]
    #[tokio::test]
    async fn stun_discovery_fails_closed_rather_than_advertising_a_guess() {
        // A STUN server that is not there. Discovery exhausts its budget and
        // the error must surface rather than falling back to the bind address.
        let unreachable: SocketAddr = "127.0.0.1:1".parse().expect("addr");
        let sip_addr: SocketAddr = "127.0.0.1:5060".parse().expect("addr");
        let error = discover_advertised_addr(unreachable, sip_addr)
            .await
            .expect_err("an unreachable STUN server cannot yield an address");
        assert!(
            format!("{error}").contains("STUN discovery failed"),
            "unexpected error: {error}"
        );
    }

    /// A statically configured address is the operator's decision and must
    /// not be second-guessed by a probe.
    #[cfg(feature = "sip")]
    #[test]
    fn a_static_advertised_address_is_kept_alongside_a_stun_server() {
        let explicit: SocketAddr = "203.0.113.5:5060".parse().expect("addr");
        let stun: SocketAddr = "198.51.100.1:3478".parse().expect("addr");
        let config = SipConfig::bind("0.0.0.0:5060")
            .advertised_addr(explicit)
            .discover_advertised_addr(stun);
        assert_eq!(config.sip_advertised_addr, Some(explicit));
        assert_eq!(config.stun_server, Some(stun));
    }

    /// Media posture set on the builder must reach the coordinator, or a
    /// deployment that asked for encryption silently carries calls in clear.
    #[cfg(feature = "sip")]
    #[test]
    fn media_posture_reaches_the_low_level_config() {
        use rvoip_sip::PlayoutConfig;

        let bind: SocketAddr = "127.0.0.1:5060".parse().expect("addr");

        // Default: unchanged from every release before this.
        let plain = make_low_sip_config(&SipConfig::bind("127.0.0.1:5060"), bind);
        assert!(plain.playout.is_none());
        assert!(!plain.offer_srtp);
        assert!(!plain.srtp_required);

        let carrier = make_low_sip_config(
            &SipConfig::bind("0.0.0.0:5060")
                .tenant("tenant-a")
                .trusted_trunk("192.0.2.0/24", "carrier-a"),
            bind,
        );
        assert!(
            carrier.playout.is_some(),
            "a carrier-admitted trunk must not inherit raw arrival-order audio"
        );

        let carrier_lab = make_low_sip_config(
            &SipConfig::bind("127.0.0.1:5060")
                .tenant("tenant-a")
                .trusted_trunk("127.0.0.1/32", "carrier-lab")
                .disable_playout(),
            bind,
        );
        assert!(carrier_lab.playout.is_none());

        let smoothed = make_low_sip_config(
            &SipConfig::bind("127.0.0.1:5060").playout(PlayoutConfig {
                target_depth_frames: 4,
                ..PlayoutConfig::default()
            }),
            bind,
        );
        assert_eq!(
            smoothed
                .playout
                .expect("playout reaches the coordinator")
                .target_depth_frames,
            4
        );

        // Preferred offers but tolerates plaintext; required refuses it.
        let preferred = make_low_sip_config(
            &SipConfig::bind("127.0.0.1:5060").media_security(SipMediaSecurity::Preferred),
            bind,
        );
        assert!(preferred.offer_srtp);
        assert!(
            !preferred.srtp_required,
            "preferred must fall back, or it is not preferred"
        );

        let required = make_low_sip_config(
            &SipConfig::bind("127.0.0.1:5060").media_security(SipMediaSecurity::Required),
            bind,
        );
        assert!(required.offer_srtp && required.srtp_required);
    }

    #[cfg(feature = "sip")]
    #[test]
    fn tls_identity_and_codec_offer_reach_the_low_level_config() {
        let udp_bind: SocketAddr = "127.0.0.1:5060".parse().expect("UDP bind");
        let tls_bind: SocketAddr = "0.0.0.0:5061".parse().expect("TLS bind");
        let tls_advertised: SocketAddr = "192.0.2.10:5061".parse().expect("TLS advertised");
        let config = SipConfig::bind(udp_bind.to_string())
            .tls_advertised_addr(tls_advertised)
            .tls_listener(
                tls_bind,
                "/run/secrets/sip-cert.pem",
                "/run/secrets/sip-key.pem",
            )
            .tls_extra_ca("/run/secrets/carrier-ca.pem")
            .media_security(SipMediaSecurity::Required)
            .offered_codecs([0, 8, 101]);

        let low = make_low_sip_config(&config, udp_bind);
        assert_eq!(low.sip_tls_mode, SipTlsMode::ClientAndServer);
        assert_eq!(low.tls_bind_addr, Some(tls_bind));
        assert_eq!(low.tls_advertised_addr, Some(tls_advertised));
        assert_eq!(
            low.tls_cert_path.as_deref(),
            Some(std::path::Path::new("/run/secrets/sip-cert.pem"))
        );
        assert_eq!(
            low.tls_key_path.as_deref(),
            Some(std::path::Path::new("/run/secrets/sip-key.pem"))
        );
        assert_eq!(
            low.tls_extra_ca_path.as_deref(),
            Some(std::path::Path::new("/run/secrets/carrier-ca.pem"))
        );
        assert_eq!(low.offered_codecs, vec![0, 8, 101]);
        assert!(low.offer_srtp && low.srtp_required);
        low.validate().expect("complete TLS/SRTP policy validates");

        let debug = format!("{config:?}");
        assert!(!debug.contains("sip-key.pem"));
        assert!(!debug.contains("carrier-ca.pem"));
    }

    #[cfg(feature = "sip")]
    #[tokio::test]
    async fn tls_advertisement_without_identity_fails_closed() {
        let result = RvoipApp::builder()
            .callers(CallerPolicy::sip_only())
            .users(UserPolicy::named(["operator"]))
            .router(AssignmentPolicy::fixed("operator"))
            .sip(
                SipConfig::bind("127.0.0.1:0")
                    .tls_advertised_addr("192.0.2.10:5061".parse().expect("TLS address"))
                    .allow(Role::Caller, [Capability::Voice]),
            )
            .build()
            .await;
        assert!(
            matches!(result, Err(AppError::Policy(detail)) if detail.contains("requires tls_listener")),
            "TLS advertisement without a certificate-bearing listener must fail startup"
        );
    }

    #[cfg(feature = "sip")]
    #[test]
    fn sip_config_debug_redacts_registrar_credentials_and_tls_paths() {
        let config = SipConfig::bind("127.0.0.1:5060")
            .registrar_users([("alice", "super-secret-password")])
            .tls_listener(
                "127.0.0.1:5061".parse().expect("TLS bind"),
                "/run/secrets/private-cert.pem",
                "/run/secrets/private-key.pem",
            );
        let debug = format!("{config:?}");
        assert!(!debug.contains("alice"));
        assert!(!debug.contains("super-secret-password"));
        assert!(!debug.contains("private-cert.pem"));
        assert!(!debug.contains("private-key.pem"));
        assert!(debug.contains("registrar_user_count: 1"));
    }

    #[cfg(feature = "sip")]
    #[test]
    fn remote_endpoint_profile_fails_closed_until_tls_srtp_identity_and_media_are_complete() {
        let incomplete = SipConfig::bind("127.0.0.1:5060").remote_endpoint_profile();
        assert!(matches!(
            validate_remote_endpoint_profile(&incomplete),
            Err(AppError::Policy(detail)) if detail.contains("remote SIP endpoint profile requires")
        ));

        let complete = SipConfig::bind("127.0.0.1:5060")
            .remote_endpoint_profile()
            .registrar_users([("alice", "secret")])
            .tls_listener(
                "0.0.0.0:5061".parse().unwrap(),
                "/run/secrets/sip-cert.pem",
                "/run/secrets/sip-key.pem",
            )
            .media_security(SipMediaSecurity::Required)
            .media_public_addr("192.0.2.10:20000".parse().unwrap());
        validate_remote_endpoint_profile(&complete).expect("complete profile passes preflight");
    }

    #[cfg(feature = "sip")]
    #[test]
    fn sip_egress_profile_retains_only_bounded_public_policy() {
        let revision = SipProfileRevision::new("carrier-profile-v1").expect("revision");
        let profile =
            SipEgressProfileConfig::new(revision.clone(), LowSipConfig::local("egress", 50_620))
                .allow_initial_headers(["X-Carrier-Account", "P-Charge-Info"]);
        let config = SipConfig::bind("127.0.0.1:5060").egress_profile(profile);

        assert_eq!(config.egress_profiles.len(), 1);
        assert_eq!(config.egress_profiles[0].revision, revision);
        let debug = format!("{:?}", config.egress_profiles[0]);
        assert!(!debug.contains("carrier-profile-v1"));
        assert!(!debug.contains("X-Carrier-Account"));
        assert!(debug.contains("allowed_initial_header_count: 2"));
    }
    use super::*;
    use rvoip_core::connection::Transport as CoreTransport;

    #[test]
    fn role_capabilities_gate_transport_capability() {
        let cfg = WebRtcConfig::ws("127.0.0.1:0")
            .allow(Role::Caller, [Capability::Text, Capability::Voice]);

        assert!(cfg.role_capabilities.allows(Role::Caller, Capability::Text));
        assert!(!cfg.role_capabilities.allows(Role::User, Capability::Text));
    }

    #[test]
    fn webrtc_media_can_bind_a_bounded_range_and_advertise_public_nat() {
        let bind_ip = "0.0.0.0".parse().expect("bind IP");
        let public_ip = "203.0.113.44".parse().expect("public IP");
        let cfg = WebRtcConfig::ws("127.0.0.1:8091")
            .media_udp_port_range(bind_ip, 49_152, 50_175)
            .nat_1to1_ip(public_ip);

        assert_eq!(cfg.media.udp_bind, "0.0.0.0:0");
        assert_eq!(
            cfg.media.udp_port_range,
            Some(UdpPortRangeConfig {
                bind_ip,
                port_start: 49_152,
                port_end: 50_175,
            })
        );
        assert_eq!(cfg.media.nat_1to1_ips, vec!["203.0.113.44"]);
        assert_eq!(
            cfg.media.nat_1to1_candidate_type,
            Nat1To1CandidateType::Host
        );
    }

    #[test]
    fn caller_policy_selects_the_inbound_transport() {
        let sip = CallerPolicy::sip_only();
        assert!(sip.allows(Transport::Sip));
        assert!(!sip.allows(Transport::WebRtc));

        let both = CallerPolicy::only([Transport::Sip, Transport::WebRtc]);
        assert!(both.allows(Transport::Sip));
        assert!(both.allows(Transport::WebRtc));
    }

    #[test]
    fn sip_advertisement_preserves_wildcard_bind_and_sets_media_ip() {
        let advertised = "192.0.2.10:5060".parse().expect("advertised address");
        let config = SipConfig::bind("0.0.0.0:5060").advertised_addr(advertised);
        let low = make_low_sip_config(&config, "0.0.0.0:5060".parse().expect("bind"));

        assert_eq!(
            low.bind_addr,
            "0.0.0.0:5060".parse::<SocketAddr>().expect("wildcard bind")
        );
        assert_eq!(
            low.local_ip,
            "0.0.0.0".parse::<std::net::IpAddr>().expect("wildcard IP")
        );
        assert_eq!(low.sip_advertised_addr, Some(advertised));
        assert_eq!(
            low.media_public_addr,
            Some("192.0.2.10:0".parse::<SocketAddr>().expect("media address"))
        );
    }

    #[test]
    fn explicit_media_advertisement_overrides_sip_advertised_ip() {
        let config = SipConfig::bind("0.0.0.0:5060")
            .advertised_addr("192.0.2.10:5060".parse().expect("SIP address"))
            .media_public_addr("198.51.100.20:0".parse().expect("media address"));
        let low = make_low_sip_config(&config, "0.0.0.0:5060".parse().expect("bind"));

        assert_eq!(
            low.media_public_addr,
            Some(
                "198.51.100.20:0"
                    .parse::<SocketAddr>()
                    .expect("media address")
            )
        );
    }

    #[test]
    fn explicit_sip_media_ports_reach_the_low_level_allocator() {
        let config = SipConfig::bind("0.0.0.0:5060").media_ports(16_384, 32_768);
        let low = make_low_sip_config(&config, "0.0.0.0:5060".parse().expect("bind"));

        assert_eq!(low.media_port_start, 16_384);
        assert_eq!(low.media_port_end, 32_768);
    }

    #[test]
    fn fixed_assignment_must_be_allowed_user() {
        let allowed = UserPolicy::named(["alice"]);
        assert!(allowed.allows("alice"));
        assert!(!allowed.allows("bob"));
    }

    #[test]
    fn directory_uses_voice_routing_order() {
        let directory = Directory::default();
        let sip_conn = "sip:alice@callcenter.local".to_string();
        let webrtc_conn = ConnectionId::new();
        directory.add_sip_aor("alice", sip_conn.clone());
        directory.add_active_connection("alice", Transport::WebRtc, webrtc_conn.clone());

        let policy = VoiceRoutingPolicy::prefer([Transport::WebRtc, Transport::Sip]);
        match directory.find("alice", &policy) {
            Some(UserContact::ActiveConnection { connection_id, .. }) => {
                assert_eq!(connection_id, webrtc_conn);
            }
            other => panic!("expected WebRTC active connection, got {other:?}"),
        }

        let policy = VoiceRoutingPolicy::prefer([Transport::Sip, Transport::WebRtc]);
        match directory.find("alice", &policy) {
            Some(UserContact::SipAor(aor)) => assert_eq!(aor, sip_conn),
            other => panic!("expected SIP AOR, got {other:?}"),
        }
    }

    #[test]
    fn directory_prefers_the_newest_connection_and_forgets_ended_ones() {
        let directory = Directory::default();
        let (old, new) = (ConnectionId::new(), ConnectionId::new());
        directory.add_active_connection("bob", Transport::WebRtc, old.clone());
        directory.add_active_connection("bob", Transport::WebRtc, new.clone());
        let policy = VoiceRoutingPolicy::prefer([Transport::WebRtc]);
        let resolved = |directory: &Directory| match directory.find("bob", &policy) {
            Some(UserContact::ActiveConnection { connection_id, .. }) => Some(connection_id),
            None => None,
            other => panic!("expected an active connection, got {other:?}"),
        };
        assert_eq!(resolved(&directory), Some(new.clone()));

        directory.forget_connection(&new);
        assert_eq!(resolved(&directory), Some(old.clone()));
        directory.forget_connection(&ConnectionId::new());
        directory.forget_connection(&old);
        assert_eq!(resolved(&directory), None);
        assert!(directory.connections.is_empty());
    }

    #[tokio::test]
    async fn wildcard_sip_bind_requires_advertised_address() {
        let result = RvoipApp::builder()
            .callers(CallerPolicy::sip_only())
            .sip(SipConfig::bind("0.0.0.0:5060").allow(Role::Caller, [Capability::Voice]))
            .users(UserPolicy::named(["vapi-agent"]))
            .router(AssignmentPolicy::fixed("vapi-agent"))
            .build()
            .await;

        match result {
            Err(AppError::Policy(reason)) => {
                assert!(reason.contains("advertised address"), "{reason}");
            }
            Err(other) => panic!("expected advertised-address policy error, got {other}"),
            Ok(_) => panic!("wildcard SIP bind must fail without an advertised address"),
        }
    }

    /// Build one app with adapters actually registered, in authoritative
    /// mode. If the builder did not install both correctness primitives
    /// before adapter registration, core would have refused installation and
    /// this build would fail — so a successful build with both receivers in
    /// hand *is* the ordering proof.
    async fn authoritative_app(config: AuthoritativeIngressConfig) -> RvoipApp {
        RvoipApp::builder()
            .callers(CallerPolicy::sip_only())
            .sip(
                SipConfig::bind("127.0.0.1:0")
                    .domain("test.local")
                    .allow(Role::Caller, [Capability::Voice]),
            )
            .users(UserPolicy::named(["agent"]))
            .router(AssignmentPolicy::fixed("agent"))
            .authoritative_ingress(config)
            .build()
            .await
            .expect("build authoritative app")
    }

    #[tokio::test]
    async fn authoritative_ingress_installs_before_adapters_and_hands_over_receivers() {
        let app = authoritative_app(AuthoritativeIngressConfig::default()).await;

        let ingress = app
            .take_authoritative_ingress()
            .expect("authoritative receivers");
        assert!(!ingress.admissions.is_closed());

        let health = app.ingress_health();
        assert_eq!(health.mode, IngressMode::Authoritative);
        assert_eq!(
            health.operational_stream,
            OperationalEventStreamHealth::Healthy
        );
        assert!(health.admits_new_work);
    }

    #[tokio::test]
    async fn authoritative_ingress_has_exactly_one_consumer() {
        let app = authoritative_app(AuthoritativeIngressConfig::default()).await;

        assert!(app.take_authoritative_ingress().is_some());
        assert!(
            app.take_authoritative_ingress().is_none(),
            "a second correctness consumer would defeat the boundary"
        );
    }

    #[tokio::test]
    async fn capacity_one_stream_is_a_supported_configuration() {
        // The register's acceptance matrix runs at capacity one, where every
        // delivery is a backpressure decision.
        let app = authoritative_app(AuthoritativeIngressConfig::new(
            1,
            Duration::from_secs(1),
            1,
        ))
        .await;

        let ingress = app
            .take_authoritative_ingress()
            .expect("authoritative receivers");
        drop(ingress);
        assert_eq!(app.ingress_health().mode, IngressMode::Authoritative);
    }

    #[tokio::test]
    async fn losing_the_operational_receiver_degrades_readiness() {
        use rvoip_core::conversation::ConversationPolicy;

        let app = authoritative_app(AuthoritativeIngressConfig::default()).await;
        let ingress = app
            .take_authoritative_ingress()
            .expect("authoritative receivers");

        assert!(app.ingress_health().admits_new_work);

        // Losing the correctness receiver must be observable as degraded
        // readiness, not a log line the operator never reads.
        drop(ingress.operational);
        let _ = app
            .state
            .orchestrator
            .open_conversation(
                TenantId::new(),
                ConversationPolicy::default(),
                HashMap::new(),
            )
            .await;

        let health = app.ingress_health();
        assert_eq!(
            health.operational_stream,
            OperationalEventStreamHealth::Degraded
        );
        assert!(
            !health.admits_new_work,
            "a degraded runtime must stop claiming it can take new calls"
        );
    }

    #[tokio::test]
    async fn convenience_mode_reads_the_lossless_streams_itself() {
        let app = RvoipApp::builder()
            .callers(CallerPolicy::sip_only())
            .sip(
                SipConfig::bind("127.0.0.1:0")
                    .domain("test.local")
                    .allow(Role::Caller, [Capability::Voice]),
            )
            .users(UserPolicy::named(["agent"]))
            .router(AssignmentPolicy::fixed("agent"))
            .build()
            .await
            .expect("build convenience app");

        assert!(app.take_authoritative_ingress().is_none());
        let health = app.ingress_health();
        assert_eq!(health.mode, IngressMode::Convenience);
        // The app installed core's gate and stream and keeps both to itself.
        assert_eq!(
            health.operational_stream,
            OperationalEventStreamHealth::Healthy
        );
        assert!(health.admits_new_work);
        assert!(!health.observational_loss);
    }

    #[tokio::test]
    async fn drain_is_bounded_and_reports_its_outcome() {
        let app = authoritative_app(AuthoritativeIngressConfig::default()).await;
        let _ingress = app.take_authoritative_ingress();

        // An idle runtime converges well inside the budget; the point is
        // that the join point exists and answers honestly either way.
        let outcome = app.drain(Duration::from_secs(5)).await;
        assert!(outcome.completed, "idle drain should finish in budget");
        assert_eq!(outcome.remaining_tasks, 0);
        assert_eq!(outcome.ai_teardowns_remaining, 0);
    }

    #[tokio::test]
    async fn plain_drain_leaves_ai_work_running() {
        let app = authoritative_app(AuthoritativeIngressConfig::default()).await;
        let _ingress = app.take_authoritative_ingress();
        let outcome = app.drain(Duration::from_secs(5)).await;
        assert!(outcome.completed);
        // `drain` does not stop AI admission: the attach fails only because
        // the Connection is unknown.
        assert!(!matches!(
            app.state
                .orchestrator
                .attach_ai(ConnectionId::new(), rvoip_core::AiAttachOptions::new("any"),)
                .await,
            Err(rvoip_core::RvoipError::InvalidState(_))
        ));
    }

    #[tokio::test]
    async fn drain_for_shutdown_is_bounded_and_refuses_ai_work() {
        let app = authoritative_app(AuthoritativeIngressConfig::default()).await;
        let _ingress = app.take_authoritative_ingress();
        let outcome = app.drain_for_shutdown(Duration::from_secs(5)).await;
        assert!(outcome.completed, "idle drain should finish in budget");
        assert_eq!(outcome.remaining_tasks, 0);
        assert_eq!(outcome.ai_teardowns_remaining, 0);
        // Whatever Sessions the app holds end in bounds and return their
        // quota slots.
        assert_eq!(outcome.sessions_forced, 0);
        assert_eq!(outcome.tenants_in_use, 0);
        // AI work is refused once the drain has begun.
        assert!(matches!(
            app.state
                .orchestrator
                .attach_ai(ConnectionId::new(), rvoip_core::AiAttachOptions::new("any"),)
                .await,
            Err(rvoip_core::RvoipError::InvalidState(_))
        ));
    }

    #[tokio::test]
    async fn unregistered_sip_user_fails_contact_resolution() {
        let test_password = format!(
            "test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        );
        let app = RvoipApp::builder()
            .sip(
                SipConfig::bind("127.0.0.1:0")
                    .domain("callcenter.local")
                    .allow(Role::User, [Capability::Voice])
                    .registrar_users([("alice", test_password.as_str())]),
            )
            .users(UserPolicy::named(["alice"]))
            .router(AssignmentPolicy::fixed("alice"))
            .build()
            .await
            .expect("build SIP app");

        let result = app.resolve_user_voice_contact("alice").await;
        match result {
            Err(AppError::ContactResolution(reason)) => {
                assert!(
                    reason.contains("no live contacts")
                        || reason.contains("User not found")
                        || reason.contains("user-not-found"),
                    "{reason}"
                );
            }
            Err(other) => panic!("expected contact resolution failure, got {other}"),
            Ok(contact) => panic!("unexpected contact resolution: {contact:?}"),
        }
    }

    /// The day-one gateway posture in one test: a REAL INVITE arriving at
    /// an app built with BOTH the authoritative admission gate and a
    /// trusted-trunk listener policy must surface as an admission ticket,
    /// and accepting that ticket must answer the call. Neither primitive
    /// had live-INVITE coverage in combination before this.
    #[tokio::test]
    async fn authoritative_trunk_invite_surfaces_an_admission_ticket() {
        let app = RvoipApp::builder()
            .callers(CallerPolicy::sip_only())
            .sip(
                SipConfig::bind("127.0.0.1:0")
                    .domain("test.local")
                    .tenant("edge-namespace")
                    .trusted_trunk("127.0.0.0/8", "trunk-under-test")
                    .allow(Role::Caller, [Capability::Voice]),
            )
            .users(UserPolicy::named(["agent"]))
            .router(AssignmentPolicy::fixed("agent"))
            .authoritative_ingress(AuthoritativeIngressConfig::default())
            .build()
            .await
            .expect("build authoritative trunk app");
        let AuthoritativeIngress {
            mut admissions,
            operational,
        } = app
            .take_authoritative_ingress()
            .expect("authoritative receivers");
        // Losing the operational receiver degrades the runtime and stops
        // admission by design; a real owner holds and drains it.
        let _operational_drain = tokio::spawn(async move {
            let mut operational = operational;
            while operational.recv().await.is_some() {}
        });
        let gateway = app.addresses().sip.expect("SIP listener");

        let caller_addr = resolve_udp_bind_addr("127.0.0.1:0".parse().expect("loopback socket"))
            .expect("allocate caller port");
        let caller = UnifiedCoordinator::new(LowSipConfig::on(
            "caller",
            caller_addr.ip(),
            caller_addr.port(),
        ))
        .await
        .expect("start SIP caller");
        let call_id = caller
            .invite(
                Some(format!("sip:caller@{caller_addr}")),
                format!("sip:+15550001111@{gateway}"),
            )
            .send()
            .await
            .expect("send SIP INVITE");

        let ticket = tokio::time::timeout(Duration::from_secs(10), admissions.recv())
            .await
            .expect("an admission ticket must be presented for a trusted-trunk INVITE")
            .expect("admission stream must stay open");
        let principal = ticket
            .authenticated_principal()
            .expect("trunk-matched INVITE carries a principal");
        assert_eq!(principal.subject, "trunk-under-test");
        assert_eq!(principal.method, AuthenticationMethod::TrustedNetwork);
        assert_eq!(
            principal.trusted_network,
            Some("127.0.0.0/8".parse().expect("CIDR"))
        );
        ticket.accept().await.expect("accept the admitted call");

        let _ = caller.bye(&call_id).send().await;
        let _ = caller.shutdown_gracefully(None).await;
    }

    #[tokio::test]
    async fn sip_caller_inbound_emits_accepted_call() {
        let app = RvoipApp::builder()
            .callers(CallerPolicy::sip_only())
            .sip(
                SipConfig::bind("127.0.0.1:0")
                    .domain("test.local")
                    .allow(Role::Caller, [Capability::Voice]),
            )
            .users(UserPolicy::named(["vapi-agent"]))
            .router(AssignmentPolicy::fixed("vapi-agent"))
            .build()
            .await
            .expect("build SIP caller app");
        let mut app_events = app.subscribe_events();
        let gateway = app.addresses().sip.expect("SIP listener");

        let caller_addr = resolve_udp_bind_addr("127.0.0.1:0".parse().expect("loopback socket"))
            .expect("allocate caller port");
        let caller = UnifiedCoordinator::new(LowSipConfig::on(
            "caller",
            caller_addr.ip(),
            caller_addr.port(),
        ))
        .await
        .expect("start SIP caller");
        let call_id = caller
            .invite(
                Some(format!("sip:caller@{caller_addr}")),
                format!("sip:vapi@{gateway}"),
            )
            .send()
            .await
            .expect("send SIP INVITE");

        let (connection_id, transport) = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match app_events.recv().await {
                    Ok(AppEvent {
                        kind:
                            AppEventKind::CallAccepted {
                                connection_id,
                                transport,
                            },
                        ..
                    }) => break (connection_id, transport),
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => {
                        panic!("app event stream closed before inbound acceptance")
                    }
                }
            }
        })
        .await
        .expect("inbound SIP caller was not accepted");

        assert_eq!(transport, Transport::Sip);
        assert_eq!(
            app.orchestrator()
                .connection_transport(&connection_id)
                .expect("accepted connection transport"),
            CoreTransport::Sip
        );
        assert!(
            app.orchestrator().session_of(&connection_id).is_some(),
            "accepted caller must be routed into the app session"
        );

        let _ = caller.bye(&call_id).send().await;
        let _ = caller.shutdown_gracefully(None).await;
    }

    #[tokio::test]
    async fn webrtc_voice_caller_emits_accepted_call() {
        use rvoip_webrtc::peer::{PeerRole, RvoipPeerConnection};

        let app = RvoipApp::builder()
            .callers(CallerPolicy::webrtc_only())
            .webrtc(WebRtcConfig::ws("127.0.0.1:0").allow(Role::Caller, [Capability::Voice]))
            .users(UserPolicy::named(["vapi-agent"]))
            .router(AssignmentPolicy::fixed("vapi-agent"))
            .build()
            .await
            .expect("build WebRTC caller app");
        let mut app_events = app.subscribe_events();
        let adapter = app.webrtc_adapter().expect("WebRTC adapter");

        let mut peer_config = LowWebRtcConfig::loopback();
        peer_config.trickle_ice = false;
        let caller = RvoipPeerConnection::new(&peer_config, PeerRole::Offerer)
            .await
            .expect("create WebRTC caller");
        let offer = caller
            .create_offer_and_gather()
            .await
            .expect("create WebRTC offer");
        let offered_connection = adapter
            .apply_remote_offer(&offer)
            .await
            .expect("apply WebRTC offer");
        let answer = adapter
            .local_sdp(&offered_connection)
            .expect("WebRTC answer");
        caller
            .set_remote_answer(&answer)
            .await
            .expect("apply WebRTC answer");

        let accepted_connection = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match app_events.recv().await {
                    Ok(AppEvent {
                        kind:
                            AppEventKind::CallAccepted {
                                connection_id,
                                transport: Transport::WebRtc,
                            },
                        ..
                    }) => break connection_id,
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => {
                        panic!("app event stream closed before WebRTC acceptance")
                    }
                }
            }
        })
        .await
        .expect("inbound WebRTC caller was not accepted");

        assert_eq!(accepted_connection, offered_connection);
        assert_eq!(
            app.orchestrator()
                .connection_transport(&accepted_connection)
                .expect("accepted connection transport"),
            CoreTransport::WebRtc
        );
        assert!(
            app.orchestrator()
                .session_of(&accepted_connection)
                .is_some(),
            "accepted WebRTC caller must be routed into the app session"
        );

        let _ = app
            .orchestrator()
            .end_connection(accepted_connection, rvoip_core::adapter::EndReason::Normal)
            .await;
        let _ = caller.close().await;
    }
}
