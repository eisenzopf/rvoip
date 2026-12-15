//! # rvoip-client — single-Identity client SDK
//!
//! The unifying `Client` surface from `INTERFACE_DESIGN.md` §15. Wraps
//! the per-protocol native clients (`rvoip-uctp::client`,
//! `rvoip-sip::api`, `rvoip-webrtc::client`) behind a verb-shaped API
//! tuned for mobile / web / desktop / embedded apps that act as a
//! single Identity in a single tenant.
//!
//! ## Status — experimental UCTP QUIC client
//!
//! `Client::connect("uctp+quic://...")` performs the QUIC dial and UCTP
//! bearer handshake, `Client::call(..., SessionMedium::Voice)` sends a
//! `session.invite`, and `SessionHandle::end()` sends `session.end`.
//! SIP and WebRTC client dispatch are still explicit future work.
//!
//! To build a working SIP client today, use
//! [`rvoip-sip`](https://docs.rs/rvoip-sip) directly — `StreamPeer` /
//! `SessionHandle` for full control, or `Endpoint` for a PBX-account softphone.
//! This SDK will point there until its per-protocol dispatch lands.
//!
//! ## Why a separate crate?
//!
//! Per §15.1, the server-side `Orchestrator` surface is multi-tenant
//! and command/event-shaped — wrong fit for a client app driving one
//! user's calls. `Client` carries tenancy implicitly, picks one
//! substrate at construction time, and exposes `.call().await`
//! returning a `SessionHandle` rather than the command/event /
//! correlation-id dance the server uses.
//!
//! ## Quick start
//!
//! ```no_run
//! use rvoip_client::{Client, Credential, CallTarget, SessionMedium};
//!
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! let client = Client::connect(
//!     "uctp+quic://thelve.example.com:4433",
//!     Credential::Bearer("alice-token".into()),
//! ).await?;
//!
//! let session = client.call(
//!     CallTarget::Identity("id_bob".into()),
//!     SessionMedium::Voice,
//! ).await?;
//! # let _ = session;
//! # Ok(()) }
//! ```
//!
//! ## Status
//!
//! v1 ships a concrete **UCTP QUIC signaling happy path**. Non-trivial
//! flows (`incoming()` accept/reject, SIP/WebRTC dispatch,
//! multi-substrate priority fall-through, `conversations()` history)
//! land incrementally as consumers exercise them.

#![warn(rust_2018_idioms)]
#![allow(missing_docs)]

use rvoip_core_traits::ids::{ConnectionId, ConversationId, MessageId, SessionId};
use rvoip_core_traits::DataMessage;
use std::collections::HashMap;
#[cfg(feature = "uctp")]
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::{mpsc, watch, RwLock};

/// Per-protocol native client surface re-exports. Per
/// `INTERFACE_DESIGN.md` §15.3, developers who don't want the
/// unifying `Client` can reach for these directly.
#[cfg(feature = "sip")]
pub mod sip {
    pub use rvoip_sip::api;
}
#[cfg(feature = "webrtc")]
pub mod webrtc {
    pub use rvoip_webrtc::*;
}
#[cfg(feature = "uctp")]
pub mod uctp {
    pub use rvoip_uctp::*;
}

/// Credential the client presents at `connect` time. Concrete shape
/// matches the `Credential` enum in `rvoip-core-traits::identity`,
/// but is re-defined locally so the client crate doesn't depend on
/// the orchestrator's identity model directly.
#[derive(Clone)]
pub enum Credential {
    Bearer(String),
    OAuth2Dpop {
        access_token: String,
        dpop_proof: String,
    },
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bearer(token) => formatter
                .debug_struct("Bearer")
                .field("token_present", &!token.is_empty())
                .field("token_len", &token.len())
                .finish(),
            Self::OAuth2Dpop {
                access_token,
                dpop_proof,
            } => formatter
                .debug_struct("OAuth2Dpop")
                .field("access_token_present", &!access_token.is_empty())
                .field("access_token_len", &access_token.len())
                .field("dpop_proof_present", &!dpop_proof.is_empty())
                .field("dpop_proof_len", &dpop_proof.len())
                .finish(),
        }
    }
}

/// Options for `Client::connect_with_options`.
#[derive(Clone, Default)]
pub struct ClientOptions {
    /// Pre-bound QUIC endpoint. When absent, the client binds an ephemeral
    /// UDP socket on `0.0.0.0:0`.
    #[cfg(feature = "uctp")]
    pub quic_endpoint: Option<Arc<quinn::Endpoint>>,
    /// TLS client config for QUIC. Production defaults use WebPKI roots;
    /// tests and local development can pass a pinned self-signed config.
    #[cfg(feature = "uctp")]
    pub quic_client_config: Option<Arc<rustls::ClientConfig>>,
    /// Override the TLS server name. Defaults to the URI host.
    pub server_name: Option<String>,
    /// Device id advertised in `auth.hello`.
    pub device_id: Option<String>,
    /// Local participant id used in outgoing session payloads after auth.
    /// If absent, the server-issued participant id from `auth.session`
    /// is used.
    pub participant_id: Option<String>,
}

/// Target of an outbound `Client::call`. Resolved at the underlying
/// substrate adapter by URL scheme: `Identity` and `Participant`
/// route through UCTP; `Uri` accepts `sip:` / `tel:` and dispatches
/// to the SIP interop adapter.
#[derive(Clone)]
pub enum CallTarget {
    Identity(String),
    Participant(String),
    Uri(String),
}

impl std::fmt::Debug for CallTarget {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self {
            Self::Identity(_) => "identity",
            Self::Participant(_) => "participant",
            Self::Uri(_) => "uri",
        };
        formatter
            .debug_struct("CallTarget")
            .field("kind", &kind)
            .finish()
    }
}

/// Medium of a Session at start time. Mirror of
/// `rvoip-core-traits::SessionMedium` to avoid pulling the
/// orchestrator crate.
#[derive(Clone, Debug)]
pub enum SessionMedium {
    Voice,
    Video,
    VoiceVideo,
    TextChat,
    ScreenShare,
}

pub enum ClientError {
    UnsupportedScheme(String),
    ConnectFailed(String),
    InvalidUri(String),
    Protocol(String),
    SessionNotFound,
    NotImplemented(&'static str),
}

impl ClientError {
    pub const fn diagnostic_class(&self) -> &'static str {
        match self {
            Self::UnsupportedScheme(_) => "unsupported-scheme",
            Self::ConnectFailed(_) => "connect",
            Self::InvalidUri(_) => "invalid-uri",
            Self::Protocol(_) => "protocol",
            Self::SessionNotFound => "session-not-found",
            Self::NotImplemented(_) => "not-implemented",
        }
    }
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "client operation failed (class={})",
            self.diagnostic_class()
        )
    }
}

impl std::fmt::Debug for ClientError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ClientError")
            .field("class", &self.diagnostic_class())
            .finish()
    }
}

impl std::error::Error for ClientError {}

pub type Result<T> = std::result::Result<T, ClientError>;

/// Connection state of a [`Client`], observed with [`Client::state`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ClientState {
    /// Authenticated and connected to the server.
    Connected,
    /// The transport closed or [`Client::close`] was called.
    Disconnected,
}

/// State of one Session, observed with [`SessionHandle::state`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SessionState {
    /// Outbound: `session.invite` sent, waiting for the peer to accept.
    Calling,
    /// Inbound: the peer invited us; [`SessionHandle::accept`] or
    /// [`SessionHandle::reject`] it.
    Ringing,
    /// The call is up.
    Active,
    /// This side put the call on hold ([`SessionHandle::hold`]).
    Held,
    /// The peer put the call on hold.
    HeldByPeer,
    /// The Session ended, was rejected, or the transport closed.
    Ended,
}

/// Per-Session state shared between a [`SessionHandle`] and the client's
/// wire event pump.
struct SessionShared {
    conversation_id: ConversationId,
    /// UCTP wire Connection identifier: the one an outbound
    /// `connection.offer` established, or the one an inbound
    /// `session.invite` named. `None` when the invite named none.
    connection_id: Option<ConnectionId>,
    state: watch::Sender<SessionState>,
    answered: AtomicBool,
    held_local: AtomicBool,
    held_remote: AtomicBool,
    muted: AtomicBool,
}

impl SessionShared {
    fn new(
        initial: SessionState,
        conversation_id: ConversationId,
        connection_id: Option<ConnectionId>,
    ) -> Arc<Self> {
        let (state, _) = watch::channel(initial);
        Arc::new(Self {
            conversation_id,
            connection_id,
            state,
            answered: AtomicBool::new(false),
            held_local: AtomicBool::new(false),
            held_remote: AtomicBool::new(false),
            muted: AtomicBool::new(false),
        })
    }

    fn is_ended(&self) -> bool {
        *self.state.borrow() == SessionState::Ended
    }

    /// Recompute the state from the flags, unless the Session has ended.
    fn refresh(&self) {
        let next = if !self.answered.load(Ordering::Acquire) {
            return;
        } else if self.held_local.load(Ordering::Acquire) {
            SessionState::Held
        } else if self.held_remote.load(Ordering::Acquire) {
            SessionState::HeldByPeer
        } else {
            SessionState::Active
        };
        self.state.send_if_modified(|state| {
            if *state == SessionState::Ended || *state == next {
                return false;
            }
            *state = next;
            true
        });
    }

    fn mark_answered(&self) {
        self.answered.store(true, Ordering::Release);
        self.refresh();
    }

    fn mark_ended(&self) {
        self.state.send_replace(SessionState::Ended);
    }
}

/// Sessions the client knows about, keyed by wire Session ID.
type SessionRegistry = Arc<StdMutex<HashMap<String, Arc<SessionShared>>>>;

/// Inbound event from the connected substrate — consumer pumps
/// `Client::incoming()` to receive these.
#[non_exhaustive]
pub enum InboundEvent {
    /// Peer is inviting us into a new Session. Consumer either
    /// `accept`s the returned handle to enter the call or `reject`s
    /// it to refuse.
    IncomingSession(SessionHandle),
    /// A Message landed in one of our Conversations.
    Message {
        conversation_id: ConversationId,
        message_id: MessageId,
        from: String,
        body: String,
    },
    DataMessage {
        connection_id: ConnectionId,
        message: DataMessage,
    },
    /// Our IdentityAssurance level changed on a Connection — usually
    /// because step-up auth completed (CONVERSATION_PROTOCOL.md §5.8).
    AssuranceChanged {
        connection_id: ConnectionId,
        new_assurance: String,
    },
    Disconnected {
        reason: String,
    },
}

impl std::fmt::Debug for InboundEvent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::IncomingSession(_) => formatter.write_str("IncomingSession"),
            Self::Message { body, .. } => formatter
                .debug_struct("Message")
                .field("body_bytes", &body.len())
                .finish(),
            Self::DataMessage { message, .. } => formatter
                .debug_struct("DataMessage")
                .field("body_bytes", &message.bytes.len())
                .finish(),
            Self::AssuranceChanged { .. } => formatter.write_str("AssuranceChanged"),
            Self::Disconnected { reason } => formatter
                .debug_struct("Disconnected")
                .field("reason_bytes", &reason.len())
                .finish(),
        }
    }
}

/// Handle to a single Session — returned from `Client::call` and
/// `InboundEvent::IncomingSession`. Carries the operations a single
/// user app needs: accept / reject / end / hold / resume / mute /
/// DTMF / streams / events.
pub struct SessionHandle {
    session_id: SessionId,
    shared: Arc<SessionShared>,
    registry: SessionRegistry,
    // `inner` holds per-substrate state. The dispatch lives behind a
    // dyn-trait so the SessionHandle's surface is substrate-agnostic.
    // For v1 this is a stub; concrete impls come from the per-
    // protocol crates as consumers exercise them.
    inner: Arc<RwLock<SessionInner>>,
}

struct SessionInner {
    transport: SessionTransport,
    participant_id: String,
}

#[derive(Clone)]
enum SessionTransport {
    #[cfg(feature = "uctp")]
    UctpQuic {
        client: Arc<rvoip_quic::UctpQuicClient>,
    },
    Unsupported,
}

impl Default for SessionInner {
    fn default() -> Self {
        Self {
            transport: SessionTransport::Unsupported,
            participant_id: String::new(),
        }
    }
}

impl std::fmt::Debug for SessionHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionHandle")
            .field("session_present", &!self.session_id.as_str().is_empty())
            .field(
                "conversation_present",
                &!self.conversation_id().as_str().is_empty(),
            )
            .field("connection_present", &self.connection_id().is_some())
            .finish_non_exhaustive()
    }
}

impl Drop for SessionHandle {
    /// A dropped handle (including an incoming Session the app never
    /// received) is no longer tracked, so the registry does not grow.
    fn drop(&mut self) {
        unregister_session(&self.registry, self.session_id.as_str(), &self.shared);
    }
}

impl SessionHandle {
    /// Refuse call control on a Session that has ended.
    fn ensure_live(&self) -> Result<()> {
        if self.shared.is_ended() {
            Err(ClientError::SessionNotFound)
        } else {
            Ok(())
        }
    }

    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }
    pub fn conversation_id(&self) -> &ConversationId {
        &self.shared.conversation_id
    }
    pub fn connection_id(&self) -> Option<&ConnectionId> {
        self.shared.connection_id.as_ref()
    }
    /// Watch this Session's state. The receiver sees every change made by
    /// this handle and by the server (accept, hold, end).
    pub fn state(&self) -> watch::Receiver<SessionState> {
        self.shared.state.subscribe()
    }

    /// Whether [`Self::mute`] is in effect.
    pub fn is_muted(&self) -> bool {
        self.shared.muted.load(Ordering::Acquire)
    }

    /// Accept an inbound Session: sends `session.accept`.
    pub async fn accept(self) -> Result<Self> {
        if self.shared.is_ended() {
            return Err(ClientError::SessionNotFound);
        }
        let participant_id = self.inner.read().await.participant_id.clone();
        let payload = payload_session_accept(participant_id)?;
        self.send_envelope(UctpMessage::SessionAccept, payload, false)
            .await?;
        self.shared.mark_answered();
        Ok(self)
    }

    /// Refuse an inbound Session: sends `session.reject`. `reason` is sent as
    /// the wire reason; `"busy"` maps to code 486, anything else to 603
    /// (decline).
    pub async fn reject(self, reason: &str) -> Result<()> {
        if self.shared.is_ended() {
            return Err(ClientError::SessionNotFound);
        }
        let participant_id = self.inner.read().await.participant_id.clone();
        let reason_code = if reason.eq_ignore_ascii_case("busy") {
            486
        } else {
            603
        };
        let payload = payload_session_reject(
            participant_id,
            reason_code,
            if reason.is_empty() { "decline" } else { reason },
        )?;
        self.send_envelope(UctpMessage::SessionReject, payload, false)
            .await?;
        self.shared.mark_ended();
        unregister_session(&self.registry, self.session_id.as_str(), &self.shared);
        Ok(())
    }

    pub async fn end(&self) -> Result<()> {
        let participant_id = self.inner.read().await.participant_id.clone();
        let payload = payload_session_end(participant_id)?;
        self.send_envelope(UctpMessage::SessionEnd, payload, false)
            .await?;
        self.shared.mark_ended();
        unregister_session(&self.registry, self.session_id.as_str(), &self.shared);
        Ok(())
    }

    /// Put the call on hold: sends `connection.update { action: "hold" }`.
    pub async fn hold(&self) -> Result<()> {
        self.send_hold(true).await
    }

    /// Take the call off hold: sends `connection.update { action: "resume" }`.
    pub async fn resume(&self) -> Result<()> {
        self.send_hold(false).await
    }

    async fn send_hold(&self, hold: bool) -> Result<()> {
        self.ensure_live()?;
        let action = if hold { "hold" } else { "resume" };
        self.send_connection_update(action).await?;
        self.shared.held_local.store(hold, Ordering::Release);
        self.shared.refresh();
        Ok(())
    }

    /// Mute this side: sends `connection.update { action: "mute" }` and
    /// records the muted flag reported by [`Self::is_muted`]. The client
    /// sends no media itself, so the flag gates nothing locally; the
    /// application stops sending audio while muted.
    pub async fn mute(&self) -> Result<()> {
        self.ensure_live()?;
        self.shared.muted.store(true, Ordering::Release);
        if let Err(error) = self.send_connection_update("mute").await {
            self.shared.muted.store(false, Ordering::Release);
            return Err(error);
        }
        Ok(())
    }

    /// Undo [`Self::mute`]: sends `connection.update { action: "unmute" }`.
    /// Servers that do not know the action acknowledge it and ignore it.
    pub async fn unmute(&self) -> Result<()> {
        self.ensure_live()?;
        self.send_connection_update("unmute").await?;
        self.shared.muted.store(false, Ordering::Release);
        Ok(())
    }

    /// Send DTMF digits as `dtmf.send` (RFC 4733 method, 100 ms each).
    pub async fn send_dtmf(&self, digits: &str) -> Result<()> {
        self.send_dtmf_with_duration(digits, 100).await
    }

    /// Send DTMF digits as `dtmf.send` with an explicit per-digit duration.
    pub async fn send_dtmf_with_duration(&self, digits: &str, duration_ms: u32) -> Result<()> {
        self.ensure_live()?;
        if digits.is_empty()
            || !digits
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, '*' | '#' | 'A'..='D' | 'a'..='d'))
        {
            return Err(ClientError::Protocol("invalid DTMF digits".into()));
        }
        let payload = payload_dtmf(digits, duration_ms)?;
        self.send_envelope(UctpMessage::DtmfSend, payload, true)
            .await
    }

    async fn send_connection_update(&self, action: &str) -> Result<()> {
        let payload = payload_connection_update(action)?;
        self.send_envelope(UctpMessage::ConnectionUpdate, payload, true)
            .await
    }

    /// Send one Session-scoped envelope. `needs_connection` envelopes carry
    /// the wire Connection ID and fail when the Session has none.
    async fn send_envelope(
        &self,
        message: UctpMessage,
        payload: UctpPayload,
        needs_connection: bool,
    ) -> Result<()> {
        if needs_connection && self.connection_id().is_none() {
            return Err(ClientError::NotImplemented(
                "this Session operation requires an established Connection",
            ));
        }
        let inner = self.inner.read().await;
        match &inner.transport {
            #[cfg(feature = "uctp")]
            SessionTransport::UctpQuic { client } => {
                let mut env = rvoip_uctp::envelope::UctpEnvelope::new(message.wire(), payload)
                    .with_sid(self.session_id.to_string());
                if needs_connection {
                    if let Some(connection_id) = self.connection_id() {
                        env = env.with_connid(connection_id.to_string());
                    }
                }
                client
                    .send(env)
                    .await
                    .map_err(|e| ClientError::ConnectFailed(e.to_string()))
            }
            SessionTransport::Unsupported => {
                let _ = (message, payload);
                Err(ClientError::NotImplemented(
                    "SessionHandle operations need a connected substrate",
                ))
            }
        }
    }

    /// Send application data over this Session's established Connection.
    ///
    /// Outbound UCTP calls establish the wire Connection during
    /// [`Client::call`], so callers do not have to manually coordinate
    /// Conversation, Session, and Connection identifiers.
    pub async fn send_data_message(&self, message: DataMessage) -> Result<MessageId> {
        let connection_id = self.connection_id().ok_or(ClientError::NotImplemented(
            "SessionHandle::send_data_message requires an established Connection",
        ))?;
        let inner = self.inner.read().await;
        match &inner.transport {
            #[cfg(feature = "uctp")]
            SessionTransport::UctpQuic { client } => {
                send_uctp_data_message(
                    client,
                    &inner.participant_id,
                    connection_id,
                    self.conversation_id(),
                    Some(&self.session_id),
                    message,
                )
                .await
            }
            SessionTransport::Unsupported => Err(ClientError::NotImplemented(
                "SessionHandle::send_data_message",
            )),
        }
    }
}

/// Session-scoped envelope kinds a [`SessionHandle`] sends.
#[derive(Clone, Copy)]
enum UctpMessage {
    SessionAccept,
    SessionReject,
    SessionEnd,
    ConnectionUpdate,
    DtmfSend,
}

#[cfg(feature = "uctp")]
type UctpPayload = serde_json::Value;
#[cfg(not(feature = "uctp"))]
type UctpPayload = ();

#[cfg(feature = "uctp")]
impl UctpMessage {
    fn wire(self) -> rvoip_uctp::types::MessageType {
        use rvoip_uctp::types::MessageType;
        match self {
            Self::SessionAccept => MessageType::SessionAccept,
            Self::SessionReject => MessageType::SessionReject,
            Self::SessionEnd => MessageType::SessionEnd,
            Self::ConnectionUpdate => MessageType::ConnectionUpdate,
            Self::DtmfSend => MessageType::DtmfSend,
        }
    }
}

#[cfg(feature = "uctp")]
fn to_payload(
    value: std::result::Result<serde_json::Value, serde_json::Error>,
) -> Result<UctpPayload> {
    value.map_err(|error| ClientError::Protocol(error.to_string()))
}

#[cfg(feature = "uctp")]
fn payload_session_accept(by: String) -> Result<UctpPayload> {
    to_payload(serde_json::to_value(
        rvoip_uctp::payloads::session::SessionAccept {
            by,
            capabilities_answer: serde_json::Value::Object(Default::default()),
        },
    ))
}

#[cfg(feature = "uctp")]
fn payload_session_reject(by: String, reason_code: u16, reason: &str) -> Result<UctpPayload> {
    to_payload(serde_json::to_value(
        rvoip_uctp::payloads::session::SessionReject {
            by,
            reason_code,
            reason: reason.into(),
        },
    ))
}

#[cfg(feature = "uctp")]
fn payload_session_end(by: String) -> Result<UctpPayload> {
    to_payload(serde_json::to_value(
        rvoip_uctp::payloads::session::SessionEnd {
            by,
            reason_code: 200,
            reason: "normal-clearing".into(),
        },
    ))
}

#[cfg(feature = "uctp")]
fn payload_dtmf(digits: &str, duration_ms: u32) -> Result<UctpPayload> {
    to_payload(serde_json::to_value(
        rvoip_uctp::payloads::control::DtmfSend {
            digits: digits.into(),
            duration_ms,
            method: "rfc4733".into(),
        },
    ))
}

#[cfg(feature = "uctp")]
fn payload_connection_update(action: &str) -> Result<UctpPayload> {
    to_payload(serde_json::to_value(
        rvoip_uctp::payloads::connection::ConnectionUpdate {
            action: action.into(),
            streams: Vec::new(),
            codec_preferences: Vec::new(),
            details: serde_json::Value::Null,
        },
    ))
}

#[cfg(not(feature = "uctp"))]
fn payload_session_accept(_by: String) -> Result<UctpPayload> {
    Ok(())
}

#[cfg(not(feature = "uctp"))]
fn payload_session_reject(_by: String, _reason_code: u16, _reason: &str) -> Result<UctpPayload> {
    Ok(())
}

#[cfg(not(feature = "uctp"))]
fn payload_session_end(_by: String) -> Result<UctpPayload> {
    Ok(())
}

#[cfg(not(feature = "uctp"))]
fn payload_dtmf(_digits: &str, _duration_ms: u32) -> Result<UctpPayload> {
    Ok(())
}

#[cfg(not(feature = "uctp"))]
fn payload_connection_update(_action: &str) -> Result<UctpPayload> {
    Ok(())
}

/// The single-Identity client. Holds the chosen substrate's
/// connection plus a private inbound event channel.
pub struct Client {
    server_uri: String,
    inbound_tx: mpsc::Sender<InboundEvent>,
    inbound_rx: tokio::sync::Mutex<Option<mpsc::Receiver<InboundEvent>>>,
    state: watch::Sender<ClientState>,
    sessions: SessionRegistry,
    inner: ClientInner,
}

enum ClientInner {
    #[cfg(feature = "uctp")]
    UctpQuic {
        client: Arc<rvoip_quic::UctpQuicClient>,
        identity_id: String,
        participant_id: String,
        session_token: String,
    },
}

/// How [`Client`] authenticates a new connection.
enum ClientAuth {
    Credential(Credential),
    Resume(String),
}

impl Client {
    /// Authenticate and open a substrate connection. v1 supports
    /// `uctp+quic://host:port`; SIP/WebRTC client dispatch is future work.
    pub async fn connect(server_uri: &str, credential: Credential) -> Result<Self> {
        Self::connect_with_options(server_uri, credential, ClientOptions::default()).await
    }

    /// Authenticate and open a substrate connection with explicit client
    /// options, primarily for pinned/self-signed QUIC TLS in tests and dev.
    pub async fn connect_with_options(
        server_uri: &str,
        credential: Credential,
        options: ClientOptions,
    ) -> Result<Self> {
        Self::connect_authenticated(server_uri, ClientAuth::Credential(credential), options).await
    }

    /// Reconnect with the `session_token` from an earlier connection
    /// ([`Client::session_token`]) instead of the original credential. The
    /// client sends `auth.response { method: "session-resume" }`
    /// (CONVERSATION_PROTOCOL.md §5.2). The server must have a session
    /// token store configured; each token resumes once, and the new
    /// connection carries a fresh token. Sessions from the earlier
    /// connection are not reattached.
    pub async fn resume(
        server_uri: &str,
        session_token: &str,
        options: ClientOptions,
    ) -> Result<Self> {
        Self::connect_authenticated(
            server_uri,
            ClientAuth::Resume(session_token.to_owned()),
            options,
        )
        .await
    }

    async fn connect_authenticated(
        server_uri: &str,
        auth: ClientAuth,
        options: ClientOptions,
    ) -> Result<Self> {
        #[cfg(not(feature = "uctp"))]
        let _ = (&auth, &options);
        let scheme = server_uri.split("://").next().unwrap_or("");
        match scheme {
            "uctp+quic" => {
                #[cfg(not(feature = "uctp"))]
                {
                    return Err(ClientError::UnsupportedScheme(scheme.into()));
                }
                #[cfg(feature = "uctp")]
                {
                    let endpoint = match options.quic_endpoint.clone() {
                        Some(endpoint) => endpoint,
                        None => default_quic_endpoint()?,
                    };
                    let (server_addr, default_server_name) =
                        resolve_uctp_quic_uri(server_uri).await?;
                    let server_name = options.server_name.clone().unwrap_or(default_server_name);
                    let tls = options
                        .quic_client_config
                        .clone()
                        .unwrap_or_else(|| Arc::new(default_tls_config()));
                    let client = rvoip_quic::UctpQuicClient::connect(
                        &endpoint,
                        server_addr,
                        &server_name,
                        tls,
                    )
                    .await
                    .map_err(|e| ClientError::ConnectFailed(e.to_string()))?;
                    let mut wire_rx = client.take_inbound().ok_or_else(|| {
                        ClientError::Protocol("client inbound already taken".into())
                    })?;

                    run_auth_handshake(&client, &mut wire_rx, &auth, &options).await?;
                    let auth_session = wait_for_auth_session(&mut wire_rx)
                        .await
                        .map_err(ClientError::Protocol)?;
                    let participant_id = options
                        .participant_id
                        .clone()
                        .unwrap_or_else(|| auth_session.participant_id.clone());

                    let (tx, rx) = mpsc::channel(64);
                    let (state, _) = watch::channel(ClientState::Connected);
                    let sessions: SessionRegistry = Arc::default();
                    spawn_uctp_event_pump(
                        Arc::clone(&client),
                        wire_rx,
                        tx.clone(),
                        participant_id.clone(),
                        state.clone(),
                        Arc::clone(&sessions),
                    );
                    Ok(Self {
                        server_uri: server_uri.into(),
                        inbound_tx: tx,
                        inbound_rx: tokio::sync::Mutex::new(Some(rx)),
                        state,
                        sessions,
                        inner: ClientInner::UctpQuic {
                            client,
                            identity_id: auth_session.identity_id,
                            participant_id,
                            session_token: auth_session.session_token,
                        },
                    })
                }
            }
            "sip" | "wss" | "https" => Err(ClientError::NotImplemented(
                "rvoip-client only supports uctp+quic in this milestone",
            )),
            other => Err(ClientError::UnsupportedScheme(other.into())),
        }
    }

    pub fn server_uri(&self) -> &str {
        &self.server_uri
    }

    /// Watch the client's connection state.
    pub fn state(&self) -> watch::Receiver<ClientState> {
        self.state.subscribe()
    }

    pub fn identity_id(&self) -> &str {
        match &self.inner {
            #[cfg(feature = "uctp")]
            ClientInner::UctpQuic { identity_id, .. } => identity_id,
        }
    }

    /// The opaque `session_token` the server issued for this connection.
    /// Pass it to [`Client::resume`] to reconnect after the transport is
    /// lost. Treat it as a secret.
    pub fn session_token(&self) -> &str {
        match &self.inner {
            #[cfg(feature = "uctp")]
            ClientInner::UctpQuic { session_token, .. } => session_token,
        }
    }

    pub fn participant_id(&self) -> &str {
        match &self.inner {
            #[cfg(feature = "uctp")]
            ClientInner::UctpQuic { participant_id, .. } => participant_id,
        }
    }

    /// Outbound: place a Session against `target`. v1 supports voice
    /// over the UCTP QUIC signaling path only.
    pub async fn call(&self, target: CallTarget, medium: SessionMedium) -> Result<SessionHandle> {
        if !matches!(medium, SessionMedium::Voice) {
            return Err(ClientError::NotImplemented(
                "rvoip-client UCTP milestone supports SessionMedium::Voice only",
            ));
        }
        match &self.inner {
            #[cfg(feature = "uctp")]
            ClientInner::UctpQuic {
                client,
                participant_id,
                ..
            } => {
                let to = match target {
                    CallTarget::Identity(id) | CallTarget::Participant(id) => id,
                    CallTarget::Uri(_) => {
                        return Err(ClientError::NotImplemented(
                            "URI targets require SIP/WebRTC client dispatch",
                        ))
                    }
                };
                let session_id = SessionId::new();
                let conversation_id = ConversationId::new();
                let connection_id = ConnectionId::new();
                let payload = rvoip_uctp::payloads::session::SessionInvite {
                    from: participant_id.clone(),
                    to: vec![to],
                    medium: "voice".into(),
                    intent: "synchronous-engagement".into(),
                    capabilities_offer: serde_json::Value::Object(Default::default()),
                };
                let env = rvoip_uctp::envelope::UctpEnvelope::new(
                    rvoip_uctp::types::MessageType::SessionInvite,
                    serde_json::to_value(payload)
                        .map_err(|e| ClientError::Protocol(e.to_string()))?,
                )
                .with_cid(conversation_id.to_string())
                .with_sid(session_id.to_string());
                client
                    .send(env)
                    .await
                    .map_err(|e| ClientError::ConnectFailed(e.to_string()))?;

                // Establish a real UCTP Connection immediately after the
                // invite. The two envelopes share one ordered signaling
                // stream, so the remote coordinator observes the Session
                // before binding this wire connid to its core Connection.
                let offer = rvoip_uctp::payloads::connection::ConnectionOffer {
                    by_participant: participant_id.clone(),
                    substrate: "quic".into(),
                    capabilities: serde_json::Value::Object(Default::default()),
                    streams_offered: vec![rvoip_uctp::payloads::connection::StreamOffer {
                        id: rvoip_core_traits::ids::StreamId::new().to_string(),
                        kind: "audio".into(),
                        direction: "sendrecv".into(),
                        codec_preferences: vec!["opus".into()],
                    }],
                    substrate_setup: serde_json::Value::Null,
                };
                let offer = rvoip_uctp::envelope::UctpEnvelope::new(
                    rvoip_uctp::types::MessageType::ConnectionOffer,
                    serde_json::to_value(offer)
                        .map_err(|error| ClientError::Protocol(error.to_string()))?,
                )
                .with_cid(conversation_id.to_string())
                .with_sid(session_id.to_string())
                .with_connid(connection_id.to_string());
                client
                    .send(offer)
                    .await
                    .map_err(|error| ClientError::ConnectFailed(error.to_string()))?;
                let shared =
                    SessionShared::new(SessionState::Calling, conversation_id, Some(connection_id));
                register_session(&self.sessions, &session_id, &shared);
                Ok(SessionHandle {
                    session_id,
                    shared,
                    registry: Arc::clone(&self.sessions),
                    inner: Arc::new(RwLock::new(SessionInner {
                        transport: SessionTransport::UctpQuic {
                            client: Arc::clone(client),
                        },
                        participant_id: participant_id.clone(),
                    })),
                })
            }
        }
    }

    /// Send a plain-text Message in a Conversation and return its
    /// [`MessageId`].
    ///
    /// UCTP routes `message.send` by Connection, so the Message travels on
    /// this client's live Connection in `cid`: the one belonging to a
    /// [`SessionHandle`] that is still held and has not ended. The call does
    /// not have to be answered yet. Like [`SessionHandle::send_data_message`],
    /// this returns once the Message is handed to the transport; it does not
    /// wait for a delivery receipt. The Message has content type `text/plain`
    /// and the default `rvoip-messages` label.
    ///
    /// # Errors
    ///
    /// Nothing is sent when this returns any of the first three errors:
    ///
    /// - [`ClientError::SessionNotFound`]: this client has no live Connection
    ///   in `cid`. Its Session ended, its handle was dropped, the transport
    ///   closed, or the Session never had a Connection.
    /// - [`ClientError::Protocol`]: this client has more than one live
    ///   Connection in `cid`. The receiver treats each as a separate leg, so
    ///   the client does not choose; name one with
    ///   [`SessionHandle::send_data_message`] or [`Client::send_data_message`].
    /// - [`ClientError::Protocol`]: `body` is larger than 64 KiB.
    /// - [`ClientError::ConnectFailed`]: the transport refused the Message.
    pub async fn send_message(&self, cid: ConversationId, body: &str) -> Result<MessageId> {
        match &self.inner {
            #[cfg(feature = "uctp")]
            ClientInner::UctpQuic {
                client,
                participant_id,
                ..
            } => {
                let (session_id, connection_id) = sole_live_connection(&self.sessions, &cid)?;
                send_uctp_data_message(
                    client,
                    participant_id,
                    &connection_id,
                    &cid,
                    Some(&session_id),
                    DataMessage::reliable("rvoip-messages", "text/plain", body.to_owned()),
                )
                .await
            }
            #[cfg(not(feature = "uctp"))]
            _ => {
                let _ = (cid, body);
                Err(ClientError::NotImplemented(
                    "Client::send_message requires a data-capable substrate feature",
                ))
            }
        }
    }

    /// Send application data on a known Connection.
    pub async fn send_data_message(
        &self,
        connection_id: ConnectionId,
        conversation_id: ConversationId,
        message: DataMessage,
    ) -> Result<MessageId> {
        match &self.inner {
            #[cfg(feature = "uctp")]
            ClientInner::UctpQuic {
                client,
                participant_id,
                ..
            } => {
                send_uctp_data_message(
                    client,
                    participant_id,
                    &connection_id,
                    &conversation_id,
                    None,
                    message,
                )
                .await
            }
            #[cfg(not(feature = "uctp"))]
            _ => Err(ClientError::NotImplemented(
                "Client::send_data_message requires a data-capable substrate feature",
            )),
        }
    }

    /// Subscribe to inbound events. Consumer awaits on the returned
    /// receiver. Can only be called once per `Client`.
    pub fn incoming(&self) -> Option<mpsc::Receiver<InboundEvent>> {
        self.inbound_rx.try_lock().ok().and_then(|mut g| g.take())
    }

    /// Push an inbound event into the channel — used by the
    /// per-substrate background task that translates wire envelopes
    /// into `InboundEvent`s.
    #[doc(hidden)]
    pub async fn deliver(&self, event: InboundEvent) {
        let _ = self.inbound_tx.send(event).await;
    }

    /// Graceful close — drains the inbound channel and tears down
    /// the substrate connection. v1 stub.
    pub async fn close(self) -> Result<()> {
        drop(self.inbound_tx);
        self.state.send_replace(ClientState::Disconnected);
        end_all_sessions(&self.sessions);
        Ok(())
    }
}

#[cfg(feature = "uctp")]
fn default_quic_endpoint() -> Result<Arc<quinn::Endpoint>> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0")
        .map_err(|e| ClientError::ConnectFailed(format!("bind UDP endpoint: {e}")))?;
    let endpoint = quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        None,
        socket,
        Arc::new(quinn::TokioRuntime),
    )
    .map_err(|e| ClientError::ConnectFailed(format!("create QUIC endpoint: {e}")))?;
    Ok(Arc::new(endpoint))
}

#[cfg(feature = "uctp")]
fn default_tls_config() -> rustls::ClientConfig {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // Named explicitly: never read from, or installed as, the process default.
    rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("the ring provider supports rustls's default protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth()
}

#[cfg(feature = "uctp")]
async fn resolve_uctp_quic_uri(uri: &str) -> Result<(SocketAddr, String)> {
    let authority = uri
        .strip_prefix("uctp+quic://")
        .ok_or_else(|| ClientError::InvalidUri(uri.into()))?
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("");
    if authority.is_empty() {
        return Err(ClientError::InvalidUri("missing host".into()));
    }

    let (host, port) = parse_host_port(authority)?;
    let lookup_host = host.clone();
    let mut addrs = tokio::net::lookup_host((lookup_host.as_str(), port))
        .await
        .map_err(|e| ClientError::ConnectFailed(format!("resolve {host}:{port}: {e}")))?;
    let addr = addrs
        .next()
        .ok_or_else(|| ClientError::ConnectFailed(format!("no addresses for {host}:{port}")))?;
    Ok((addr, host))
}

#[cfg(feature = "uctp")]
fn parse_host_port(authority: &str) -> Result<(String, u16)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest
            .split_once(']')
            .ok_or_else(|| ClientError::InvalidUri(authority.into()))?;
        let port = tail
            .strip_prefix(':')
            .map(str::parse)
            .transpose()
            .map_err(|_| ClientError::InvalidUri(format!("invalid port in {authority}")))?
            .unwrap_or(4433);
        return Ok((host.into(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() => Ok((
            host.into(),
            port.parse()
                .map_err(|_| ClientError::InvalidUri(format!("invalid port in {authority}")))?,
        )),
        _ => Ok((authority.into(), 4433)),
    }
}

#[cfg(feature = "uctp")]
async fn run_auth_handshake(
    client: &Arc<rvoip_quic::UctpQuicClient>,
    wire_rx: &mut mpsc::Receiver<rvoip_uctp::envelope::UctpEnvelope>,
    auth: &ClientAuth,
    options: &ClientOptions,
) -> Result<()> {
    let (method, token) = match auth {
        ClientAuth::Credential(Credential::Bearer(token)) => ("bearer", token.clone()),
        ClientAuth::Credential(Credential::OAuth2Dpop { .. }) => {
            return Err(ClientError::NotImplemented(
                "OAuth2 DPoP client handshake is not wired yet",
            ))
        }
        ClientAuth::Resume(token) => (
            rvoip_uctp::session_token::SESSION_RESUME_METHOD,
            token.clone(),
        ),
    };
    let hello = rvoip_uctp::payloads::auth::AuthHello {
        device: rvoip_uctp::payloads::auth::Device {
            id: options
                .device_id
                .clone()
                .unwrap_or_else(|| "dev_rvoip_client".into()),
            kind: "desktop".into(),
            platform: "rvoip-client".into(),
            sdk_version: env!("CARGO_PKG_VERSION").into(),
        },
        auth_methods: vec![method.into()],
        capabilities: serde_json::Value::Object(Default::default()),
    };
    client
        .send(rvoip_uctp::envelope::UctpEnvelope::new(
            rvoip_uctp::types::MessageType::AuthHello,
            serde_json::to_value(hello).map_err(|e| ClientError::Protocol(e.to_string()))?,
        ))
        .await
        .map_err(|e| ClientError::ConnectFailed(e.to_string()))?;

    let challenge = wait_for_message(wire_rx, rvoip_uctp::types::MessageType::AuthChallenge)
        .await
        .map_err(ClientError::Protocol)?;
    let response = rvoip_uctp::payloads::auth::AuthResponse {
        method: method.into(),
        credential: token,
        actor_token: None,
    };
    client
        .send(
            rvoip_uctp::envelope::UctpEnvelope::new(
                rvoip_uctp::types::MessageType::AuthResponse,
                serde_json::to_value(response).map_err(|e| ClientError::Protocol(e.to_string()))?,
            )
            .with_in_reply_to(challenge.id),
        )
        .await
        .map_err(|e| ClientError::ConnectFailed(e.to_string()))?;
    Ok(())
}

#[cfg(feature = "uctp")]
async fn wait_for_auth_session(
    wire_rx: &mut mpsc::Receiver<rvoip_uctp::envelope::UctpEnvelope>,
) -> std::result::Result<rvoip_uctp::payloads::auth::AuthSession, String> {
    let env = wait_for_message(wire_rx, rvoip_uctp::types::MessageType::AuthSession).await?;
    env.decode_payload()
        .map_err(|e| format!("decode auth.session: {e}"))
}

#[cfg(feature = "uctp")]
async fn wait_for_message(
    wire_rx: &mut mpsc::Receiver<rvoip_uctp::envelope::UctpEnvelope>,
    msg_type: rvoip_uctp::types::MessageType,
) -> std::result::Result<rvoip_uctp::envelope::UctpEnvelope, String> {
    loop {
        let env = tokio::time::timeout(std::time::Duration::from_secs(5), wire_rx.recv())
            .await
            .map_err(|_| format!("timed out waiting for {msg_type:?}"))?
            .ok_or_else(|| format!("connection closed waiting for {msg_type:?}"))?;
        if env.msg_type == rvoip_uctp::types::MessageType::Error {
            return Err("server returned a protocol error".into());
        }
        if env.msg_type == msg_type {
            return Ok(env);
        }
    }
}

#[cfg(feature = "uctp")]
async fn send_uctp_data_message(
    client: &Arc<rvoip_quic::UctpQuicClient>,
    participant_id: &str,
    connection_id: &ConnectionId,
    conversation_id: &ConversationId,
    session_id: Option<&SessionId>,
    message: DataMessage,
) -> Result<MessageId> {
    message
        .validate()
        .map_err(|error| ClientError::Protocol(format!("invalid data message: {error}")))?;
    let message_id = message.message_id.clone();
    let payload = rvoip_uctp::payloads::message::MessageSend::from_data_message(
        &message,
        participant_id,
        serde_json::json!("all"),
    )
    .map_err(|error| ClientError::Protocol(error.to_string()))?;
    let mut envelope = rvoip_uctp::envelope::UctpEnvelope::new(
        rvoip_uctp::types::MessageType::MessageSend,
        serde_json::to_value(payload).map_err(|error| ClientError::Protocol(error.to_string()))?,
    )
    .with_cid(conversation_id.to_string())
    .with_connid(connection_id.to_string());
    if let Some(session_id) = session_id {
        envelope = envelope.with_sid(session_id.to_string());
    }
    client
        .send(envelope)
        .await
        .map_err(|error| ClientError::ConnectFailed(error.to_string()))?;
    Ok(message_id)
}

#[cfg(feature = "uctp")]
fn spawn_uctp_event_pump(
    client: Arc<rvoip_quic::UctpQuicClient>,
    mut wire_rx: mpsc::Receiver<rvoip_uctp::envelope::UctpEnvelope>,
    inbound_tx: mpsc::Sender<InboundEvent>,
    participant_id: String,
    state: watch::Sender<ClientState>,
    sessions: SessionRegistry,
) {
    tokio::spawn(async move {
        while let Some(env) = wire_rx.recv().await {
            let session = env
                .sid
                .as_deref()
                .and_then(|sid| sessions.lock().ok()?.get(sid).cloned());
            match env.msg_type {
                rvoip_uctp::types::MessageType::SessionAccept
                | rvoip_uctp::types::MessageType::SessionStarted => {
                    if let Some(session) = session {
                        session.mark_answered();
                    }
                }
                rvoip_uctp::types::MessageType::SessionReject
                | rvoip_uctp::types::MessageType::SessionCancel => {
                    if let (Some(session), Some(sid)) = (session, env.sid.as_deref()) {
                        session.mark_ended();
                        unregister_session(&sessions, sid, &session);
                    }
                }
                rvoip_uctp::types::MessageType::ConnectionUpdate => {
                    let Some(session) = session else { continue };
                    let Ok(update) =
                        env.decode_payload::<rvoip_uctp::payloads::connection::ConnectionUpdate>()
                    else {
                        continue;
                    };
                    match update.action.as_str() {
                        "hold" => session.held_remote.store(true, Ordering::Release),
                        "resume" => session.held_remote.store(false, Ordering::Release),
                        _ => continue,
                    }
                    session.refresh();
                }
                rvoip_uctp::types::MessageType::SessionInvite => {
                    let session_id = env
                        .sid
                        .clone()
                        .map(SessionId::from_string)
                        .unwrap_or_else(SessionId::new);
                    let conversation_id = env
                        .cid
                        .clone()
                        .map(ConversationId::from_string)
                        .unwrap_or_else(ConversationId::new);
                    let shared = SessionShared::new(
                        SessionState::Ringing,
                        conversation_id,
                        env.connid.clone().map(ConnectionId::from_string),
                    );
                    register_session(&sessions, &session_id, &shared);
                    let handle = SessionHandle {
                        session_id,
                        shared,
                        registry: Arc::clone(&sessions),
                        inner: Arc::new(RwLock::new(SessionInner {
                            transport: SessionTransport::UctpQuic {
                                client: Arc::clone(&client),
                            },
                            participant_id: participant_id.clone(),
                        })),
                    };
                    let _ = inbound_tx.send(InboundEvent::IncomingSession(handle)).await;
                }
                rvoip_uctp::types::MessageType::SessionEnd
                | rvoip_uctp::types::MessageType::SessionEnded => {
                    if let (Some(session), Some(sid)) = (session, env.sid.as_deref()) {
                        session.mark_ended();
                        unregister_session(&sessions, sid, &session);
                    }
                    let _ = inbound_tx
                        .send(InboundEvent::Disconnected {
                            reason: "session ended".into(),
                        })
                        .await;
                }
                rvoip_uctp::types::MessageType::MessageSend => {
                    let Ok(payload) =
                        env.decode_payload::<rvoip_uctp::payloads::message::MessageSend>()
                    else {
                        continue;
                    };
                    let Ok(message) = payload.to_data_message() else {
                        continue;
                    };
                    let Some(connection_id) = env.connid.map(ConnectionId::from_string) else {
                        continue;
                    };
                    let _ = inbound_tx
                        .send(InboundEvent::DataMessage {
                            connection_id,
                            message,
                        })
                        .await;
                }
                _ => {}
            }
        }
        state.send_replace(ClientState::Disconnected);
        end_all_sessions(&sessions);
        let _ = inbound_tx
            .send(InboundEvent::Disconnected {
                reason: "transport closed".into(),
            })
            .await;
    });
}

#[cfg_attr(not(feature = "uctp"), allow(dead_code))]
/// Track `shared` under `sid`. A live Session already registered under the
/// same `sid` is superseded: it is marked ended so its handle stops acting.
fn register_session(sessions: &SessionRegistry, sid: &SessionId, shared: &Arc<SessionShared>) {
    let superseded = match sessions.lock() {
        Ok(mut map) => map.insert(sid.to_string(), Arc::clone(shared)),
        Err(_) => return,
    };
    if let Some(previous) = superseded {
        if !Arc::ptr_eq(&previous, shared) {
            previous.mark_ended();
        }
    }
}

/// Stop tracking `sid`, but only if it still maps to `shared`: a Session
/// that superseded it under the same `sid` stays registered.
fn unregister_session(sessions: &SessionRegistry, sid: &str, shared: &Arc<SessionShared>) {
    if let Ok(mut map) = sessions.lock() {
        if map
            .get(sid)
            .is_some_and(|current| Arc::ptr_eq(current, shared))
        {
            map.remove(sid);
        }
    }
}

/// The one live Connection this client has in `conversation_id`, with the
/// Session it belongs to. Sessions without a Connection do not count.
#[cfg(feature = "uctp")]
fn sole_live_connection(
    sessions: &SessionRegistry,
    conversation_id: &ConversationId,
) -> Result<(SessionId, ConnectionId)> {
    let sessions = sessions
        .lock()
        .map_err(|_| ClientError::Protocol("session registry is unavailable".into()))?;
    let mut live = sessions.iter().filter_map(|(sid, shared)| {
        if shared.conversation_id != *conversation_id || shared.is_ended() {
            return None;
        }
        Some((sid, shared.connection_id.as_ref()?))
    });
    let (sid, connection_id) = live.next().ok_or(ClientError::SessionNotFound)?;
    if live.next().is_some() {
        return Err(ClientError::Protocol(
            "the Conversation has several live Connections; send on one of them".into(),
        ));
    }
    Ok((SessionId::from_string(sid.clone()), connection_id.clone()))
}

fn end_all_sessions(sessions: &SessionRegistry) {
    let drained: Vec<_> = match sessions.lock() {
        Ok(mut map) => map.drain().map(|(_, shared)| shared).collect(),
        Err(_) => return,
    };
    for shared in drained {
        shared.mark_ended();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    #[cfg(feature = "uctp")]
    const ALPN_UCTP: &[u8] = b"uctp/1";

    #[cfg(feature = "uctp")]
    fn install_crypto_provider() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }

    #[cfg(feature = "uctp")]
    fn server_endpoint(
        addr: SocketAddr,
    ) -> (
        Arc<quinn::Endpoint>,
        rustls::pki_types::CertificateDer<'static>,
    ) {
        let (cert_der, key_der) =
            rvoip_uctp::substrate::self_signed_for_dev(&["localhost".into()]).expect("self_signed");
        let mut tls = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der.clone()], key_der)
            .expect("server tls");
        tls.alpn_protocols = vec![ALPN_UCTP.to_vec()];

        let endpoint = rvoip_uctp::substrate::make_server_endpoint(
            addr,
            Arc::new(tls),
            quinn::TransportConfig::default(),
        )
        .expect("endpoint");
        (Arc::new(endpoint), cert_der)
    }

    #[cfg(feature = "uctp")]
    fn client_endpoint() -> Arc<quinn::Endpoint> {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
        Arc::new(
            quinn::Endpoint::new(
                quinn::EndpointConfig::default(),
                None,
                socket,
                Arc::new(quinn::TokioRuntime),
            )
            .expect("client endpoint"),
        )
    }

    #[cfg(feature = "uctp")]
    async fn loopback_client() -> (Client, mpsc::Receiver<rvoip_quic::AdapterEvent>) {
        use rvoip_quic::ConnectionAdapter;

        install_crypto_provider();
        let (server_ep, cert_der) = server_endpoint("127.0.0.1:0".parse().unwrap());
        let server_addr = server_ep.local_addr().expect("local_addr");

        let mut routes =
            rvoip_uctp::substrate::dispatch_by_alpn(Arc::clone(&server_ep), &[ALPN_UCTP])
                .expect("dispatcher");
        let accept_rx = routes.take(ALPN_UCTP).expect("uctp/1 channel");

        let cfg =
            rvoip_quic::UctpQuicConfig::new(server_ep, accept_rx, rvoip_auth_core::bearer_stub());
        let adapter = rvoip_quic::UctpQuicAdapter::new(cfg)
            .await
            .expect("adapter");
        let events = adapter.subscribe_events();

        let client_cfg =
            rvoip_uctp::substrate::dev_client_config_trusting(&cert_der).expect("client cfg");
        let client = Client::connect_with_options(
            &format!("uctp+quic://{server_addr}"),
            Credential::Bearer("test-token".into()),
            ClientOptions {
                quic_endpoint: Some(client_endpoint()),
                quic_client_config: Some(Arc::new(client_cfg)),
                server_name: Some("localhost".into()),
                ..ClientOptions::default()
            },
        )
        .await
        .expect("connect");
        (client, events)
    }

    #[cfg(feature = "uctp")]
    async fn loopback_orchestrator_client() -> (Client, Arc<rvoip_core::Orchestrator>) {
        install_crypto_provider();
        let (server_ep, cert_der) = server_endpoint("127.0.0.1:0".parse().unwrap());
        let server_addr = server_ep.local_addr().expect("local_addr");
        let mut routes =
            rvoip_uctp::substrate::dispatch_by_alpn(Arc::clone(&server_ep), &[ALPN_UCTP])
                .expect("dispatcher");
        let accept_rx = routes.take(ALPN_UCTP).expect("uctp/1 channel");
        let adapter = rvoip_quic::UctpQuicAdapter::new(rvoip_quic::UctpQuicConfig::new(
            server_ep,
            accept_rx,
            rvoip_auth_core::bearer_stub(),
        ))
        .await
        .expect("adapter");
        let orchestrator = rvoip_core::Orchestrator::new(rvoip_core::Config::default());
        orchestrator.register(adapter).expect("register adapter");

        let client_cfg =
            rvoip_uctp::substrate::dev_client_config_trusting(&cert_der).expect("client cfg");
        let client = Client::connect_with_options(
            &format!("uctp+quic://{server_addr}"),
            Credential::Bearer("test-token".into()),
            ClientOptions {
                quic_endpoint: Some(client_endpoint()),
                quic_client_config: Some(Arc::new(client_cfg)),
                server_name: Some("localhost".into()),
                ..ClientOptions::default()
            },
        )
        .await
        .expect("connect");
        (client, orchestrator)
    }

    #[tokio::test]
    async fn connect_unknown_scheme_errors() {
        let result = Client::connect("ftp://example.com", Credential::Bearer("test".into())).await;
        assert!(matches!(result, Err(ClientError::UnsupportedScheme(_))));
    }

    #[cfg(feature = "uctp")]
    #[tokio::test]
    async fn incoming_can_be_taken_once_after_real_connect() {
        let (client, _events) = loopback_client().await;
        assert!(client.incoming().is_some());
        assert!(client.incoming().is_none(), "second take should be None");
    }

    #[cfg(feature = "uctp")]
    #[tokio::test]
    async fn deliver_routes_to_incoming() {
        let (client, _events) = loopback_client().await;
        let mut rx = client.incoming().unwrap();
        client
            .deliver(InboundEvent::Disconnected {
                reason: "test".into(),
            })
            .await;
        let event = rx.recv().await.expect("event");
        assert!(matches!(event, InboundEvent::Disconnected { .. }));
    }

    #[cfg(feature = "uctp")]
    #[tokio::test]
    async fn uctp_quic_call_and_end_send_wire_events() {
        let (client, mut events) = loopback_client().await;
        let session = client
            .call(
                CallTarget::Participant("part_bob".into()),
                SessionMedium::Voice,
            )
            .await
            .expect("call");

        use rvoip_quic::AdapterEvent;
        let inbound = loop {
            let event = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
                .await
                .expect("event timeout")
                .expect("event channel closed");
            if let AdapterEvent::InboundConnection { connection } = event {
                break connection;
            }
        };
        let canonical_session_id = inbound.session_id.to_string();
        let wire_session_id = session.session_id().to_string();
        assert_ne!(canonical_session_id, wire_session_id);
        assert!(canonical_session_id.ends_with(&format!(":{wire_session_id}")));

        session.end().await.expect("end");
    }

    #[cfg(feature = "uctp")]
    #[tokio::test]
    async fn data_message_api_preserves_binary_payload_and_rejects_unsupported_reliability() {
        let (client, mut events) = loopback_client().await;
        let session = client
            .call(
                CallTarget::Participant("part_bob".into()),
                SessionMedium::Voice,
            )
            .await
            .expect("call");
        let wire_connection_id = session
            .connection_id()
            .expect("outbound UCTP call has a wire connid")
            .clone();
        let core_connection_id = loop {
            let event = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
                .await
                .expect("event timeout")
                .expect("event channel closed");
            if let rvoip_quic::AdapterEvent::InboundConnection { connection } = event {
                break connection.id;
            }
        };
        assert_ne!(core_connection_id, wire_connection_id);

        let message = DataMessage::reliable(
            "bridgefu.context.v1",
            "application/octet-stream",
            vec![0, 0xff, 7, 42],
        );
        let message_id = message.message_id.clone();
        assert_eq!(
            session
                .send_data_message(message.clone())
                .await
                .expect("send data message"),
            message_id
        );

        let received = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let event = events.recv().await.expect("adapter event channel closed");
                if let rvoip_quic::AdapterEvent::DataMessage {
                    connection_id: received_connection,
                    message: received_message,
                } = event
                {
                    if received_connection == core_connection_id {
                        return received_message;
                    }
                }
            }
        })
        .await
        .expect("data-message adapter event timeout");
        assert_eq!(received, message);

        let mut unsupported = DataMessage::reliable("chat", "text/plain", "hello");
        unsupported.reliability = rvoip_core_traits::DataReliability::ReliableUnordered;
        assert!(matches!(
            session.send_data_message(unsupported).await,
            Err(ClientError::Protocol(_))
        ));
    }

    #[cfg(feature = "uctp")]
    #[tokio::test]
    async fn session_data_message_roundtrips_through_authenticated_orchestrator_route() {
        let (client, orchestrator) = loopback_orchestrator_client().await;
        let expected_subject = client.identity_id().to_string();
        let mut events = orchestrator.subscribe_events();
        let session = client
            .call(
                CallTarget::Participant("part_bob".into()),
                SessionMedium::Voice,
            )
            .await
            .expect("call");
        let wire_connection_id = session
            .connection_id()
            .expect("outbound UCTP call has a wire connid")
            .clone();

        let core_connection_id = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(rvoip_core::Event::ConnectionInbound { connection_id, .. }) =
                    events.recv().await
                {
                    break connection_id;
                }
            }
        })
        .await
        .expect("inbound core Connection timeout");
        assert_ne!(core_connection_id, wire_connection_id);

        let message = DataMessage::reliable(
            "bridgefu.context.v1",
            "application/octet-stream",
            vec![0, 0xff, 7, 42],
        );
        session
            .send_data_message(message.clone())
            .await
            .expect("session data message");

        let received = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(rvoip_core::Event::DataMessageReceived {
                    connection_id,
                    message,
                    ..
                }) = events.recv().await
                {
                    if connection_id == core_connection_id {
                        break message;
                    }
                }
            }
        })
        .await
        .expect("orchestrator DataMessage timeout");
        assert_eq!(received, message);
        assert_eq!(
            orchestrator
                .connection_principal(&core_connection_id)
                .expect("retained route principal")
                .subject,
            expected_subject
        );
    }
}
