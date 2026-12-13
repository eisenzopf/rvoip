//! Unified API for DialogManager
//!
//! This module provides a unified, high-level API that replaces the separate
//! DialogClient and DialogServer APIs with a single, comprehensive interface.
//! The behavior is determined by the DialogManagerConfig provided during construction.
//!
//! ## Overview
//!
//! The unified API eliminates the artificial client/server split while maintaining
//! all functionality from both previous APIs. The UnifiedDialogApi provides:
//!
//! - **All Client Operations**: `make_call`, outgoing dialog creation, authentication
//! - **All Server Operations**: `handle_invite`, auto-responses, incoming call handling
//! - **All Shared Operations**: Dialog management, response building, SIP method helpers
//! - **Session Coordination**: Integration with session-core for media management
//! - **Statistics & Monitoring**: Comprehensive metrics and dialog state tracking
//!
//! ## Architecture
//!
//! ```text
//! UnifiedDialogApi
//!        │
//!        ├── Configuration-based behavior
//!        │   ├── Client mode: make_call, create_dialog, auth
//!        │   ├── Server mode: handle_invite, auto-options, domain
//!        │   └── Hybrid mode: all operations available
//!        │
//!        ├── Shared operations (all modes)
//!        │   ├── Dialog management
//!        │   ├── Response building
//!        │   ├── SIP method helpers (BYE, REFER, etc.)
//!        │   └── Session coordination
//!        │
//!        └── Convenience handles
//!            ├── DialogHandle (dialog operations)
//!            └── CallHandle (call-specific operations)
//! ```
//!
//! ## Examples
//!
//! ### Client Mode Usage
//!
//! ```rust,no_run
//! use rvoip_sip_dialog::api::unified::UnifiedDialogApi;
//! use rvoip_sip_dialog::config::DialogManagerConfig;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let config = DialogManagerConfig::client("127.0.0.1:0".parse()?)
//!     .with_from_uri("sip:alice@example.com")
//!     .with_auth("alice", "secret123")
//!     .build();
//!
//! # let transaction_manager = std::sync::Arc::new(unimplemented!());
//! let api = UnifiedDialogApi::new(transaction_manager, config).await?;
//! api.start().await?;
//!
//! // Make outgoing calls
//! let call = api.make_call(
//!     "sip:alice@example.com",
//!     "sip:bob@example.com",
//!     Some("SDP offer".to_string())
//! ).await?;
//!
//! // Use call operations
//! call.hold(Some("SDP with hold".to_string())).await?;
//! call.transfer("sip:voicemail@example.com".to_string()).await?;
//! call.hangup().await?;
//! # Ok(())
//! # }
//! ```
//!
//! ### Server Mode Usage
//!
//! ```rust,no_run
//! use rvoip_sip_dialog::api::unified::UnifiedDialogApi;
//! use rvoip_sip_dialog::config::DialogManagerConfig;
//! use rvoip_sip_dialog::events::SessionCoordinationEvent;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let config = DialogManagerConfig::server("0.0.0.0:5060".parse()?)
//!     .with_domain("sip.company.com")
//!     .with_auto_options()
//!     .build();
//!
//! # let transaction_manager = std::sync::Arc::new(unimplemented!());
//! let api = UnifiedDialogApi::new(transaction_manager, config).await?;
//!
//! // Session coordination events now flow via GlobalEventCoordinator;
//! // the channel below is illustrative only.
//! let (_session_tx, mut session_rx) =
//!     tokio::sync::mpsc::channel::<SessionCoordinationEvent>(100);
//! api.start().await?;
//!
//! // Handle incoming calls
//! tokio::spawn(async move {
//!     while let Some(event) = session_rx.recv().await {
//!         match event {
//!             SessionCoordinationEvent::IncomingCall { dialog_id, request, .. } => {
//!                 // Handle the incoming call
//!                 # let source_addr = "127.0.0.1:5060".parse().unwrap();
//!                 if let Ok(call) = api.handle_invite(request, source_addr).await {
//!                     call.answer(Some("SDP answer".to_string())).await.ok();
//!                 }
//!             },
//!             _ => {}
//!         }
//!     }
//! });
//! # Ok(())
//! # }
//! ```
//!
//! ### Hybrid Mode Usage
//!
//! ```rust,no_run
//! use rvoip_sip_dialog::api::unified::UnifiedDialogApi;
//! use rvoip_sip_dialog::config::DialogManagerConfig;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let config = DialogManagerConfig::hybrid("192.168.1.100:5060".parse()?)
//!     .with_from_uri("sip:pbx@company.com")
//!     .with_domain("company.com")
//!     .with_auth("pbx", "pbx_password")
//!     .with_auto_options()
//!     .build();
//!
//! # let transaction_manager = std::sync::Arc::new(unimplemented!());
//! let api = UnifiedDialogApi::new(transaction_manager, config).await?;
//! api.start().await?;
//!
//! // Can both make outgoing calls AND handle incoming calls
//! let outgoing_call = api.make_call(
//!     "sip:pbx@company.com",
//!     "sip:external@provider.com",
//!     None
//! ).await?;
//!
//! // Also handles incoming calls via session coordination
//! # Ok(())
//! # }
//! ```

use std::sync::Arc;
use std::{fmt, net::SocketAddr};
use tokio::sync::mpsc;
use tracing::{debug, error, info};

use crate::transaction::{TransactionEvent, TransactionKey, TransactionManager};
use rvoip_sip_core::{Method, Request, Response, StatusCode};

use super::{
    common::{CallHandle, DialogHandle},
    ApiError, ApiResult, DialogStats, RegisterDispatchError, RegisterDispatchKind,
    RequestDispatchError, RequestDispatchKind,
};
use crate::config::DialogManagerConfig;
use crate::diagnostics::safe_log::method_class;
use crate::dialog::{Dialog, DialogId, DialogState};
use crate::manager::unified::UnifiedDialogManager;
pub use crate::manager::unified::{
    InitialInviteDispatch, InitialInviteDispatchCompletion, InitialInviteDispatchError,
    InitialInviteOwner, InitialInviteWireOutcome, InstalledInitialInvite, PlannedInitialInvite,
};
pub use crate::transaction::server::FinalResponseCompletionDisposition;

/// A failed exact final-response operation together with the transaction
/// layer's authoritative wire disposition.
#[derive(Debug)]
pub struct ExactResponseSendError {
    pub source: ApiError,
    pub disposition: FinalResponseCompletionDisposition,
}

impl fmt::Display for ExactResponseSendError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "exact SIP response failed ({:?}): {}",
            self.disposition, self.source
        )
    }
}

impl std::error::Error for ExactResponseSendError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Unified Dialog API
///
/// Provides a comprehensive, high-level interface for SIP dialog management
/// that combines all functionality from the previous DialogClient and DialogServer
/// APIs into a single, configuration-driven interface.
///
/// ## Key Features
///
/// - **Mode-based behavior**: Client, Server, or Hybrid operation based on configuration
/// - **Complete SIP support**: All SIP methods and dialog operations
/// - **Session integration**: Built-in coordination with session-core
/// - **Convenience handles**: DialogHandle and CallHandle for easy operation
/// - **Comprehensive monitoring**: Statistics, events, and state tracking
/// - **Thread safety**: Safe to share across async tasks using Arc
///
/// ## Capabilities by Mode
///
/// ### Client Mode
/// - Make outgoing calls (`make_call`)
/// - Create outgoing dialogs (`create_dialog`)
/// - Handle authentication challenges
/// - Send in-dialog requests
/// - Build and send responses (when needed)
///
/// ### Server Mode
/// - Handle incoming calls (`handle_invite`)
/// - Auto-respond to OPTIONS/REGISTER (if configured)
/// - Build and send responses
/// - Send in-dialog requests
/// - Domain-based routing
///
/// ### Hybrid Mode
/// - All client capabilities
/// - All server capabilities
/// - Full bidirectional SIP support
/// - Complete PBX/gateway functionality
#[derive(Clone)]
pub struct UnifiedDialogApi {
    /// Underlying unified dialog manager
    manager: Arc<UnifiedDialogManager>,

    /// Configuration for this API instance
    config: DialogManagerConfig,
}

impl fmt::Debug for UnifiedDialogApi {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mode = match &self.config {
            DialogManagerConfig::Client(_) => "client",
            DialogManagerConfig::Server(_) => "server",
            DialogManagerConfig::Hybrid(_) => "hybrid",
        };
        formatter
            .debug_struct("UnifiedDialogApi")
            .field("manager", &self.manager)
            .field("mode", &mode)
            .finish_non_exhaustive()
    }
}

/// Options for constructing a non-dialog REGISTER request.
///
/// SIP_API_DESIGN_2 Phase B added `Default`, `extra_headers`, and
/// `refresh` to support the unified builder dispatch on top.
#[derive(Default, Clone)]
pub struct RegisterRequestOptions {
    pub registrar_uri: String,
    pub aor_uri: String,
    pub contact_uri: String,
    pub expires: u32,
    pub authorization: Option<String>,
    pub proxy_authorization: Option<String>,
    pub call_id: Option<String>,
    pub cseq: Option<u32>,
    pub outbound_contact: Option<rvoip_sip_core::types::outbound::OutboundContactParams>,
    pub outbound_proxy_uri: Option<rvoip_sip_core::types::uri::Uri>,
    /// SIP_API_DESIGN_2 Phase B: application-staged headers appended
    /// after the stack stamps Call-ID / CSeq / Via / Max-Forwards.
    pub extra_headers: Vec<rvoip_sip_core::types::TypedHeader>,
    /// SIP_API_DESIGN_2 Phase B: `false` for initial REGISTER, `true`
    /// for an in-dialog refresh. The state machine routes accordingly.
    pub refresh: bool,
}

// ─────────────────────────────────────────────────────────────────────────
// SIP_API_DESIGN_2 Phase B — additive option structs and `*_with_options`
// methods on `UnifiedDialogApi`. Each struct derives `Default` so builders
// can compose with `..Default::default()`. `extra_headers` rides through
// to the request-builder template path
// (`transaction/dialog/request_builder_from_dialog_template`) which
// appends them *after* the stack-managed headers are stamped.
// Their custom `Debug` implementations expose only operational flags, counts,
// durations, and sequence values; retained URI, authorization, header, SDP,
// and body values are never formatted.
// ─────────────────────────────────────────────────────────────────────────

use bytes::Bytes;
use rvoip_sip_core::types::{uri::Uri, HeaderName, TypedHeader};
use std::time::Duration;

/// REFER options (RFC 3515 + 3891 Replaces + 4538 Target-Dialog).
#[derive(Default, Clone)]
pub struct ReferRequestOptions {
    pub refer_to: String,
    pub replaces: Option<String>,
    pub referred_by: Option<String>,
    pub target_dialog: Option<String>,
    pub extra_headers: Vec<TypedHeader>,
}

/// NOTIFY options (RFC 6665).
#[derive(Default, Clone)]
pub struct NotifyRequestOptions {
    pub event: String,
    pub subscription_state: String,
    pub content_type: Option<String>,
    pub body: Option<Bytes>,
    /// Multi-subscription dialogs (RFC 6665 §4.5.2). `None` selects
    /// the single-subscription default.
    pub subscription_id: Option<String>,
    pub extra_headers: Vec<TypedHeader>,
}

/// INFO options (RFC 6086).
#[derive(Default, Clone)]
pub struct InfoRequestOptions {
    pub content_type: String,
    pub body: Bytes,
    pub extra_headers: Vec<TypedHeader>,
}

/// BYE options (RFC 3326 `Reason`).
#[derive(Default, Clone)]
pub struct ByeRequestOptions {
    pub reason: Option<String>,
    pub extra_headers: Vec<TypedHeader>,
}

/// CANCEL options (RFC 3326 `Reason`).
#[derive(Default, Clone)]
pub struct CancelRequestOptions {
    pub reason: Option<String>,
    pub extra_headers: Vec<TypedHeader>,
}

/// UPDATE options (RFC 3311).
#[derive(Default, Clone)]
pub struct UpdateRequestOptions {
    pub sdp: Option<String>,
    pub session_timer_refresh: bool,
    pub extra_headers: Vec<TypedHeader>,
}

/// re-INVITE options.
#[derive(Default, Clone)]
pub struct ReInviteRequestOptions {
    pub sdp: Option<String>,
    pub session_timer_refresh: bool,
    pub precomputed_authorization: Option<String>,
    pub extra_headers: Vec<TypedHeader>,
}

/// Fill only the RFC 4028 headers absent from one immutable refresh snapshot.
/// Application/session-core negotiated values are authoritative; this helper
/// never creates duplicate Session-Expires or Min-SE fields and augments an
/// existing Supported header in place.
fn ensure_session_timer_refresh_headers(extras: &mut Vec<TypedHeader>) {
    use rvoip_sip_core::types::min_se::MinSE;
    use rvoip_sip_core::types::session_expires::SessionExpires;
    use rvoip_sip_core::types::supported::Supported;

    if !extras
        .iter()
        .any(|header| matches!(header, TypedHeader::SessionExpires(_)))
    {
        extras.push(TypedHeader::SessionExpires(SessionExpires::new(1800, None)));
    }
    if !extras
        .iter()
        .any(|header| matches!(header, TypedHeader::MinSE(_)))
    {
        extras.push(TypedHeader::MinSE(MinSE::new(90)));
    }
    if let Some(TypedHeader::Supported(supported)) = extras
        .iter_mut()
        .find(|header| matches!(header, TypedHeader::Supported(_)))
    {
        if !supported.supports("timer") {
            supported.option_tags.push("timer".to_string());
        }
    } else {
        extras.push(TypedHeader::Supported(Supported::new(vec![
            "timer".to_string()
        ])));
    }
}

/// Initial out-of-dialog INVITE options (SIP_API_DESIGN_2 Phase B).
///
/// Completes the structured-options family for the one request the flat
/// `make_call*` API never covered. Carries the fields the `InviteBuilder`
/// constructs *specially* — the `From` display name and the single
/// `Contact` — as typed values instead of smuggling them through
/// `extra_headers` (a second `From`/`Contact` would be malformed). Everything
/// the builder simply appends (PAI, Subject, Privacy, X-*) still rides
/// `extra_headers`, the designed application-header channel. Via, Route,
/// Record-Route, Contact and other stack-owned structural fields are rejected.
#[derive(Default, Clone)]
pub struct InviteRequestOptions {
    pub from_uri: String,
    pub to_uri: String,
    pub sdp: Option<String>,
    /// Pre-set Call-ID (session-core pre-registers the session↔dialog map).
    pub call_id: Option<String>,
    /// `From:` display name. `None` sends no display name (`From: <uri>`).
    pub from_display: Option<String>,
    /// `Contact:` URI override (else the socket-derived default).
    pub contact_uri: Option<String>,
    /// Pre-computed `Authorization:` value — rides the initial INVITE to
    /// bypass a 401-driven digest round-trip.
    pub precomputed_authorization: Option<String>,
    /// First-hop outbound proxy. This is deliberately structural rather than
    /// an application `Route` header so it remains first in front of any
    /// registration Service-Route and can be replayed on authenticated sends.
    pub outbound_proxy_uri: Option<Uri>,
    /// Advertise RFC 3262 support for this call even when the manager-wide
    /// policy is `NotSupported`.
    pub supported_100rel: bool,
    /// Pre-validated exact stream routes for an RFC 5626 registered flow.
    ///
    /// This is an internal application-facade handoff. Each route must carry
    /// a concrete stream transport and process-local flow identity; ordinary
    /// callers should leave it empty and use normal RFC 3263 resolution.
    #[doc(hidden)]
    pub registered_flow_routes: Vec<rvoip_sip_transport::TransportRoute>,
    /// Headers appended after the stack stamps Call-ID/CSeq/Via/Max-Forwards.
    pub extra_headers: Vec<TypedHeader>,
}

/// Structural inputs for an authenticated retry of an initial INVITE.
///
/// Authorization headers are a vector because a request may need to retain a
/// proxy credential after a 407 and add an origin credential after a later
/// 401. Only `Authorization` and `Proxy-Authorization` are accepted here.
#[derive(Default, Clone)]
pub struct InviteAuthRetryOptions {
    pub sdp: Option<String>,
    pub authorization_headers: Vec<TypedHeader>,
    pub extra_headers: Vec<TypedHeader>,
    pub from_display: Option<String>,
    pub contact_uri: Option<String>,
    pub outbound_proxy_uri: Option<Uri>,
    pub supported_100rel: bool,
    /// Exact registered-flow routes retained across 401/407 and 422 retries.
    #[doc(hidden)]
    pub registered_flow_routes: Vec<rvoip_sip_transport::TransportRoute>,
}

fn is_stack_owned_initial_invite_header(header: &TypedHeader) -> bool {
    [
        HeaderName::Via,
        HeaderName::Route,
        HeaderName::RecordRoute,
        HeaderName::Contact,
        HeaderName::From,
        HeaderName::To,
        HeaderName::CallId,
        HeaderName::CSeq,
        HeaderName::MaxForwards,
        HeaderName::ContentLength,
        HeaderName::ContentType,
        HeaderName::SessionExpires,
        HeaderName::MinSE,
    ]
    .iter()
    .any(|name| header.name().wire_eq(name))
}

/// Validate every caller-controlled initial-INVITE value without allocating a
/// dialog, session, transaction, media stream, or performing DNS.
///
/// A synthetic request is intentionally built through the same `InviteBuilder`
/// and final wire validator used by dispatch. Public callers cannot inject
/// stack-owned Via/Route/Record-Route/Contact fields (including semantic
/// `TypedHeader::Other` aliases); Contact must use `contact_uri` so it cannot
/// be silently reduced from a richer header representation.
pub fn validate_initial_invite_options(opts: &InviteRequestOptions) -> ApiResult<()> {
    use crate::transaction::client::builders::InviteBuilder;

    if opts.registered_flow_routes.len() > 16
        || opts.registered_flow_routes.iter().any(|route| {
            route.destination.port() == 0
                || route.flow_id.is_none()
                || !matches!(
                    route.transport_type,
                    Some(
                        rvoip_sip_transport::transport::TransportType::Tcp
                            | rvoip_sip_transport::transport::TransportType::Tls
                            | rvoip_sip_transport::transport::TransportType::Ws
                            | rvoip_sip_transport::transport::TransportType::Wss
                    )
                )
        })
    {
        return Err(ApiError::protocol(
            "initial INVITE registered-flow routes are invalid",
        ));
    }

    if opts
        .extra_headers
        .iter()
        .any(is_stack_owned_initial_invite_header)
    {
        return Err(ApiError::protocol(
            "initial INVITE application headers contain a stack-owned field",
        ));
    }

    let from_uri = opts
        .from_uri
        .parse::<Uri>()
        .map_err(|_| ApiError::protocol("initial INVITE has an invalid From URI"))?;
    let to_uri = opts
        .to_uri
        .parse::<Uri>()
        .map_err(|_| ApiError::protocol("initial INVITE has an invalid target URI"))?;
    if let Some(contact) = opts.contact_uri.as_deref() {
        contact
            .parse::<Uri>()
            .map_err(|_| ApiError::protocol("initial INVITE has an invalid Contact URI"))?;
    }

    let mut builder = InviteBuilder::new()
        .from_detailed(
            opts.from_display.as_deref(),
            from_uri.to_string(),
            Some("preflight"),
        )
        .to_detailed(None, to_uri.to_string(), None)
        .call_id(opts.call_id.as_deref().unwrap_or("preflight@invalid"))
        .cseq(1)
        .request_uri(to_uri.to_string())
        .local_address("127.0.0.1:5060".parse().expect("static socket address"));
    if let Some(proxy) = opts.outbound_proxy_uri.clone() {
        builder = builder.add_route(proxy);
    }
    if let Some(contact) = opts.contact_uri.clone() {
        builder = builder.contact(contact);
    }
    if let Some(sdp) = opts.sdp.clone() {
        builder = builder.with_sdp(sdp);
    }
    if let Some(authorization) = opts.precomputed_authorization.clone() {
        let header = rvoip_sip_core::validation::validated_authorization_header(
            HeaderName::Authorization,
            authorization,
        )
        .map_err(|_| ApiError::protocol("initial INVITE Authorization is invalid"))?;
        builder = builder.header(header);
    }
    for header in opts.extra_headers.iter().cloned() {
        builder = builder.header(header);
    }
    let request = builder
        .build()
        .map_err(|_| ApiError::protocol("initial INVITE options cannot form a request"))?;
    rvoip_sip_core::validation::validate_wire_request(&request)
        .map_err(|_| ApiError::protocol("initial INVITE failed wire-safety validation"))
}

/// SUBSCRIBE options (RFC 6665).
#[derive(Default, Clone)]
pub struct SubscribeRequestOptions {
    pub event: String,
    pub expires: u32,
    pub accept: Option<String>,
    pub from_uri: Option<String>,
    pub contact_uri: Option<String>,
    pub authorization: Option<String>,
    pub cseq: Option<u32>,
    pub call_id: Option<String>,
    pub from_tag: Option<String>,
    /// `false` = initial out-of-dialog SUBSCRIBE; `true` = in-dialog
    /// refresh.
    pub refresh: bool,
    pub extra_headers: Vec<TypedHeader>,
}

/// out-of-dialog MESSAGE options (RFC 3428).
#[derive(Default, Clone)]
pub struct MessageRequestOptions {
    pub from_uri: String,
    pub to_uri: String,
    pub content_type: String,
    pub body: Bytes,
    pub authorization: Option<String>,
    pub cseq: Option<u32>,
    pub call_id: Option<String>,
    pub from_tag: Option<String>,
    pub extra_headers: Vec<TypedHeader>,
}

/// out-of-dialog OPTIONS options (RFC 3261 §11).
#[derive(Default, Clone)]
pub struct OptionsRequestOptions {
    pub from_uri: String,
    pub to_uri: String,
    pub accept: Option<String>,
    pub timeout: Option<Duration>,
    pub cseq: Option<u32>,
    pub call_id: Option<String>,
    pub from_tag: Option<String>,
    pub extra_headers: Vec<TypedHeader>,
}

impl fmt::Debug for RegisterRequestOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RegisterRequestOptions")
            .field("registrar_uri_present", &!self.registrar_uri.is_empty())
            .field("aor_uri_present", &!self.aor_uri.is_empty())
            .field("contact_uri_present", &!self.contact_uri.is_empty())
            .field("expires", &self.expires)
            .field("authorization_present", &self.authorization.is_some())
            .field(
                "proxy_authorization_present",
                &self.proxy_authorization.is_some(),
            )
            .field("call_id_present", &self.call_id.is_some())
            .field("cseq", &self.cseq)
            .field("outbound_contact_present", &self.outbound_contact.is_some())
            .field(
                "outbound_proxy_uri_present",
                &self.outbound_proxy_uri.is_some(),
            )
            .field("extra_header_count", &self.extra_headers.len())
            .field("refresh", &self.refresh)
            .finish()
    }
}

impl fmt::Debug for ReferRequestOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ReferRequestOptions")
            .field("refer_to_present", &!self.refer_to.is_empty())
            .field("replaces_present", &self.replaces.is_some())
            .field("referred_by_present", &self.referred_by.is_some())
            .field("target_dialog_present", &self.target_dialog.is_some())
            .field("extra_header_count", &self.extra_headers.len())
            .finish()
    }
}

impl fmt::Debug for NotifyRequestOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NotifyRequestOptions")
            .field("event_present", &!self.event.is_empty())
            .field(
                "subscription_state_present",
                &!self.subscription_state.is_empty(),
            )
            .field("content_type_present", &self.content_type.is_some())
            .field("body_present", &self.body.is_some())
            .field("body_len", &self.body.as_ref().map_or(0, bytes::Bytes::len))
            .field("subscription_id_present", &self.subscription_id.is_some())
            .field("extra_header_count", &self.extra_headers.len())
            .finish()
    }
}

impl fmt::Debug for InfoRequestOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InfoRequestOptions")
            .field("content_type_present", &!self.content_type.is_empty())
            .field("body_len", &self.body.len())
            .field("extra_header_count", &self.extra_headers.len())
            .finish()
    }
}

impl fmt::Debug for ByeRequestOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ByeRequestOptions")
            .field("reason_present", &self.reason.is_some())
            .field("extra_header_count", &self.extra_headers.len())
            .finish()
    }
}

impl fmt::Debug for CancelRequestOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CancelRequestOptions")
            .field("reason_present", &self.reason.is_some())
            .field("extra_header_count", &self.extra_headers.len())
            .finish()
    }
}

impl fmt::Debug for UpdateRequestOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UpdateRequestOptions")
            .field("sdp_present", &self.sdp.is_some())
            .field("session_timer_refresh", &self.session_timer_refresh)
            .field("extra_header_count", &self.extra_headers.len())
            .finish()
    }
}

impl fmt::Debug for ReInviteRequestOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ReInviteRequestOptions")
            .field("sdp_present", &self.sdp.is_some())
            .field("session_timer_refresh", &self.session_timer_refresh)
            .field(
                "precomputed_authorization_present",
                &self.precomputed_authorization.is_some(),
            )
            .field("extra_header_count", &self.extra_headers.len())
            .finish()
    }
}

impl fmt::Debug for InviteAuthRetryOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InviteAuthRetryOptions")
            .field("sdp_present", &self.sdp.is_some())
            .field(
                "authorization_header_count",
                &self.authorization_headers.len(),
            )
            .field("extra_header_count", &self.extra_headers.len())
            .field("from_display_present", &self.from_display.is_some())
            .field("contact_uri_present", &self.contact_uri.is_some())
            .field(
                "outbound_proxy_uri_present",
                &self.outbound_proxy_uri.is_some(),
            )
            .field("supported_100rel", &self.supported_100rel)
            .field(
                "registered_flow_route_count",
                &self.registered_flow_routes.len(),
            )
            .finish()
    }
}

impl fmt::Debug for InviteRequestOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InviteRequestOptions")
            .field("from_uri_present", &!self.from_uri.is_empty())
            .field("to_uri_present", &!self.to_uri.is_empty())
            .field("sdp_present", &self.sdp.is_some())
            .field("call_id_present", &self.call_id.is_some())
            .field("from_display_present", &self.from_display.is_some())
            .field("contact_uri_present", &self.contact_uri.is_some())
            .field(
                "precomputed_authorization_present",
                &self.precomputed_authorization.is_some(),
            )
            .field(
                "outbound_proxy_uri_present",
                &self.outbound_proxy_uri.is_some(),
            )
            .field("supported_100rel", &self.supported_100rel)
            .field(
                "registered_flow_route_count",
                &self.registered_flow_routes.len(),
            )
            .field("extra_header_count", &self.extra_headers.len())
            .finish()
    }
}

impl fmt::Debug for SubscribeRequestOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SubscribeRequestOptions")
            .field("event_present", &!self.event.is_empty())
            .field("expires", &self.expires)
            .field("accept_present", &self.accept.is_some())
            .field("from_uri_present", &self.from_uri.is_some())
            .field("contact_uri_present", &self.contact_uri.is_some())
            .field("authorization_present", &self.authorization.is_some())
            .field("cseq", &self.cseq)
            .field("call_id_present", &self.call_id.is_some())
            .field("from_tag_present", &self.from_tag.is_some())
            .field("refresh", &self.refresh)
            .field("extra_header_count", &self.extra_headers.len())
            .finish()
    }
}

impl fmt::Debug for MessageRequestOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MessageRequestOptions")
            .field("from_uri_present", &!self.from_uri.is_empty())
            .field("to_uri_present", &!self.to_uri.is_empty())
            .field("content_type_present", &!self.content_type.is_empty())
            .field("body_len", &self.body.len())
            .field("authorization_present", &self.authorization.is_some())
            .field("cseq", &self.cseq)
            .field("call_id_present", &self.call_id.is_some())
            .field("from_tag_present", &self.from_tag.is_some())
            .field("extra_header_count", &self.extra_headers.len())
            .finish()
    }
}

impl fmt::Debug for OptionsRequestOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OptionsRequestOptions")
            .field("from_uri_present", &!self.from_uri.is_empty())
            .field("to_uri_present", &!self.to_uri.is_empty())
            .field("accept_present", &self.accept.is_some())
            .field("timeout", &self.timeout)
            .field("cseq", &self.cseq)
            .field("call_id_present", &self.call_id.is_some())
            .field("from_tag_present", &self.from_tag.is_some())
            .field("extra_header_count", &self.extra_headers.len())
            .finish()
    }
}

#[cfg(test)]
mod retained_request_debug_tests {
    use super::*;
    use rvoip_sip_core::types::{headers::HeaderValue, HeaderName};

    const SECRET: &str = "retained-option-secret-canary";
    const SECRET_HEADER_NAME: &str = "X-Retained-Option-Secret-Canary";

    fn secret_header() -> TypedHeader {
        TypedHeader::Other(
            HeaderName::Other(SECRET_HEADER_NAME.into()),
            HeaderValue::Raw(SECRET.as_bytes().to_vec()),
        )
    }

    fn assert_redacted(debug: &str) {
        assert!(!debug.contains(SECRET), "secret escaped through {debug}");
        assert!(
            !debug.contains(SECRET_HEADER_NAME),
            "header name escaped through {debug}"
        );
        assert!(debug.contains("extra_header_count: 1"));
    }

    #[test]
    fn session_timer_refresh_headers_preserve_negotiated_values_without_duplicates() {
        use rvoip_sip_core::types::min_se::MinSE;
        use rvoip_sip_core::types::session_expires::{Refresher, SessionExpires};
        use rvoip_sip_core::types::supported::Supported;

        let mut headers = vec![
            TypedHeader::SessionExpires(SessionExpires::new(120, Some(Refresher::Uac))),
            TypedHeader::MinSE(MinSE::new(60)),
            TypedHeader::Supported(Supported::new(vec!["100rel".to_string()])),
        ];

        ensure_session_timer_refresh_headers(&mut headers);

        let session_expires: Vec<_> = headers
            .iter()
            .filter_map(|header| match header {
                TypedHeader::SessionExpires(value) => Some(value),
                _ => None,
            })
            .collect();
        let min_se: Vec<_> = headers
            .iter()
            .filter_map(|header| match header {
                TypedHeader::MinSE(value) => Some(value),
                _ => None,
            })
            .collect();
        let supported: Vec<_> = headers
            .iter()
            .filter_map(|header| match header {
                TypedHeader::Supported(value) => Some(value),
                _ => None,
            })
            .collect();

        assert_eq!(session_expires.len(), 1);
        assert_eq!(session_expires[0].delta_seconds, 120);
        assert_eq!(session_expires[0].refresher, Some(Refresher::Uac));
        assert_eq!(min_se.len(), 1);
        assert_eq!(min_se[0].delta_seconds, 60);
        assert_eq!(supported.len(), 1);
        assert!(supported[0].supports("100rel"));
        assert!(supported[0].supports("timer"));
    }

    #[test]
    fn retained_request_options_debug_never_formats_values() {
        let register = RegisterRequestOptions {
            registrar_uri: format!("sip:{SECRET}@registrar.invalid"),
            aor_uri: format!("sip:{SECRET}@aor.invalid"),
            contact_uri: format!("sip:{SECRET}@contact.invalid"),
            expires: 600,
            authorization: Some(format!("Bearer {SECRET}")),
            proxy_authorization: Some(format!("Digest {SECRET}")),
            call_id: Some(SECRET.into()),
            cseq: Some(7),
            outbound_proxy_uri: Some(format!("sip:{SECRET}@proxy.invalid").parse().unwrap()),
            extra_headers: vec![secret_header()],
            refresh: true,
            ..Default::default()
        };
        let refer = ReferRequestOptions {
            refer_to: format!("sip:{SECRET}@target.invalid"),
            replaces: Some(SECRET.into()),
            referred_by: Some(SECRET.into()),
            target_dialog: Some(SECRET.into()),
            extra_headers: vec![secret_header()],
        };
        let notify = NotifyRequestOptions {
            event: SECRET.into(),
            subscription_state: SECRET.into(),
            content_type: Some(SECRET.into()),
            body: Some(Bytes::from_static(SECRET.as_bytes())),
            subscription_id: Some(SECRET.into()),
            extra_headers: vec![secret_header()],
        };
        let info = InfoRequestOptions {
            content_type: SECRET.into(),
            body: Bytes::from_static(SECRET.as_bytes()),
            extra_headers: vec![secret_header()],
        };
        let bye = ByeRequestOptions {
            reason: Some(SECRET.into()),
            extra_headers: vec![secret_header()],
        };
        let cancel = CancelRequestOptions {
            reason: Some(SECRET.into()),
            extra_headers: vec![secret_header()],
        };
        let update = UpdateRequestOptions {
            sdp: Some(format!("v=0\r\na={SECRET}")),
            session_timer_refresh: true,
            extra_headers: vec![secret_header()],
        };
        let reinvite = ReInviteRequestOptions {
            sdp: Some(format!("v=0\r\na={SECRET}")),
            session_timer_refresh: true,
            precomputed_authorization: Some(format!("Bearer {SECRET}")),
            extra_headers: vec![secret_header()],
        };
        let invite = InviteRequestOptions {
            from_uri: format!("sip:{SECRET}@from.invalid"),
            to_uri: format!("sip:{SECRET}@to.invalid"),
            sdp: Some(format!("v=0\r\na={SECRET}")),
            call_id: Some(SECRET.into()),
            from_display: Some(SECRET.into()),
            contact_uri: Some(format!("sip:{SECRET}@contact.invalid")),
            precomputed_authorization: Some(format!("Bearer {SECRET}")),
            outbound_proxy_uri: Some(format!("sip:{SECRET}@proxy.invalid").parse().unwrap()),
            supported_100rel: true,
            registered_flow_routes: Vec::new(),
            extra_headers: vec![secret_header()],
        };
        let subscribe = SubscribeRequestOptions {
            event: SECRET.into(),
            expires: 300,
            accept: Some(SECRET.into()),
            from_uri: Some(format!("sip:{SECRET}@from.invalid")),
            contact_uri: Some(format!("sip:{SECRET}@contact.invalid")),
            authorization: Some(format!("Bearer {SECRET}")),
            cseq: Some(8),
            call_id: Some(SECRET.into()),
            from_tag: Some(SECRET.into()),
            refresh: true,
            extra_headers: vec![secret_header()],
        };
        let message = MessageRequestOptions {
            from_uri: format!("sip:{SECRET}@from.invalid"),
            to_uri: format!("sip:{SECRET}@to.invalid"),
            content_type: SECRET.into(),
            body: Bytes::from_static(SECRET.as_bytes()),
            authorization: Some(format!("Bearer {SECRET}")),
            cseq: Some(9),
            call_id: Some(SECRET.into()),
            from_tag: Some(SECRET.into()),
            extra_headers: vec![secret_header()],
        };
        let options = OptionsRequestOptions {
            from_uri: format!("sip:{SECRET}@from.invalid"),
            to_uri: format!("sip:{SECRET}@to.invalid"),
            accept: Some(SECRET.into()),
            timeout: Some(Duration::from_secs(3)),
            cseq: Some(10),
            call_id: Some(SECRET.into()),
            from_tag: Some(SECRET.into()),
            extra_headers: vec![secret_header()],
        };

        for debug in [
            format!("{register:?}"),
            format!("{refer:?}"),
            format!("{notify:?}"),
            format!("{info:?}"),
            format!("{bye:?}"),
            format!("{cancel:?}"),
            format!("{update:?}"),
            format!("{reinvite:?}"),
            format!("{invite:?}"),
            format!("{subscribe:?}"),
            format!("{message:?}"),
            format!("{options:?}"),
        ] {
            assert_redacted(&debug);
        }

        let invite_debug = format!("{invite:?}");
        assert!(invite_debug.contains("precomputed_authorization_present: true"));
        assert!(invite_debug.contains("sdp_present: true"));
        let message_debug = format!("{message:?}");
        assert!(message_debug.contains(&format!("body_len: {}", SECRET.len())));
    }

    fn valid_invite_options() -> InviteRequestOptions {
        InviteRequestOptions {
            from_uri: "sip:alice@example.test".into(),
            to_uri: "sip:bob@example.test".into(),
            contact_uri: Some("sip:alice@127.0.0.1:5060".into()),
            ..Default::default()
        }
    }

    #[test]
    fn invite_preflight_rejects_stack_owned_semantic_aliases() {
        for name in [
            "Via",
            "v",
            "Route",
            "Record-Route",
            "Contact",
            "m",
            "From",
            "To",
            "Call-ID",
            "CSeq",
            "Max-Forwards",
            "Content-Length",
            "Content-Type",
            "Session-Expires",
            "Min-SE",
        ] {
            let mut options = valid_invite_options();
            options.extra_headers.push(TypedHeader::Other(
                HeaderName::Other(name.into()),
                HeaderValue::Raw(b"caller-controlled".to_vec()),
            ));
            assert!(
                validate_initial_invite_options(&options).is_err(),
                "{name} must remain stack-owned"
            );
        }
    }

    #[test]
    fn invite_preflight_accepts_structural_proxy_and_rejects_bad_contact() {
        let mut options = valid_invite_options();
        options.outbound_proxy_uri = Some("sips:proxy.example.test;lr".parse().unwrap());
        options.supported_100rel = true;
        options.extra_headers.push(TypedHeader::Other(
            HeaderName::Other("X-Context".into()),
            HeaderValue::Raw(b"safe".to_vec()),
        ));
        validate_initial_invite_options(&options).expect("valid structural INVITE options");

        options.contact_uri = Some("sip:alice@example.test\r\nX-Injected: yes".into());
        assert!(validate_initial_invite_options(&options).is_err());
    }

    #[test]
    fn invite_preflight_requires_exact_stream_registered_flow_routes() {
        use rvoip_sip_transport::transport::{TransportFlowId, TransportRoute, TransportType};

        let mut options = valid_invite_options();
        let flow_id = TransportFlowId::from_process_local_value(7).unwrap();
        options.registered_flow_routes =
            vec![TransportRoute::new("198.51.100.20:41000".parse().unwrap())
                .with_transport_type(TransportType::Tls)
                .with_flow_id(flow_id)];
        validate_initial_invite_options(&options).expect("exact TLS flow is valid");

        options.registered_flow_routes[0].flow_id = None;
        assert!(validate_initial_invite_options(&options).is_err());
        options.registered_flow_routes[0].flow_id = Some(flow_id);
        options.registered_flow_routes[0].transport_type = Some(TransportType::Udp);
        assert!(validate_initial_invite_options(&options).is_err());
    }
}

/// Build a RFC 5626 outbound-aware Contact header from a raw URI string and
/// the supplied outbound parameters. The URI receives the `;ob` flag per
/// §5.4; the Contact receives `+sip.instance` + `reg-id` per §4.1/4.2.
///
/// Pure / sync so it's trivially unit-testable against the Contact's
/// rendered string form.
pub(crate) fn build_outbound_contact(
    contact_uri: &str,
    outbound_params: &rvoip_sip_core::types::outbound::OutboundContactParams,
) -> Result<rvoip_sip_core::types::contact::Contact, rvoip_sip_core::error::Error> {
    use rvoip_sip_core::types::{
        contact::{Contact, ContactParamInfo},
        outbound::{mark_uri_as_outbound, set_outbound_contact_params},
        uri::Uri,
        Address,
    };
    use std::str::FromStr;
    let uri = Uri::from_str(contact_uri)?;
    let mut address = Address::new(uri);
    mark_uri_as_outbound(&mut address);
    set_outbound_contact_params(&mut address, outbound_params);
    Ok(Contact::new_params(vec![ContactParamInfo { address }]))
}

impl UnifiedDialogApi {
    /// Create a new unified dialog API
    ///
    /// # Arguments
    /// * `transaction_manager` - Pre-configured transaction manager
    /// * `config` - Configuration determining the behavior mode
    ///
    /// # Returns
    /// New UnifiedDialogApi instance
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rvoip_sip_dialog::api::unified::UnifiedDialogApi;
    /// use rvoip_sip_dialog::config::DialogManagerConfig;
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let config = DialogManagerConfig::client("127.0.0.1:0".parse()?)
    ///     .with_from_uri("sip:alice@example.com")
    ///     .with_auth("alice", "secret123")
    ///     .build();
    ///
    /// # let transaction_manager = std::sync::Arc::new(unimplemented!());
    /// let api = UnifiedDialogApi::new(transaction_manager, config).await?;
    /// api.start().await?;
    ///
    /// // Make outgoing calls
    /// let call = api.make_call(
    ///     "sip:alice@example.com",
    ///     "sip:bob@example.com",
    ///     Some("SDP offer".to_string())
    /// ).await?;
    ///
    /// // Use call operations
    /// call.hold(Some("SDP with hold".to_string())).await?;
    /// call.transfer("sip:voicemail@example.com".to_string()).await?;
    /// call.hangup().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn new(
        transaction_manager: Arc<TransactionManager>,
        config: DialogManagerConfig,
    ) -> ApiResult<Self> {
        info!(
            "Creating UnifiedDialogApi in {:?} mode",
            Self::mode_name(&config)
        );

        let manager = Arc::new(
            UnifiedDialogManager::new(transaction_manager, config.clone())
                .await
                .map_err(ApiError::from)?,
        );

        Ok(Self { manager, config })
    }

    /// Create a new unified dialog API with global event coordination
    pub async fn new_with_event_coordinator(
        transaction_manager: Arc<TransactionManager>,
        config: DialogManagerConfig,
        global_coordinator: Arc<rvoip_infra_common::events::coordinator::GlobalEventCoordinator>,
    ) -> ApiResult<Self> {
        info!(
            "Creating UnifiedDialogApi with global event coordination in {:?} mode",
            Self::mode_name(&config)
        );

        let manager = Arc::new(
            UnifiedDialogManager::new(transaction_manager, config.clone())
                .await
                .map_err(ApiError::from)?,
        );

        // Create and set up the event hub
        let event_hub = crate::events::DialogEventHub::new(
            global_coordinator,
            Arc::new(manager.as_ref().inner_manager().clone()),
        )
        .await
        .map_err(|_error| ApiError::internal("Failed to create event hub"))?;

        // Set the event hub on the dialog manager
        manager
            .as_ref()
            .inner_manager()
            .set_event_hub(event_hub)
            .await;

        Ok(Self { manager, config })
    }

    /// Create a new unified dialog API with global events AND event coordination
    pub async fn with_global_events_and_coordinator(
        transaction_manager: Arc<TransactionManager>,
        transaction_events: mpsc::Receiver<TransactionEvent>,
        config: DialogManagerConfig,
        global_coordinator: Arc<rvoip_infra_common::events::coordinator::GlobalEventCoordinator>,
    ) -> ApiResult<Self> {
        info!(
            "Creating UnifiedDialogApi with global events and event coordination in {:?} mode",
            Self::mode_name(&config)
        );

        // Create the manager with global events
        let manager = Arc::new(
            UnifiedDialogManager::with_global_events(
                transaction_manager,
                transaction_events,
                config.clone(),
            )
            .await
            .map_err(ApiError::from)?,
        );

        // Create and set up the event hub
        let event_hub = crate::events::DialogEventHub::new(
            global_coordinator,
            Arc::new(manager.as_ref().inner_manager().clone()),
        )
        .await
        .map_err(|_error| ApiError::internal("Failed to create event hub"))?;

        // Set the event hub on the dialog manager
        manager
            .as_ref()
            .inner_manager()
            .set_event_hub(event_hub)
            .await;

        Ok(Self { manager, config })
    }

    /// Canonical integrated constructor using pointer-sized authoritative
    /// transaction-event queues end to end.
    pub async fn with_shared_global_events_and_coordinator(
        transaction_manager: Arc<TransactionManager>,
        transaction_events: mpsc::Receiver<Arc<TransactionEvent>>,
        config: DialogManagerConfig,
        global_coordinator: Arc<rvoip_infra_common::events::coordinator::GlobalEventCoordinator>,
    ) -> ApiResult<Self> {
        info!(
            "Creating UnifiedDialogApi with shared global events and event coordination in {:?} mode",
            Self::mode_name(&config)
        );

        let manager = Arc::new(
            UnifiedDialogManager::with_shared_global_events(
                transaction_manager,
                transaction_events,
                config.clone(),
            )
            .await
            .map_err(ApiError::from)?,
        );

        let event_hub = crate::events::DialogEventHub::new(
            global_coordinator,
            Arc::new(manager.as_ref().inner_manager().clone()),
        )
        .await
        .map_err(|_error| ApiError::internal("Failed to create event hub"))?;

        manager
            .as_ref()
            .inner_manager()
            .set_event_hub(event_hub)
            .await;

        Ok(Self { manager, config })
    }

    /// Create a new unified dialog API with global events (RECOMMENDED)
    ///
    /// # Arguments
    /// * `transaction_manager` - Pre-configured transaction manager
    /// * `transaction_events` - Global transaction event receiver
    /// * `config` - Configuration determining the behavior mode
    ///
    /// # Returns
    /// New UnifiedDialogApi instance with proper event consumption
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rvoip_sip_dialog::api::unified::UnifiedDialogApi;
    /// use rvoip_sip_dialog::config::DialogManagerConfig;
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// # let transaction_manager = std::sync::Arc::new(unimplemented!());
    /// # let transaction_events = tokio::sync::mpsc::channel(100).1;
    /// let config = DialogManagerConfig::server("0.0.0.0:5060".parse()?)
    ///     .with_domain("sip.company.com")
    ///     .build();
    ///
    /// let api = UnifiedDialogApi::with_global_events(
    ///     transaction_manager,
    ///     transaction_events,
    ///     config
    /// ).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn with_global_events(
        transaction_manager: Arc<TransactionManager>,
        transaction_events: mpsc::Receiver<TransactionEvent>,
        config: DialogManagerConfig,
    ) -> ApiResult<Self> {
        info!(
            "Creating UnifiedDialogApi with global events in {:?} mode",
            Self::mode_name(&config)
        );

        let manager = Arc::new(
            UnifiedDialogManager::with_global_events(
                transaction_manager,
                transaction_events,
                config.clone(),
            )
            .await
            .map_err(ApiError::from)?,
        );

        Ok(Self { manager, config })
    }

    /// Create a unified dialog API using pointer-sized authoritative
    /// transaction-event queues.
    pub async fn with_shared_global_events(
        transaction_manager: Arc<TransactionManager>,
        transaction_events: mpsc::Receiver<Arc<TransactionEvent>>,
        config: DialogManagerConfig,
    ) -> ApiResult<Self> {
        info!(
            "Creating UnifiedDialogApi with shared global events in {:?} mode",
            Self::mode_name(&config)
        );

        let manager = Arc::new(
            UnifiedDialogManager::with_shared_global_events(
                transaction_manager,
                transaction_events,
                config.clone(),
            )
            .await
            .map_err(ApiError::from)?,
        );

        Ok(Self { manager, config })
    }

    /// Get the configuration mode name for logging
    fn mode_name(config: &DialogManagerConfig) -> &'static str {
        match config {
            DialogManagerConfig::Client(_) => "Client",
            DialogManagerConfig::Server(_) => "Server",
            DialogManagerConfig::Hybrid(_) => "Hybrid",
        }
    }

    /// Get the current configuration
    pub fn config(&self) -> &DialogManagerConfig {
        &self.config
    }

    /// Get the underlying dialog manager
    ///
    /// Provides access to the underlying UnifiedDialogManager for advanced operations.
    pub fn dialog_manager(&self) -> &Arc<UnifiedDialogManager> {
        &self.manager
    }

    /// Return the accepted outbound transport context for the request matched
    /// by a SIP response's `Call-ID` and `CSeq`, if this process sent it.
    ///
    /// This is post-send telemetry: it reflects the transport selected by the
    /// transaction path that accepted the outbound request, not a URI string
    /// guess. Higher layers use it for auth policy decisions before replying
    /// to a 401/407 challenge with credential-bearing headers.
    pub fn outbound_transport_context_for_response(
        &self,
        response: &Response,
    ) -> Option<rvoip_infra_common::events::cross_crate::SipTransportContext> {
        self.manager
            .core()
            .outbound_transport_context_for_response(response)
    }

    /// Get reference to the subscription manager if configured
    pub fn subscription_manager(&self) -> Option<&Arc<crate::subscription::SubscriptionManager>> {
        self.manager.subscription_manager()
    }

    // ========================================
    // LIFECYCLE MANAGEMENT
    // ========================================

    /// Start the dialog API
    ///
    /// Initializes the API for processing SIP messages and events.
    pub async fn start(&self) -> ApiResult<()> {
        info!("Starting UnifiedDialogApi");
        self.manager.start().await.map_err(ApiError::from)
    }

    /// Stop admitting inbound BYE teardown and wait, up to `timeout`, until
    /// every BYE already answered has delivered `ByeReceived` to the session
    /// layer. Call it before closing the session-side event ingress during
    /// shutdown, then call [`Self::stop`].
    pub async fn drain_bye_cleanup_before_shutdown(
        &self,
        timeout: std::time::Duration,
    ) -> ApiResult<()> {
        self.manager
            .drain_bye_cleanup_before_shutdown(timeout)
            .await
            .map_err(ApiError::from)
    }

    /// Stop the dialog API
    ///
    /// Gracefully shuts down the API and all active dialogs.
    pub async fn stop(&self) -> ApiResult<()> {
        info!("Stopping UnifiedDialogApi");
        self.manager.stop().await.map_err(ApiError::from)
    }

    // ========================================
    // SESSION COORDINATION
    // ========================================
    //
    // REMOVED: set_session_coordinator() / set_dialog_event_sender() /
    // subscribe_to_dialog_events() — use GlobalEventCoordinator instead.
    // Wire the coordinator via `with_global_events(...)` at construction time
    // and receive events through the coordinator's broadcast channels.

    // ========================================
    // CLIENT-MODE OPERATIONS
    // ========================================

    /// Make an outgoing call (Client/Hybrid modes only)
    ///
    /// Creates a new dialog and sends an INVITE request to establish a call.
    /// Only available in Client and Hybrid modes.
    ///
    /// # Arguments
    /// * `from_uri` - Local URI for the call
    /// * `to_uri` - Remote URI to call
    /// * `sdp_offer` - Optional SDP offer for media negotiation
    ///
    /// # Returns
    /// CallHandle for managing the call
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(api: rvoip_sip_dialog::api::unified::UnifiedDialogApi) -> Result<(), Box<dyn std::error::Error>> {
    /// let call = api.make_call(
    ///     "sip:alice@example.com",
    ///     "sip:bob@example.com",
    ///     Some("v=0\r\no=alice 123 456 IN IP4 192.168.1.100\r\n...".to_string())
    /// ).await?;
    ///
    /// println!("Call created: {}", call.call_id());
    /// # Ok(())
    /// # }
    /// ```
    pub async fn make_call(
        &self,
        from_uri: &str,
        to_uri: &str,
        sdp_offer: Option<String>,
    ) -> ApiResult<CallHandle> {
        self.manager.make_call(from_uri, to_uri, sdp_offer).await
    }

    /// Make an outgoing call with a specific Call-ID
    ///
    /// Like `make_call` but allows specifying the Call-ID to use for the SIP dialog.
    /// This is useful when the call originator needs to control the Call-ID.
    ///
    /// # Arguments
    /// * `from_uri` - The calling party's SIP URI
    /// * `to_uri` - The called party's SIP URI
    /// * `sdp_offer` - Optional SDP offer for media negotiation
    /// * `call_id` - Optional Call-ID to use (will be generated if None)
    ///
    /// # Returns
    /// A `CallHandle` for controlling the established call
    pub async fn make_call_with_id(
        &self,
        from_uri: &str,
        to_uri: &str,
        sdp_offer: Option<String>,
        call_id: Option<String>,
    ) -> ApiResult<CallHandle> {
        self.manager
            .make_call_with_id(from_uri, to_uri, sdp_offer, call_id)
            .await
    }

    /// Send an INVITE and pre-register the given session↔dialog mapping
    /// before the INVITE goes on the wire. Use this from session-core layers
    /// to close the race where a fast-RTT failure response (e.g. 420 on
    /// localhost) arrives before the mapping has been populated and gets
    /// dropped by the event-hub converter.
    pub async fn make_call_for_session(
        &self,
        session_id: &str,
        from_uri: &str,
        to_uri: &str,
        sdp_offer: Option<String>,
        call_id: Option<String>,
    ) -> ApiResult<CallHandle> {
        self.manager
            .make_call_for_session(session_id, from_uri, to_uri, sdp_offer, call_id)
            .await
    }

    /// Send an INVITE with caller-supplied extra headers riding on the very
    /// first wire transmission. Used for headers the dialog layer can't infer
    /// from the dialog state alone — most commonly:
    ///
    /// - `TypedHeader::PAssertedIdentity(...)` (RFC 3325) for trunk-asserted identity
    /// - `TypedHeader::PPreferredIdentity(...)` (RFC 3325) for caller preference
    ///
    /// Headers are appended verbatim — no validation against method/dialog state.
    /// session-core constructs the typed PAI from `Config::pai_uri` and
    /// reaches this entry point via `DialogAdapter::make_call_with_pai`.
    pub async fn make_call_with_extra_headers(
        &self,
        from_uri: &str,
        to_uri: &str,
        sdp_offer: Option<String>,
        extra_headers: Vec<rvoip_sip_core::types::TypedHeader>,
    ) -> ApiResult<CallHandle> {
        self.manager
            .make_call_with_extra_headers(from_uri, to_uri, sdp_offer, extra_headers)
            .await
    }

    /// `make_call_for_session` + extra headers. The session↔dialog mapping
    /// is pre-registered before the INVITE goes on the wire (closes the
    /// fast-RTT race for very fast localhost responses), and the supplied
    /// extras (typically PAI) ride on the first transmission.
    pub async fn make_call_with_extra_headers_for_session(
        &self,
        session_id: &str,
        from_uri: &str,
        to_uri: &str,
        sdp_offer: Option<String>,
        call_id: Option<String>,
        extra_headers: Vec<rvoip_sip_core::types::TypedHeader>,
    ) -> ApiResult<CallHandle> {
        self.manager
            .make_call_with_extra_headers_for_session(
                session_id,
                from_uri,
                to_uri,
                sdp_offer,
                call_id,
                extra_headers,
            )
            .await
    }

    /// SIP_API_DESIGN_2 Phase B — structured initial-INVITE entry point.
    ///
    /// Unlike [`make_call_with_extra_headers`](Self::make_call_with_extra_headers),
    /// this carries the `From` display name and `Contact` as typed fields so
    /// the builder constructs them directly (`make_call_*` is now a thin shim
    /// over this path with those fields left `None`).
    pub async fn send_invite_with_options(
        &self,
        opts: InviteRequestOptions,
    ) -> ApiResult<CallHandle> {
        self.manager.send_invite_with_options(None, opts).await
    }

    /// `send_invite_with_options` with the session↔dialog mapping
    /// pre-registered (mirrors `make_call_with_extra_headers_for_session`).
    pub async fn send_invite_with_options_for_session(
        &self,
        session_id: &str,
        opts: InviteRequestOptions,
    ) -> ApiResult<CallHandle> {
        self.manager
            .send_invite_with_options(Some(session_id.to_string()), opts)
            .await
    }

    /// [`make_call`](Self::make_call) reporting a failure's stage as a typed
    /// [`RequestDispatchKind`]. The error converts into the same [`ApiError`]
    /// the untyped method returns.
    pub async fn make_call_classified(
        &self,
        from_uri: &str,
        to_uri: &str,
        sdp_offer: Option<String>,
    ) -> Result<CallHandle, RequestDispatchError> {
        self.make_call_with_id_classified(from_uri, to_uri, sdp_offer, None)
            .await
    }

    /// [`make_call_with_id`](Self::make_call_with_id) reporting a failure's
    /// stage as a typed [`RequestDispatchKind`].
    pub async fn make_call_with_id_classified(
        &self,
        from_uri: &str,
        to_uri: &str,
        sdp_offer: Option<String>,
        call_id: Option<String>,
    ) -> Result<CallHandle, RequestDispatchError> {
        self.make_call_classified_inner(
            None,
            InviteRequestOptions {
                from_uri: from_uri.to_string(),
                to_uri: to_uri.to_string(),
                sdp: sdp_offer,
                call_id,
                ..Default::default()
            },
        )
        .await
    }

    /// [`make_call_for_session`](Self::make_call_for_session) reporting a
    /// failure's stage as a typed [`RequestDispatchKind`].
    pub async fn make_call_for_session_classified(
        &self,
        session_id: &str,
        from_uri: &str,
        to_uri: &str,
        sdp_offer: Option<String>,
        call_id: Option<String>,
    ) -> Result<CallHandle, RequestDispatchError> {
        self.make_call_classified_inner(
            Some(session_id.to_string()),
            InviteRequestOptions {
                from_uri: from_uri.to_string(),
                to_uri: to_uri.to_string(),
                sdp: sdp_offer,
                call_id,
                ..Default::default()
            },
        )
        .await
    }

    /// [`make_call_with_extra_headers`](Self::make_call_with_extra_headers)
    /// reporting a failure's stage as a typed [`RequestDispatchKind`].
    pub async fn make_call_with_extra_headers_classified(
        &self,
        from_uri: &str,
        to_uri: &str,
        sdp_offer: Option<String>,
        extra_headers: Vec<rvoip_sip_core::types::TypedHeader>,
    ) -> Result<CallHandle, RequestDispatchError> {
        self.make_call_classified_inner(
            None,
            InviteRequestOptions {
                from_uri: from_uri.to_string(),
                to_uri: to_uri.to_string(),
                sdp: sdp_offer,
                extra_headers,
                ..Default::default()
            },
        )
        .await
    }

    /// [`make_call_with_extra_headers_for_session`](Self::make_call_with_extra_headers_for_session)
    /// reporting a failure's stage as a typed [`RequestDispatchKind`].
    pub async fn make_call_with_extra_headers_for_session_classified(
        &self,
        session_id: &str,
        from_uri: &str,
        to_uri: &str,
        sdp_offer: Option<String>,
        call_id: Option<String>,
        extra_headers: Vec<rvoip_sip_core::types::TypedHeader>,
    ) -> Result<CallHandle, RequestDispatchError> {
        self.make_call_classified_inner(
            Some(session_id.to_string()),
            InviteRequestOptions {
                from_uri: from_uri.to_string(),
                to_uri: to_uri.to_string(),
                sdp: sdp_offer,
                call_id,
                extra_headers,
                ..Default::default()
            },
        )
        .await
    }

    /// [`send_invite_with_options`](Self::send_invite_with_options) reporting
    /// a failure's stage as a typed [`RequestDispatchKind`]: for example
    /// [`RequestDispatchKind::DestinationUnresolved`] when the target host
    /// does not resolve. The error converts into the same [`ApiError`] the
    /// untyped method returns.
    pub async fn send_invite_with_options_classified(
        &self,
        opts: InviteRequestOptions,
    ) -> Result<CallHandle, RequestDispatchError> {
        self.manager
            .send_invite_with_options_classified(None, opts)
            .await
    }

    /// [`send_invite_with_options_for_session`](Self::send_invite_with_options_for_session)
    /// reporting a failure's stage as a typed [`RequestDispatchKind`].
    pub async fn send_invite_with_options_for_session_classified(
        &self,
        session_id: &str,
        opts: InviteRequestOptions,
    ) -> Result<CallHandle, RequestDispatchError> {
        self.manager
            .send_invite_with_options_classified(Some(session_id.to_string()), opts)
            .await
    }

    /// One path for every `make_call*_classified` twin, with the same
    /// arguments the untyped `make_call*` methods pass to the manager.
    async fn make_call_classified_inner(
        &self,
        session_id: Option<String>,
        opts: InviteRequestOptions,
    ) -> Result<CallHandle, RequestDispatchError> {
        self.manager
            .make_call_inner_classified(
                &opts.from_uri,
                &opts.to_uri,
                opts.sdp,
                opts.call_id,
                session_id,
                opts.extra_headers,
                opts.from_display,
                opts.contact_uri,
                opts.outbound_proxy_uri,
                opts.supported_100rel,
                opts.registered_flow_routes,
            )
            .await
    }

    /// [`plan_initial_invite`](Self::plan_initial_invite) reporting a
    /// failure's stage as a typed [`RequestDispatchKind`].
    pub async fn plan_initial_invite_classified(
        &self,
        session_id: Option<String>,
        opts: InviteRequestOptions,
    ) -> Result<PlannedInitialInvite, RequestDispatchError> {
        self.manager
            .plan_initial_invite_classified(session_id, opts)
            .await
    }

    /// Plan an outbound initial INVITE without installing or emitting it.
    pub async fn plan_initial_invite(
        &self,
        session_id: Option<String>,
        opts: InviteRequestOptions,
    ) -> ApiResult<PlannedInitialInvite> {
        self.manager.plan_initial_invite(session_id, opts).await
    }

    /// Atomically install a planned dialog and its optional session mapping.
    pub fn install_initial_invite(
        &self,
        plan: PlannedInitialInvite,
    ) -> ApiResult<InstalledInitialInvite> {
        self.manager.install_initial_invite(plan)
    }

    /// Install while synchronously handing exact ownership to a lifecycle
    /// registry before any dialog/session mapping is published.
    pub fn install_initial_invite_with_sink<F>(
        &self,
        plan: PlannedInitialInvite,
        sink: F,
    ) -> ApiResult<InstalledInitialInvite>
    where
        F: FnOnce(&InstalledInitialInvite) -> ApiResult<()>,
    {
        self.manager.install_initial_invite_with_sink(plan, sink)
    }

    /// Start retained wire dispatch for an installed initial INVITE.
    pub fn dispatch_initial_invite(
        &self,
        installed: InstalledInitialInvite,
    ) -> InitialInviteDispatch {
        self.manager.dispatch_initial_invite(installed)
    }

    /// Roll back an installed, never-dispatched INVITE by exact owner token.
    /// Sent or wire-unknown owners require signaling teardown first.
    pub async fn compensate_initial_invite(&self, owner: &InitialInviteOwner) -> bool {
        self.manager.compensate_initial_invite(owner).await
    }

    /// Return whether the exact staged initial-INVITE owner remains retained.
    pub fn initial_invite_owner_is_retained(&self, owner: &InitialInviteOwner) -> bool {
        self.manager.initial_invite_owner_is_retained(owner)
    }

    /// Transfer a sent exact owner to dialog-core's retained CANCEL/BYE
    /// supervisor. Stale or never-sent owners are refused.
    pub fn supervise_initial_invite_teardown(&self, owner: &InitialInviteOwner) -> bool {
        self.manager.supervise_initial_invite_teardown(owner)
    }

    /// Retire a sent exact owner after protocol teardown was already
    /// dispatched or the dialog was observed terminal.
    pub async fn finish_initial_invite_teardown(&self, owner: &InitialInviteOwner) -> bool {
        self.manager.finish_initial_invite_teardown(owner).await
    }

    /// Create an outgoing dialog without sending INVITE (Client/Hybrid modes only)
    ///
    /// Creates a dialog in preparation for sending requests. Useful for
    /// scenarios where you want to create the dialog before sending the INVITE.
    ///
    /// # Arguments
    /// * `from_uri` - Local URI
    /// * `to_uri` - Remote URI
    ///
    /// # Returns
    /// DialogHandle for the new dialog
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(api: rvoip_sip_dialog::api::unified::UnifiedDialogApi) -> Result<(), Box<dyn std::error::Error>> {
    /// let dialog = api.create_dialog("sip:alice@example.com", "sip:bob@example.com").await?;
    ///
    /// // Send custom requests within the dialog
    /// dialog.send_info("Custom application data".to_string()).await?;
    /// dialog.send_notify("presence".to_string(), Some("online".to_string())).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn create_dialog(&self, from_uri: &str, to_uri: &str) -> ApiResult<DialogHandle> {
        self.manager.create_dialog(from_uri, to_uri).await
    }

    // ========================================
    // SERVER-MODE OPERATIONS
    // ========================================

    /// Handle incoming INVITE request (Server/Hybrid modes only)
    ///
    /// Processes an incoming INVITE to potentially establish a call.
    /// Only available in Server and Hybrid modes.
    ///
    /// # Arguments
    /// * `request` - The INVITE request
    /// * `source` - Source address of the request
    ///
    /// # Returns
    /// CallHandle for managing the incoming call
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(api: rvoip_sip_dialog::api::unified::UnifiedDialogApi, request: rvoip_sip_core::Request) -> Result<(), Box<dyn std::error::Error>> {
    /// let source = "192.168.1.100:5060".parse().unwrap();
    /// let call = api.handle_invite(request, source).await?;
    ///
    /// // Accept the call
    /// call.answer(Some("v=0\r\no=server 789 012 IN IP4 192.168.1.10\r\n...".to_string())).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn handle_invite(
        &self,
        request: Request,
        source: SocketAddr,
    ) -> ApiResult<CallHandle> {
        self.manager.handle_invite(request, source).await
    }

    // ========================================
    // SHARED OPERATIONS (ALL MODES)
    // ========================================

    /// Send a request within an existing dialog
    ///
    /// Available in all modes for sending in-dialog requests.
    ///
    /// # Arguments
    /// * `dialog_id` - The dialog to send the request in
    /// * `method` - SIP method to send
    /// * `body` - Optional request body
    ///
    /// # Returns
    /// Transaction key for tracking the request
    pub async fn send_request_in_dialog(
        &self,
        dialog_id: &DialogId,
        method: Method,
        body: Option<bytes::Bytes>,
    ) -> ApiResult<TransactionKey> {
        self.manager
            .send_request_in_dialog(dialog_id, method, body)
            .await
    }

    /// [`send_request_in_dialog`](Self::send_request_in_dialog) reporting a
    /// failure's method and stage as a typed [`RequestDispatchKind`]. The
    /// error converts into the same [`ApiError`] the untyped method returns.
    pub async fn send_request_in_dialog_classified(
        &self,
        dialog_id: &DialogId,
        method: Method,
        body: Option<bytes::Bytes>,
    ) -> Result<TransactionKey, RequestDispatchError> {
        self.manager
            .send_request_in_dialog_classified(dialog_id, method, body)
            .await
    }

    /// [`send_invite_with_auth`](Self::send_invite_with_auth) reporting a
    /// failure's stage as a typed [`RequestDispatchKind`].
    #[allow(clippy::too_many_arguments)]
    pub async fn send_invite_with_auth_classified(
        &self,
        dialog_id: &DialogId,
        sdp: Option<String>,
        auth_header_name: &str,
        auth_header_value: String,
        extras: Vec<rvoip_sip_core::types::TypedHeader>,
        from_display: Option<String>,
        contact_override: Option<String>,
    ) -> Result<TransactionKey, RequestDispatchError> {
        self.manager
            .send_invite_with_auth_classified(
                dialog_id,
                sdp,
                auth_header_name,
                auth_header_value,
                extras,
                from_display,
                contact_override,
            )
            .await
    }

    /// [`send_invite_with_auth_options`](Self::send_invite_with_auth_options)
    /// reporting a failure's stage as a typed [`RequestDispatchKind`].
    pub async fn send_invite_with_auth_options_classified(
        &self,
        dialog_id: &DialogId,
        opts: InviteAuthRetryOptions,
    ) -> Result<TransactionKey, RequestDispatchError> {
        self.manager
            .send_invite_with_auth_options_classified(dialog_id, opts)
            .await
    }

    /// [`send_invite_with_session_timer_override`](Self::send_invite_with_session_timer_override)
    /// reporting a failure's stage as a typed [`RequestDispatchKind`].
    pub async fn send_invite_with_session_timer_override_classified(
        &self,
        dialog_id: &DialogId,
        sdp: Option<String>,
        session_secs: u32,
        min_se: u32,
    ) -> Result<TransactionKey, RequestDispatchError> {
        self.manager
            .send_invite_with_session_timer_override_classified(
                dialog_id,
                sdp,
                session_secs,
                min_se,
            )
            .await
    }

    /// [`send_invite_with_session_timer_options`](Self::send_invite_with_session_timer_options)
    /// reporting a failure's stage as a typed [`RequestDispatchKind`].
    pub async fn send_invite_with_session_timer_options_classified(
        &self,
        dialog_id: &DialogId,
        opts: InviteAuthRetryOptions,
        session_secs: u32,
        min_se: u32,
    ) -> Result<TransactionKey, RequestDispatchError> {
        self.manager
            .send_invite_with_session_timer_options_classified(
                dialog_id,
                opts,
                session_secs,
                min_se,
            )
            .await
    }

    /// RFC 3261 §22.2 — resend an INVITE with digest auth after a 401/407
    /// challenge. Session-core-v3 uses this to transparently retry call setup
    /// when the UAS or proxy challenged the original INVITE.
    #[allow(clippy::too_many_arguments)]
    pub async fn send_invite_with_auth(
        &self,
        dialog_id: &DialogId,
        sdp: Option<String>,
        auth_header_name: &str,
        auth_header_value: String,
        extras: Vec<rvoip_sip_core::types::TypedHeader>,
        from_display: Option<String>,
        contact_override: Option<String>,
    ) -> ApiResult<TransactionKey> {
        self.manager
            .send_invite_with_auth(
                dialog_id,
                sdp,
                auth_header_name,
                auth_header_value,
                extras,
                from_display,
                contact_override,
            )
            .await
    }

    /// Retry an initial INVITE while retaining every credential and the exact
    /// structural route/body policy from the first attempt.
    pub async fn send_invite_with_auth_options(
        &self,
        dialog_id: &DialogId,
        opts: InviteAuthRetryOptions,
    ) -> ApiResult<TransactionKey> {
        self.manager
            .send_invite_with_auth_options(dialog_id, opts)
            .await
    }

    /// RFC 4028 §6 — resend an INVITE with a per-call `Session-Expires` /
    /// `Min-SE` override after a 422 Session Interval Too Small. The timer
    /// headers on the retry bypass [`DialogManagerConfig`]'s global values
    /// and use the supplied overrides instead — typically with `session_secs`
    /// and `min_se` both set to the UAS's required Min-SE floor.
    pub async fn send_invite_with_session_timer_override(
        &self,
        dialog_id: &DialogId,
        sdp: Option<String>,
        session_secs: u32,
        min_se: u32,
    ) -> ApiResult<TransactionKey> {
        self.manager
            .send_invite_with_session_timer_override(dialog_id, sdp, session_secs, min_se)
            .await
    }

    /// Structural 422 retry retaining the original INVITE route, application
    /// headers, exact body and accumulated credentials.
    pub async fn send_invite_with_session_timer_options(
        &self,
        dialog_id: &DialogId,
        opts: InviteAuthRetryOptions,
        session_secs: u32,
        min_se: u32,
    ) -> ApiResult<TransactionKey> {
        self.manager
            .send_invite_with_session_timer_options(dialog_id, opts, session_secs, min_se)
            .await
    }

    /// Send a response to a transaction
    ///
    /// Available in all modes for sending responses to received requests.
    ///
    /// # Arguments
    /// * `transaction_id` - Transaction to respond to
    /// * `response` - The response to send
    pub async fn send_response(
        &self,
        transaction_id: &TransactionKey,
        response: Response,
    ) -> ApiResult<()> {
        self.manager.send_response(transaction_id, response).await
    }

    /// Send one final response through an exact server transaction and return
    /// transaction-core's authoritative first-write disposition.
    ///
    /// This internal cross-crate surface deliberately requires neither a
    /// session nor a dialog mapping. It is used by transaction-oriented UAS
    /// methods such as REGISTER and by fail-fast responses that run before a
    /// session exists. A cancelled waiter can call again with the same exact
    /// transaction and observe the already-owned generation without inferring
    /// completion from an error string or authoring a second final response.
    #[doc(hidden)]
    pub async fn send_response_classified(
        &self,
        transaction_id: &TransactionKey,
        response: Response,
    ) -> Result<FinalResponseCompletionDisposition, ExactResponseSendError> {
        if !transaction_id.is_server() {
            return Err(ExactResponseSendError {
                source: ApiError::Protocol {
                    message: "Classified exact response requires a server transaction".to_string(),
                },
                disposition: FinalResponseCompletionDisposition::ZeroWireRetryable,
            });
        }
        if !(200..=699).contains(&response.status_code()) {
            return Err(ExactResponseSendError {
                source: ApiError::Protocol {
                    message: "Classified exact-response completion requires a final SIP status"
                        .to_string(),
                },
                disposition: FinalResponseCompletionDisposition::ZeroWireRetryable,
            });
        }

        self.manager
            .core()
            .send_exact_final_response_classified(transaction_id, response)
            .await
            .map_err(|error| ExactResponseSendError {
                source: ApiError::from(error.source),
                disposition: error.disposition,
            })
    }

    /// Build and send a simple final response through the same exact
    /// transaction-owned completion generation as [`Self::send_response_classified`].
    #[doc(hidden)]
    pub async fn send_status_response_classified(
        &self,
        transaction_id: &TransactionKey,
        status_code: StatusCode,
        body: Option<String>,
    ) -> Result<FinalResponseCompletionDisposition, ExactResponseSendError> {
        if !transaction_id.is_server() || !(200..=699).contains(&status_code.as_u16()) {
            return Err(ExactResponseSendError {
                source: ApiError::Protocol {
                    message: "Classified exact response requires a final server transaction"
                        .to_string(),
                },
                disposition: FinalResponseCompletionDisposition::ZeroWireRetryable,
            });
        }
        let response = match self.build_response(transaction_id, status_code, body).await {
            Ok(response) => response,
            Err(error) => {
                return self
                    .classify_exact_final_response_result(transaction_id, Err(error))
                    .await;
            }
        };
        self.send_response_classified(transaction_id, response)
            .await
    }

    /// Retire the dialog's pending-response pointer after an exact final
    /// response reached a terminal first-write disposition.
    ///
    /// This internal cross-crate hook deliberately leaves the completed
    /// server transaction and its dialog ownership indexes intact for RFC
    /// retransmission handling. Callers must invoke it only after written or
    /// wire-unknown completion; a proven zero-wire response still owns a safe
    /// retry and therefore keeps the pointer.
    #[doc(hidden)]
    pub fn retire_terminal_response_pending_index(
        &self,
        transaction_id: &TransactionKey,
    ) -> ApiResult<()> {
        if !transaction_id.is_server() {
            return Err(ApiError::Protocol {
                message: "Terminal response retirement requires a server transaction".to_string(),
            });
        }
        let core = self.manager.core();
        let dialog_id = core
            .find_dialog_for_transaction(transaction_id)
            .ok()
            .filter(|dialog_id| {
                core.pending_response_transaction_by_dialog
                    .get(dialog_id)
                    .is_some_and(|pending| pending.value() == transaction_id)
            })
            .or_else(|| {
                core.pending_response_transaction_by_dialog
                    .iter()
                    .find_map(|entry| {
                        (entry.value() == transaction_id).then(|| entry.key().clone())
                    })
            });
        if let Some(dialog_id) = dialog_id {
            core.clear_pending_response_transaction(&dialog_id, transaction_id);
        }
        Ok(())
    }

    async fn classify_exact_final_response_result(
        &self,
        transaction_id: &TransactionKey,
        result: ApiResult<()>,
    ) -> Result<FinalResponseCompletionDisposition, ExactResponseSendError> {
        match result {
            Ok(()) => Ok(FinalResponseCompletionDisposition::WrittenSuccessTerminal),
            Err(source) => {
                let disposition = self
                    .manager
                    .core()
                    .transaction_manager()
                    .classify_final_response_completion(transaction_id)
                    .await;
                if disposition == FinalResponseCompletionDisposition::WrittenSuccessTerminal {
                    Ok(disposition)
                } else {
                    Err(ExactResponseSendError {
                        source,
                        disposition,
                    })
                }
            }
        }
    }

    /// Build a response for a transaction
    ///
    /// Constructs a properly formatted SIP response.
    ///
    /// # Arguments
    /// * `transaction_id` - Transaction to respond to
    /// * `status_code` - HTTP-style status code
    /// * `body` - Optional response body
    ///
    /// # Returns
    /// Constructed response ready to send
    pub async fn build_response(
        &self,
        transaction_id: &TransactionKey,
        status_code: StatusCode,
        body: Option<String>,
    ) -> ApiResult<Response> {
        self.manager
            .build_response(transaction_id, status_code, body)
            .await
    }

    /// Send a status response (convenience method)
    ///
    /// Builds and sends a simple status response.
    ///
    /// # Arguments
    /// * `transaction_id` - Transaction to respond to
    /// * `status_code` - Status code to send
    /// * `reason` - Optional reason phrase
    pub async fn send_status_response(
        &self,
        transaction_id: &TransactionKey,
        status_code: StatusCode,
        reason: Option<String>,
    ) -> ApiResult<()> {
        self.manager
            .send_status_response(transaction_id, status_code, reason)
            .await
    }

    /// Send a REGISTER response through its exact inbound server transaction.
    /// REGISTER is transaction-oriented and has no dialog session mapping, so
    /// higher layers use this direct API instead of a coordination-event bus.
    #[allow(clippy::too_many_arguments)]
    pub async fn send_register_response_with_extras(
        &self,
        transaction_id: &TransactionKey,
        status_code: u16,
        reason: &str,
        www_authenticate: Option<&str>,
        contact: Option<&str>,
        expires: Option<u32>,
        min_expires: Option<u32>,
        service_route: &[String],
        path_echo: bool,
        associated_uri: &[String],
        extra_headers: &[(String, String)],
    ) -> ApiResult<()> {
        self.manager
            .core()
            .send_register_response_with_extras(
                transaction_id,
                status_code,
                reason,
                www_authenticate,
                contact,
                expires,
                min_expires,
                service_route,
                path_echo,
                associated_uri,
                extra_headers,
            )
            .await
            .map_err(Into::into)
    }

    /// Send a final REGISTER response through the exact server transaction
    /// and preserve transaction-core's authoritative first-write outcome.
    ///
    /// REGISTER has no dialog/session lookup. A cancelled or replaced waiter
    /// can therefore query the same transaction-owned response generation;
    /// only a proven zero-wire result permits one lower-layer fallback.
    #[doc(hidden)]
    #[allow(clippy::too_many_arguments)]
    pub async fn send_register_response_with_extras_classified(
        &self,
        transaction_id: &TransactionKey,
        status_code: u16,
        reason: &str,
        www_authenticate: Option<&str>,
        contact: Option<&str>,
        expires: Option<u32>,
        min_expires: Option<u32>,
        service_route: &[String],
        path_echo: bool,
        associated_uri: &[String],
        extra_headers: &[(String, String)],
    ) -> Result<FinalResponseCompletionDisposition, ExactResponseSendError> {
        if !transaction_id.is_server()
            || transaction_id.method() != &Method::Register
            || !(200..=699).contains(&status_code)
        {
            return Err(ExactResponseSendError {
                source: ApiError::Protocol {
                    message:
                        "Classified REGISTER response requires a final REGISTER server transaction"
                            .to_string(),
                },
                disposition: FinalResponseCompletionDisposition::ZeroWireRetryable,
            });
        }

        let response = self
            .manager
            .core()
            .build_register_response_with_extras(
                transaction_id,
                status_code,
                reason,
                www_authenticate,
                contact,
                expires,
                min_expires,
                service_route,
                path_echo,
                associated_uri,
                extra_headers,
            )
            .await
            .map_err(|error| ExactResponseSendError {
                source: error.into(),
                disposition: FinalResponseCompletionDisposition::ZeroWireRetryable,
            })?;
        self.send_response_classified(transaction_id, response)
            .await
    }

    /// Retained compatibility signature for session-scoped redirects.
    ///
    /// A session identifier is not response authority. This facade therefore
    /// fails closed; callers must use an exact inbound server transaction.
    pub async fn send_redirect_response_for_session(
        &self,
        session_id: &str,
        status_code: u16,
        contacts: Vec<String>,
    ) -> ApiResult<()> {
        self.send_redirect_response_with_extras_for_session(
            session_id,
            status_code,
            contacts,
            Vec::new(),
        )
        .await
    }

    /// Retained compatibility signature for session-scoped redirects with
    /// application headers. It fails closed without an exact transaction.
    pub async fn send_redirect_response_with_extras_for_session(
        &self,
        _session_id: &str,
        _status_code: u16,
        _contacts: Vec<String>,
        _extra_headers: Vec<rvoip_sip_core::types::TypedHeader>,
    ) -> ApiResult<()> {
        Err(ApiError::Protocol {
            message: "Session-scoped redirect response requires an exact inbound transaction"
                .to_string(),
        })
    }

    /// Retained compatibility signature for a session-scoped response with
    /// application headers. It fails closed because neither a session nor a
    /// dialog can select among concurrent server transactions safely.
    pub async fn send_response_with_extras_for_session(
        &self,
        session_id: &str,
        status_code: u16,
        body: Option<String>,
        extra_headers: Vec<rvoip_sip_core::types::TypedHeader>,
    ) -> ApiResult<()> {
        self.send_response_for_session_inner(session_id, status_code, body, extra_headers)
            .await
    }

    pub async fn send_response_for_session(
        &self,
        session_id: &str,
        status_code: u16,
        body: Option<String>,
    ) -> ApiResult<()> {
        self.send_response_for_session_inner(session_id, status_code, body, Vec::new())
            .await
    }

    /// Send a response for a session using a known server transaction.
    ///
    /// This is the hot-path variant used when session-core already captured the
    /// inbound INVITE transaction while constructing the UAS session. It avoids
    /// scanning dialog-core's transaction indexes before sending the response.
    pub async fn send_response_for_session_transaction(
        &self,
        session_id: &str,
        transaction_id: &TransactionKey,
        status_code: u16,
        body: Option<String>,
    ) -> ApiResult<()> {
        self.send_response_with_extras_for_session_transaction(
            session_id,
            transaction_id,
            status_code,
            body,
            Vec::new(),
        )
        .await
    }

    /// Send the SDP-bearing ACK for an offerless initial INVITE, after
    /// revalidating that the exact client transaction belongs to the session.
    pub async fn send_delayed_offer_ack_for_session_transaction(
        &self,
        session_id: &str,
        transaction_id: &TransactionKey,
        response: &Response,
        sdp_answer: &str,
    ) -> ApiResult<()> {
        if transaction_id.is_server()
            || transaction_id.method() != &Method::Invite
            || !response.status().is_success()
            || TransactionKey::from_response(response).as_ref() != Some(transaction_id)
        {
            return Err(ApiError::Protocol {
                message: "Delayed-offer ACK requires the exact successful client INVITE response"
                    .to_string(),
            });
        }
        let dialog_id = self
            .manager
            .core()
            .session_to_dialog
            .get(session_id)
            .map(|entry| entry.value().clone())
            .ok_or_else(|| ApiError::Dialog {
                message: format!("No dialog found for session {session_id}"),
            })?;
        let transaction_dialog = self
            .manager
            .core()
            .find_dialog_for_transaction(transaction_id)
            .map_err(|_| ApiError::Dialog {
                message: "Delayed-offer ACK transaction is not owned by the session dialog"
                    .to_string(),
            })?;
        if transaction_dialog != dialog_id {
            return Err(ApiError::Dialog {
                message: "Delayed-offer ACK transaction is not owned by the session dialog"
                    .to_string(),
            });
        }
        self.manager
            .core()
            .transaction_manager()
            .send_ack_for_2xx_with_sdp(transaction_id, response, sdp_answer)
            .await
            .map_err(|_| ApiError::Dialog {
                message: "Delayed-offer ACK transport write failed".to_string(),
            })
    }

    /// Send a bodyless ACK for an exact successful INVITE response owned by
    /// this session dialog.
    pub async fn send_invite_2xx_ack_for_session_transaction(
        &self,
        session_id: &str,
        transaction_id: &TransactionKey,
        response: &Response,
    ) -> ApiResult<()> {
        if transaction_id.is_server()
            || transaction_id.method() != &Method::Invite
            || !response.status().is_success()
            || TransactionKey::from_response(response).as_ref() != Some(transaction_id)
        {
            return Err(ApiError::Protocol {
                message: "INVITE 2xx ACK requires the exact successful client transaction response"
                    .to_string(),
            });
        }
        let dialog_id = self
            .manager
            .core()
            .session_to_dialog
            .get(session_id)
            .map(|entry| entry.value().clone())
            .ok_or_else(|| ApiError::Dialog {
                message: format!("No dialog found for session {session_id}"),
            })?;
        let transaction_dialog = self
            .manager
            .core()
            .find_dialog_for_transaction(transaction_id)
            .map_err(|_| ApiError::Dialog {
                message: "INVITE 2xx ACK transaction is not owned by the session dialog"
                    .to_string(),
            })?;
        if transaction_dialog != dialog_id {
            return Err(ApiError::Dialog {
                message: "INVITE 2xx ACK transaction is not owned by the session dialog"
                    .to_string(),
            });
        }
        self.manager
            .core()
            .transaction_manager()
            .send_ack_for_2xx(transaction_id, response)
            .await
            .map_err(|_| ApiError::Dialog {
                message: "INVITE 2xx ACK transport write failed".to_string(),
            })
    }

    pub async fn send_response_with_extras_for_session_transaction(
        &self,
        session_id: &str,
        transaction_id: &TransactionKey,
        status_code: u16,
        body: Option<String>,
        extra_headers: Vec<rvoip_sip_core::types::TypedHeader>,
    ) -> ApiResult<()> {
        let dialog_id = self
            .manager
            .core()
            .session_to_dialog
            .get(session_id)
            .ok_or_else(|| {
                error!("No dialog found for session {}", session_id);
                ApiError::Dialog {
                    message: format!("No dialog found for session {}", session_id),
                }
            })?
            .clone();

        // The caller supplies both a session and an exact transaction. Both
        // must resolve to the same dialog; method/direction alone is not
        // sufficient because a foreign server transaction could otherwise
        // author a response on another tenant's call.
        let transaction_dialog = self
            .manager
            .core()
            .find_dialog_for_transaction(transaction_id)
            .map_err(|_| ApiError::Dialog {
                message: "Exact response transaction is not owned by the session dialog"
                    .to_string(),
            })?;
        if transaction_dialog != dialog_id {
            return Err(ApiError::Dialog {
                message: "Exact response transaction is not owned by the session dialog"
                    .to_string(),
            });
        }

        self.send_response_for_known_transaction(
            session_id,
            &dialog_id,
            transaction_id,
            status_code,
            body,
            extra_headers,
        )
        .await
    }

    /// Send an exact final response and classify the authoritative transport
    /// completion. This is the cancellation-recovery surface for higher layers:
    /// a replacement waiter can observe a response already owned by the runner
    /// without authoring a duplicate final response.
    pub async fn send_response_with_extras_for_session_transaction_classified(
        &self,
        session_id: &str,
        transaction_id: &TransactionKey,
        status_code: u16,
        body: Option<String>,
        extra_headers: Vec<rvoip_sip_core::types::TypedHeader>,
    ) -> Result<FinalResponseCompletionDisposition, ExactResponseSendError> {
        if !(200..=699).contains(&status_code) {
            return Err(ExactResponseSendError {
                source: ApiError::Protocol {
                    message: "Classified exact-response completion requires a final SIP status"
                        .to_string(),
                },
                disposition: FinalResponseCompletionDisposition::ZeroWireRetryable,
            });
        }

        // Do not consult transport completion for a capability that fails the
        // session/transaction ownership check. Otherwise a foreign caller
        // could turn its authorization failure into apparent success merely
        // because the target transaction had already written a final response.
        let dialog_id = self
            .manager
            .core()
            .session_to_dialog
            .get(session_id)
            .map(|entry| entry.value().clone())
            .ok_or_else(|| ExactResponseSendError {
                source: ApiError::Dialog {
                    message: format!("No dialog found for session {session_id}"),
                },
                disposition: FinalResponseCompletionDisposition::ZeroWireRetryable,
            })?;
        let transaction_dialog = self
            .manager
            .core()
            .find_dialog_for_transaction(transaction_id)
            .map_err(|_| ExactResponseSendError {
                source: ApiError::Dialog {
                    message: "Exact response transaction is not owned by the session dialog"
                        .to_string(),
                },
                disposition: FinalResponseCompletionDisposition::ZeroWireRetryable,
            })?;
        if transaction_dialog != dialog_id {
            return Err(ExactResponseSendError {
                source: ApiError::Dialog {
                    message: "Exact response transaction is not owned by the session dialog"
                        .to_string(),
                },
                disposition: FinalResponseCompletionDisposition::ZeroWireRetryable,
            });
        }

        let result = self
            .send_response_with_extras_for_session_transaction(
                session_id,
                transaction_id,
                status_code,
                body,
                extra_headers,
            )
            .await;
        // The caller may have replaced a cancelled waiter after the runner
        // accepted the original operation. The shared classifier observes the
        // same exact generation's first-write receipt.
        let completion = self
            .classify_exact_final_response_result(transaction_id, result)
            .await;
        let terminal = match &completion {
            Ok(FinalResponseCompletionDisposition::WrittenSuccessTerminal)
            | Ok(FinalResponseCompletionDisposition::WireUnknownErrorTerminal) => true,
            Err(error) => {
                error.disposition == FinalResponseCompletionDisposition::WireUnknownErrorTerminal
            }
            Ok(FinalResponseCompletionDisposition::ZeroWireRetryable) => false,
        };
        if terminal {
            self.manager
                .core()
                .clear_pending_response_transaction(&dialog_id, transaction_id);
        }
        completion
    }

    pub async fn send_response_for_session_transaction_classified(
        &self,
        session_id: &str,
        transaction_id: &TransactionKey,
        status_code: u16,
        body: Option<String>,
    ) -> Result<FinalResponseCompletionDisposition, ExactResponseSendError> {
        self.send_response_with_extras_for_session_transaction_classified(
            session_id,
            transaction_id,
            status_code,
            body,
            Vec::new(),
        )
        .await
    }

    /// Internal implementation backing both the legacy
    /// `send_response_for_session` and the new
    /// `send_response_with_extras_for_session`.
    async fn send_response_for_session_inner(
        &self,
        _session_id: &str,
        _status_code: u16,
        _body: Option<String>,
        _extra_headers: Vec<rvoip_sip_core::types::TypedHeader>,
    ) -> ApiResult<()> {
        Err(ApiError::Protocol {
            message: "Session-scoped response requires an exact inbound transaction".to_string(),
        })
    }

    async fn send_response_for_known_transaction(
        &self,
        session_id: &str,
        dialog_id: &DialogId,
        transaction_id: &TransactionKey,
        status_code: u16,
        body: Option<String>,
        extra_headers: Vec<rvoip_sip_core::types::TypedHeader>,
    ) -> ApiResult<()> {
        debug!(
            "Sending {} response for session {} via exact dialog transaction",
            status_code, session_id
        );
        self.manager
            .core()
            .send_known_transaction_response(
                dialog_id,
                transaction_id,
                status_code,
                None,
                body.as_deref(),
                &extra_headers,
                None,
            )
            .await
            .map_err(ApiError::from)
    }

    // ========================================
    // SIP METHOD HELPERS (ALL MODES)
    // ========================================

    /// Send REGISTER request for SIP registration
    ///
    /// Note: REGISTER is a non-dialog request, so it doesn't use a dialog_id.
    /// This method sends a REGISTER request directly via the transaction manager.
    ///
    /// # Arguments
    /// * `registrar_uri` - URI of the registrar (e.g., "sip:registrar.example.com")
    /// * `from_uri` - From URI (e.g., "sip:user@example.com")
    /// * `contact_uri` - Contact URI (e.g., "sip:user@192.168.1.100:5060")
    /// * `expires` - Registration expiry in seconds
    /// * `authorization` - Optional Authorization header value for digest auth
    /// Send REGISTER request for SIP registration
    ///
    /// Note: REGISTER is a non-dialog request, so it doesn't use a dialog_id.
    /// This method sends a REGISTER request directly via the transaction manager
    /// and waits for the response (including 401 auth challenges).
    ///
    /// # Arguments
    /// * `registrar_uri` - URI of the registrar (e.g., "sip:registrar.example.com")
    /// * `from_uri` - From URI (e.g., "sip:user@example.com")
    /// * `contact_uri` - Contact URI (e.g., "sip:user@192.168.1.100:5060")
    /// * `expires` - Registration expiry in seconds
    /// * `authorization` - Optional Authorization header value for digest auth
    ///
    /// # Returns
    /// The SIP response (200 OK, 401 Unauthorized, etc.)
    /// Snapshot of the most-recently-discovered public address, learned
    /// from RFC 3581 `received=`/`rport=` echoed back on inbound
    /// responses. Returns `None` until at least one qualifying
    /// response arrives. Useful for rewriting outbound `Contact:`
    /// headers in RE-registration / re-INVITE flows so a registrar's
    /// binding stays reachable through NAT (RFC 5626 §5).
    pub async fn discovered_public_addr(&self) -> Option<SocketAddr> {
        self.manager.core().discovered_public_addr().await
    }

    /// Record the RFC 7118 §5 sent-by host of the outbound-only WebSocket
    /// client transport, so requests planned onto it carry that host in
    /// their top Via from the start. Set once at startup.
    #[doc(hidden)]
    pub fn set_websocket_client_sent_by(
        &self,
        transport: rvoip_sip_transport::transport::TransportType,
        host: &str,
    ) -> bool {
        self.manager
            .core()
            .set_websocket_client_sent_by(transport, host)
    }

    /// Snapshot of the registrar-provided Service-Route (RFC 3608) for
    /// the given AoR, learned from a previous REGISTER 2xx. Callers
    /// that originate out-of-dialog requests within the registration
    /// binding SHOULD pre-load these URIs as Route headers, in order.
    ///
    /// Returns `None` if no REGISTER 2xx has been observed for this AoR
    /// yet. Returns `Some(empty vec)` if a 2xx was observed but the
    /// registrar set no Service-Route — callers should not pre-load a
    /// Route in that case.
    pub async fn service_route_for_aor(
        &self,
        aor: &str,
    ) -> Option<Vec<rvoip_sip_core::types::uri::Uri>> {
        self.manager.core().service_route_for_aor(aor).await
    }

    /// Snapshot of the registrar-assigned GRUU URIs (RFC 5627 §5.3)
    /// for the given AoR, learned from the echoed Contact on a previous
    /// REGISTER 2xx. UAs that want to advertise a stable identity to
    /// peers should populate Contact with `pub_gruu` (or, for privacy,
    /// `temp_gruu`) on outbound out-of-dialog requests.
    ///
    /// Returns `None` if no REGISTER 2xx with GRUU has been observed
    /// for this AoR. The two fields of the returned struct are
    /// independent — a registrar may assign only `pub_gruu` or only
    /// `temp_gruu`.
    pub async fn gruu_for_aor(
        &self,
        aor: &str,
    ) -> Option<rvoip_sip_core::types::outbound::GruuContactParams> {
        self.manager.core().gruu_for_aor(aor).await
    }

    /// Whether at least one RFC 5626 outbound-flow monitor is active for an AoR.
    pub fn outbound_flow_active_for_aor(&self, aor: &str) -> bool {
        self.manager.core().outbound_flow_active_for_aor(aor)
    }

    pub async fn send_register(
        &self,
        registrar_uri: &str,
        from_uri: &str,
        contact_uri: &str,
        expires: u32,
        authorization: Option<String>,
    ) -> ApiResult<Response> {
        self.send_register_with_options(RegisterRequestOptions {
            registrar_uri: registrar_uri.to_string(),
            aor_uri: from_uri.to_string(),
            contact_uri: contact_uri.to_string(),
            expires,
            authorization,
            proxy_authorization: None,
            call_id: None,
            cseq: None,
            outbound_contact: None,
            outbound_proxy_uri: None,
            extra_headers: Vec::new(),
            refresh: false,
        })
        .await
    }

    /// Send REGISTER with RFC 5626 SIP Outbound Contact parameters.
    ///
    /// Attaches `+sip.instance="<urn>"` and `reg-id=N` Contact-header
    /// parameters and adds the `;ob` URI flag to the Contact URI. Use this
    /// variant when the registrar / carrier expects RFC 5626 Outbound
    /// semantics (most modern carrier infrastructure does).
    ///
    /// Semantically equivalent to [`Self::send_register`] for request
    /// routing; the only difference is the Contact header's shape.
    pub async fn send_register_with_outbound_contact(
        &self,
        registrar_uri: &str,
        from_uri: &str,
        contact_uri: &str,
        outbound_params: &rvoip_sip_core::types::outbound::OutboundContactParams,
        expires: u32,
        authorization: Option<String>,
    ) -> ApiResult<Response> {
        self.send_register_with_options(RegisterRequestOptions {
            registrar_uri: registrar_uri.to_string(),
            aor_uri: from_uri.to_string(),
            contact_uri: contact_uri.to_string(),
            expires,
            authorization,
            proxy_authorization: None,
            call_id: None,
            cseq: None,
            outbound_contact: Some(outbound_params.clone()),
            outbound_proxy_uri: None,
            extra_headers: Vec::new(),
            refresh: false,
        })
        .await
    }

    pub async fn send_register_with_options(
        &self,
        options: RegisterRequestOptions,
    ) -> ApiResult<Response> {
        self.send_register_with_options_and_route(options)
            .await
            .map(|(response, _route)| response)
    }

    /// Send REGISTER and retain the exact transport route selected for the
    /// transaction. Callers that bind RFC 5626 or symmetric keep-alives to the
    /// registered flow must use this result instead of reconstructing a route
    /// from the registrar's socket address.
    pub async fn send_register_with_options_and_route(
        &self,
        options: RegisterRequestOptions,
    ) -> ApiResult<(Response, rvoip_sip_transport::TransportRoute)> {
        self.send_register_classified(options)
            .await
            .map_err(ApiError::from)
    }

    /// Send REGISTER like
    /// [`send_register_with_options_and_route`](Self::send_register_with_options_and_route),
    /// and on failure report the stage that failed as a typed
    /// [`RegisterDispatchKind`]. The error converts into the same
    /// [`ApiError`] the untyped method returns.
    pub async fn send_register_classified(
        &self,
        options: RegisterRequestOptions,
    ) -> Result<(Response, rvoip_sip_transport::TransportRoute), RegisterDispatchError> {
        use RegisterDispatchKind as Kind;
        let fail = |kind: Kind, error: ApiError| RegisterDispatchError::new(kind, error);

        use crate::transaction::client::builders::RegisterBuilder;
        use rvoip_sip_core::types::header::HeaderName;

        // SIP_API_DESIGN_2 §7.1 — `options.refresh` distinguishes the
        // initial REGISTER from an in-dialog refresh per RFC 3261
        // §10.2.4. A refresh MUST reuse the original Call-ID and bump
        // CSeq; we treat missing identifiers on a refresh as an
        // error so the caller can't accidentally start a fresh
        // registration triple under the refresh banner.
        if options.refresh {
            if options.call_id.is_none() {
                return Err(fail(
                    Kind::RequestBuildFailed,
                    ApiError::protocol(
                        "RegisterRequestOptions { refresh: true } requires call_id to be \
                         set (RFC 3261 §10.2.4 — refresh REGISTER reuses the original Call-ID)",
                    ),
                ));
            }
            if options.cseq.is_none() {
                return Err(fail(
                    Kind::RequestBuildFailed,
                    ApiError::protocol(
                        "RegisterRequestOptions { refresh: true } requires cseq to be set \
                         (the caller is responsible for bumping the original registration's CSeq)",
                    ),
                ));
            }
        }
        let cseq = options.cseq.unwrap_or(1);

        debug!(
            "Building REGISTER request (refresh={}, expires={}, cseq={}, auth={}, proxy_auth={}, outbound={}, outbound_proxy={})",
            options.refresh,
            options.expires,
            cseq,
            options.authorization.is_some(),
            options.proxy_authorization.is_some(),
            options.outbound_contact.is_some(),
            options.outbound_proxy_uri.is_some()
        );

        let registrar = options
            .registrar_uri
            .parse::<rvoip_sip_core::Uri>()
            .map_err(|_error| {
                fail(
                    Kind::RequestBuildFailed,
                    ApiError::protocol("Invalid REGISTER registrar URI"),
                )
            })?;
        let destination_uri = options.outbound_proxy_uri.as_ref().unwrap_or(&registrar);
        let local_addr = self.manager.core().local_address_for_uri(destination_uri);

        let mut builder = RegisterBuilder::new()
            .registrar(&options.registrar_uri)
            .aor(&options.aor_uri)
            .user_info(&options.aor_uri, "")
            .contact(&options.contact_uri)
            .local_address(local_addr)
            .expires(options.expires)
            .cseq(cseq);

        if let Some(call_id) = &options.call_id {
            builder = builder.call_id(call_id);
        }

        if let Some(params) = &options.outbound_contact {
            let contact =
                build_outbound_contact(&options.contact_uri, params).map_err(|_error| {
                    fail(
                        Kind::RequestBuildFailed,
                        ApiError::protocol("Invalid outbound Contact URI"),
                    )
                })?;
            builder = builder.contact_header(contact);
        }

        if let Some(proxy_uri) = &options.outbound_proxy_uri {
            use rvoip_sip_core::types::{route::Route, TypedHeader};
            builder = builder.header(TypedHeader::Route(Route::with_uri(proxy_uri.clone())));
        }

        if let Some(auth) = options.authorization {
            let authorization = rvoip_sip_core::validation::validated_authorization_header(
                HeaderName::Authorization,
                auth,
            )
            .map_err(|_| {
                fail(
                    Kind::RequestBuildFailed,
                    ApiError::protocol("REGISTER Authorization failed wire-safety validation"),
                )
            })?;
            builder = builder.header(authorization);
            debug!("Added Authorization header to REGISTER");
        }

        if let Some(auth) = options.proxy_authorization {
            let authorization = rvoip_sip_core::validation::validated_authorization_header(
                HeaderName::ProxyAuthorization,
                auth,
            )
            .map_err(|_| {
                fail(
                    Kind::RequestBuildFailed,
                    ApiError::protocol(
                        "REGISTER Proxy-Authorization failed wire-safety validation",
                    ),
                )
            })?;
            builder = builder.header(authorization);
            debug!("Added Proxy-Authorization header to REGISTER");
        }

        // SIP_API_DESIGN_2 §5.2 — application-staged extras ride after
        // the stack-managed prefix (Call-ID, CSeq, Via, Max-Forwards,
        // Authorization/Contact dedicated setters).
        for hdr in &options.extra_headers {
            builder = builder.header(hdr.clone());
        }

        let request = builder.build().map_err(|_error| {
            fail(
                Kind::RequestBuildFailed,
                ApiError::protocol("Failed to build REGISTER request"),
            )
        })?;

        let destination = self
            .manager
            .inner_manager()
            .resolve_uri_to_socketaddr(destination_uri)
            .await
            .ok_or_else(|| {
                fail(
                    Kind::DestinationUnresolved,
                    ApiError::protocol("Failed to resolve REGISTER destination URI"),
                )
            })?;

        debug!("Sending REGISTER to {}", destination);

        let (response, route) = self
            .send_non_dialog_request_classified(
                request,
                destination,
                std::time::Duration::from_secs(32),
            )
            .await
            .map_err(|(kind, error)| fail(kind, error))?;

        debug!("Received REGISTER response: {}", response.status_code());
        Ok((response, route))
    }

    /// Out-of-dialog SUBSCRIBE with application-staged `extra_headers`
    /// appended after the stack-managed slice. See SIP_API_DESIGN_2
    /// §5.2.
    #[allow(clippy::too_many_arguments)]
    pub async fn send_subscribe_out_of_dialog_with_extras(
        &self,
        target_uri: &str,
        from_uri: &str,
        contact_uri: &str,
        event_package: &str,
        expires: u32,
        accept: Option<String>,
        authorization: Option<String>,
        cseq: u32,
        call_id: Option<String>,
        from_tag: Option<String>,
        extra_headers: Vec<TypedHeader>,
    ) -> ApiResult<Response> {
        let dest_uri = target_uri
            .parse::<rvoip_sip_core::Uri>()
            .map_err(|_error| ApiError::protocol("Invalid SUBSCRIBE target URI"))?;
        let local_addr = self.manager.core().local_address_for_uri(&dest_uri);
        let extras_opt = if extra_headers.is_empty() {
            None
        } else {
            Some(extra_headers)
        };
        let request = crate::transaction::dialog::subscribe_out_of_dialog_with_extras(
            target_uri,
            from_uri,
            contact_uri,
            event_package,
            expires,
            accept,
            authorization,
            cseq,
            call_id,
            from_tag,
            local_addr,
            extras_opt,
        )
        .map_err(|_error| ApiError::protocol("Failed to build SUBSCRIBE request"))?;

        let destination = self
            .manager
            .inner_manager()
            .resolve_uri_to_socketaddr(&dest_uri)
            .await
            .ok_or_else(|| ApiError::protocol("Failed to resolve SUBSCRIBE target URI"))?;

        self.send_non_dialog_request(request, destination, std::time::Duration::from_secs(30))
            .await
    }

    /// Out-of-dialog MESSAGE with caller-chosen Content-Type and
    /// application-staged `extra_headers` appended after the
    /// stack-managed slice. See SIP_API_DESIGN_2 §5.2.
    #[allow(clippy::too_many_arguments)]
    pub async fn send_message_out_of_dialog_with_extras(
        &self,
        target_uri: &str,
        from_uri: &str,
        body: String,
        content_type: Option<String>,
        authorization: Option<String>,
        cseq: u32,
        call_id: Option<String>,
        from_tag: Option<String>,
        extra_headers: Vec<TypedHeader>,
    ) -> ApiResult<Response> {
        self.send_message_out_of_dialog_with_extras_classified(
            target_uri,
            from_uri,
            body,
            content_type,
            authorization,
            cseq,
            call_id,
            from_tag,
            extra_headers,
        )
        .await
        .map_err(ApiError::from)
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_message_out_of_dialog_with_extras_classified(
        &self,
        target_uri: &str,
        from_uri: &str,
        body: String,
        content_type: Option<String>,
        authorization: Option<String>,
        cseq: u32,
        call_id: Option<String>,
        from_tag: Option<String>,
        extra_headers: Vec<TypedHeader>,
    ) -> Result<Response, RequestDispatchError> {
        let fail = |kind: RequestDispatchKind, error: ApiError| {
            RequestDispatchError::new(Method::Message, kind, error)
        };
        let dest_uri = target_uri
            .parse::<rvoip_sip_core::Uri>()
            .map_err(|_error| {
                fail(
                    RequestDispatchKind::RequestBuildFailed,
                    ApiError::protocol("Invalid MESSAGE target URI"),
                )
            })?;
        let local_addr = self.manager.core().local_address_for_uri(&dest_uri);
        let extras_opt = if extra_headers.is_empty() {
            None
        } else {
            Some(extra_headers)
        };
        let request = crate::transaction::dialog::message_out_of_dialog_with_extras(
            target_uri,
            from_uri,
            body,
            cseq,
            local_addr,
            content_type,
            authorization,
            call_id,
            from_tag,
            extras_opt,
        )
        .map_err(|_error| {
            fail(
                RequestDispatchKind::RequestBuildFailed,
                ApiError::protocol("Failed to build MESSAGE request"),
            )
        })?;

        let destination = self
            .manager
            .inner_manager()
            .resolve_uri_to_socketaddr(&dest_uri)
            .await
            .ok_or_else(|| {
                fail(
                    RequestDispatchKind::DestinationUnresolved,
                    ApiError::protocol("Failed to resolve MESSAGE target URI"),
                )
            })?;

        self.send_non_dialog_request_classified(
            request,
            destination,
            std::time::Duration::from_secs(10),
        )
        .await
        .map(|(response, _route)| response)
        .map_err(|(kind, error)| fail(RequestDispatchKind::from_register_kind(kind), error))
    }

    /// Send NOTIFY for REFER implicit subscription (RFC 3515)
    pub async fn send_refer_notify(
        &self,
        dialog_id: &DialogId,
        status_code: u16,
        reason: &str,
    ) -> ApiResult<TransactionKey> {
        self.manager
            .send_refer_notify(dialog_id, status_code, reason)
            .await
    }

    /// Send PRACK for a reliable provisional response (RFC 3262).
    pub async fn send_prack(&self, dialog_id: &DialogId, rseq: u32) -> ApiResult<TransactionKey> {
        self.manager.send_prack(dialog_id, rseq).await
    }

    /// REFER with full options (replaces / referred-by / target-dialog).
    ///
    /// `opts.extra_headers` is threaded through the request builder
    /// after the stack-managed slice so applications can attach
    /// arbitrary headers (X-*, Diversion, History-Info, …) without
    /// the dialog stack interfering with Call-ID/CSeq/Via.
    pub async fn send_refer_with_options(
        &self,
        dialog_id: &DialogId,
        opts: ReferRequestOptions,
    ) -> ApiResult<TransactionKey> {
        self.send_refer_with_options_classified(dialog_id, opts)
            .await
            .map_err(ApiError::from)
    }

    /// [`send_refer_with_options`](Self::send_refer_with_options)
    /// reporting a failure's stage as a typed [`RequestDispatchKind`].
    /// The error converts into the same [`ApiError`] the untyped method
    /// returns.
    pub async fn send_refer_with_options_classified(
        &self,
        dialog_id: &DialogId,
        opts: ReferRequestOptions,
    ) -> Result<TransactionKey, RequestDispatchError> {
        use rvoip_sip_core::types::header::{HeaderName, HeaderValue};
        use rvoip_sip_core::types::TypedHeader;

        // The body must remain single-line `Refer-To: <uri>\r\n`. The
        // downstream NOTIFY/REFER request builder extracts `target_uri`
        // from the body via a `trim_start_matches("Refer-To: ")` /
        // `trim_end_matches("\r\n")` shim
        // (`manager/transaction_integration.rs::send_request_in_dialog_with_extras`),
        // which can't survive any embedded newlines. RFC 3891 (Replaces),
        // RFC 3892 (Referred-By), and RFC 4538 (Target-Dialog) ride on
        // the request as real typed headers below — never as additional
        // body lines.
        let body = format!("Refer-To: {}\r\n", opts.refer_to);

        // RFC 3891 + 3892 + 4538 — typed headers added on the request
        // alongside any application extras.
        let mut extras: Vec<TypedHeader> = opts.extra_headers.clone();
        if let Some(rb) = &opts.referred_by {
            extras.push(TypedHeader::Other(
                HeaderName::Other("Referred-By".to_string()),
                HeaderValue::Raw(rb.clone().into_bytes()),
            ));
        }
        if let Some(rep) = &opts.replaces {
            extras.push(TypedHeader::Other(
                HeaderName::Other("Replaces".to_string()),
                HeaderValue::Raw(rep.clone().into_bytes()),
            ));
        }
        if let Some(td) = &opts.target_dialog {
            extras.push(TypedHeader::Other(
                HeaderName::Other("Target-Dialog".to_string()),
                HeaderValue::Raw(td.clone().into_bytes()),
            ));
        }

        self.manager
            .inner_manager()
            .send_request_in_dialog_with_extras(
                dialog_id,
                Method::Refer,
                Some(bytes::Bytes::from(body)),
                extras,
            )
            .await
            .map_err(|error| RequestDispatchError::from_dialog_error(Method::Refer, error))
    }

    /// NOTIFY with full options.
    ///
    /// Delegates an immutable method-specific snapshot to dialog-core so
    /// `content_type`, `subscription_id`, authorization headers and exact
    /// body bytes cannot drift across first-send/auth-retry attempts. The
    /// per-NOTIFY `;id=` parameter (RFC 6665 §4.5.2) never mutates the
    /// dialog's persistent event package.
    pub async fn send_notify_with_options(
        &self,
        dialog_id: &DialogId,
        opts: NotifyRequestOptions,
    ) -> ApiResult<TransactionKey> {
        self.send_notify_with_options_classified(dialog_id, opts)
            .await
            .map_err(ApiError::from)
    }

    /// [`send_notify_with_options`](Self::send_notify_with_options)
    /// reporting a failure's stage as a typed [`RequestDispatchKind`].
    /// The error converts into the same [`ApiError`] the untyped method
    /// returns.
    pub async fn send_notify_with_options_classified(
        &self,
        dialog_id: &DialogId,
        opts: NotifyRequestOptions,
    ) -> Result<TransactionKey, RequestDispatchError> {
        let subscription_state =
            (!opts.subscription_state.is_empty()).then_some(opts.subscription_state);
        self.manager
            .inner_manager()
            .send_notify_request_snapshot(
                dialog_id,
                crate::manager::transaction_integration::NotifyRequestSnapshot::exact(
                    opts.event,
                    subscription_state,
                    opts.content_type,
                    opts.body,
                    opts.subscription_id,
                    opts.extra_headers,
                ),
            )
            .await
            .map_err(|error| RequestDispatchError::from_dialog_error(Method::Notify, error))
    }

    /// INFO with full options through the canonical immutable INFO snapshot.
    pub async fn send_info_with_options(
        &self,
        dialog_id: &DialogId,
        opts: InfoRequestOptions,
    ) -> ApiResult<TransactionKey> {
        self.send_info_with_options_classified(dialog_id, opts)
            .await
            .map_err(ApiError::from)
    }

    /// [`send_info_with_options`](Self::send_info_with_options)
    /// reporting a failure's stage as a typed [`RequestDispatchKind`].
    /// The error converts into the same [`ApiError`] the untyped method
    /// returns.
    pub async fn send_info_with_options_classified(
        &self,
        dialog_id: &DialogId,
        opts: InfoRequestOptions,
    ) -> Result<TransactionKey, RequestDispatchError> {
        self.manager
            .inner_manager()
            .send_info_request_snapshot(
                dialog_id,
                crate::manager::transaction_integration::InfoRequestSnapshot::exact(
                    opts.content_type,
                    opts.body,
                    opts.extra_headers,
                ),
            )
            .await
            .map_err(|error| RequestDispatchError::from_dialog_error(Method::Info, error))
    }

    /// BYE with full options.
    ///
    /// When `opts.reason` is set, an RFC 3326 `Reason:` header is
    /// stamped alongside any application extras.
    pub async fn send_bye_with_options(
        &self,
        dialog_id: &DialogId,
        opts: ByeRequestOptions,
    ) -> ApiResult<TransactionKey> {
        self.send_bye_with_options_and_completion(dialog_id, opts)
            .await
            .map(|(transaction_id, _completion)| transaction_id)
    }

    /// [`send_bye_with_options`](Self::send_bye_with_options) reporting a
    /// failure's stage as a typed [`RequestDispatchKind`].
    pub async fn send_bye_with_options_classified(
        &self,
        dialog_id: &DialogId,
        opts: ByeRequestOptions,
    ) -> Result<TransactionKey, RequestDispatchError> {
        self.send_bye_with_options_and_completion_classified(dialog_id, opts)
            .await
            .map(|(transaction_id, _completion)| transaction_id)
    }

    /// BYE dispatch with the exact client-transaction completion authority.
    ///
    /// This additive protocol-owner API prevents teardown code from having to
    /// reacquire completion through a transaction key after the request has
    /// reached the wire and the runner may already have retired.
    #[doc(hidden)]
    pub async fn send_bye_with_options_and_completion(
        &self,
        dialog_id: &DialogId,
        opts: ByeRequestOptions,
    ) -> ApiResult<(
        TransactionKey,
        crate::transaction::ClientTransactionCompletionHandle,
    )> {
        self.send_bye_with_options_and_completion_classified(dialog_id, opts)
            .await
            .map_err(ApiError::from)
    }

    /// [`send_bye_with_options_and_completion`](Self::send_bye_with_options_and_completion)
    /// reporting a failure's stage as a typed [`RequestDispatchKind`].
    #[doc(hidden)]
    pub async fn send_bye_with_options_and_completion_classified(
        &self,
        dialog_id: &DialogId,
        opts: ByeRequestOptions,
    ) -> Result<
        (
            TransactionKey,
            crate::transaction::ClientTransactionCompletionHandle,
        ),
        RequestDispatchError,
    > {
        use rvoip_sip_core::types::reason::Reason;
        use rvoip_sip_core::types::TypedHeader;

        let mut extras: Vec<TypedHeader> = opts.extra_headers.clone();
        if let Some(reason_text) = opts.reason {
            // RFC 3326 — protocol="SIP", cause=200 is the conventional
            // pairing when the application supplies free-form text.
            let reason = Reason::new("SIP", 200u16, Some(reason_text));
            extras.push(TypedHeader::Reason(reason));
        }

        self.manager
            .inner_manager()
            .send_request_in_dialog_with_extras_and_completion(dialog_id, Method::Bye, None, extras)
            .await
            .map_err(|error| RequestDispatchError::from_dialog_error(Method::Bye, error))
    }

    /// CANCEL with full options.
    ///
    /// RFC 3261 §9.1 — CANCEL targets the most-recently-sent INVITE
    /// on the dialog. `opts.reason` rides as an RFC 3326 `Reason:`
    /// header alongside any application extras; both are appended to
    /// the CANCEL after the stack copies INVITE's mandatory headers.
    pub async fn send_cancel_with_options(
        &self,
        dialog_id: &DialogId,
        opts: CancelRequestOptions,
    ) -> ApiResult<TransactionKey> {
        use rvoip_sip_core::types::reason::Reason;
        use rvoip_sip_core::types::TypedHeader;

        let mut extras: Vec<TypedHeader> = opts.extra_headers.clone();
        if let Some(reason_text) = opts.reason {
            let reason = Reason::new("SIP", 200u16, Some(reason_text));
            extras.push(TypedHeader::Reason(reason));
        }

        self.manager
            .send_cancel_with_extras(dialog_id, extras)
            .await
    }

    /// UPDATE with full options.
    pub async fn send_update_with_options(
        &self,
        dialog_id: &DialogId,
        opts: UpdateRequestOptions,
    ) -> ApiResult<TransactionKey> {
        self.send_update_with_options_classified(dialog_id, opts)
            .await
            .map_err(ApiError::from)
    }

    /// [`send_update_with_options`](Self::send_update_with_options)
    /// reporting a failure's stage as a typed [`RequestDispatchKind`].
    /// The error converts into the same [`ApiError`] the untyped method
    /// returns.
    pub async fn send_update_with_options_classified(
        &self,
        dialog_id: &DialogId,
        opts: UpdateRequestOptions,
    ) -> Result<TransactionKey, RequestDispatchError> {
        let body = opts.sdp.map(bytes::Bytes::from);
        let mut extras = opts.extra_headers;
        if opts.session_timer_refresh {
            ensure_session_timer_refresh_headers(&mut extras);
        }
        self.manager
            .inner_manager()
            .send_request_in_dialog_with_extras(dialog_id, Method::Update, body, extras)
            .await
            .map_err(|error| RequestDispatchError::from_dialog_error(Method::Update, error))
    }

    /// re-INVITE with full options.
    pub async fn send_reinvite_with_options(
        &self,
        dialog_id: &DialogId,
        opts: ReInviteRequestOptions,
    ) -> ApiResult<TransactionKey> {
        use rvoip_sip_core::types::header::HeaderName;
        use rvoip_sip_core::types::TypedHeader;

        // Precomputed Authorization rides as a typed extra alongside
        // application headers — the in-dialog request builder will
        // append both after the stack-managed slice.
        let mut extras: Vec<TypedHeader> = opts.extra_headers.clone();
        if let Some(auth) = opts.precomputed_authorization {
            extras.push(
                rvoip_sip_core::validation::validated_authorization_header(
                    HeaderName::Authorization,
                    auth,
                )
                .map_err(|_| {
                    ApiError::protocol("re-INVITE Authorization failed wire-safety validation")
                })?,
            );
        }
        if opts.session_timer_refresh {
            ensure_session_timer_refresh_headers(&mut extras);
        }
        let body = opts.sdp.map(bytes::Bytes::from);
        self.manager
            .inner_manager()
            .send_request_in_dialog_with_extras(dialog_id, Method::Invite, body, extras)
            .await
            .map_err(ApiError::from)
    }

    /// In-dialog SUBSCRIBE refresh with full options.
    pub async fn send_subscribe_refresh_with_options(
        &self,
        dialog_id: &DialogId,
        opts: SubscribeRequestOptions,
    ) -> ApiResult<()> {
        self.manager
            .send_subscribe_refresh_with_extras(
                dialog_id,
                &opts.event,
                opts.expires,
                opts.accept,
                opts.authorization,
                opts.extra_headers,
            )
            .await
    }

    /// Out-of-dialog SUBSCRIBE with full options.
    pub async fn send_subscribe_with_options(
        &self,
        target: &str,
        opts: SubscribeRequestOptions,
    ) -> ApiResult<Response> {
        let from_uri = opts.from_uri.unwrap_or_else(|| target.to_string());
        let contact_uri = opts.contact_uri.unwrap_or_else(|| from_uri.clone());
        self.send_subscribe_out_of_dialog_with_extras(
            target,
            &from_uri,
            &contact_uri,
            &opts.event,
            opts.expires,
            opts.accept,
            opts.authorization,
            opts.cseq.unwrap_or(1),
            opts.call_id,
            opts.from_tag,
            opts.extra_headers,
        )
        .await
    }

    /// Out-of-dialog MESSAGE with full options.
    pub async fn send_message_out_of_dialog_with_options(
        &self,
        opts: MessageRequestOptions,
    ) -> ApiResult<Response> {
        self.send_message_out_of_dialog_with_options_classified(opts)
            .await
            .map_err(ApiError::from)
    }

    /// [`send_message_out_of_dialog_with_options`](Self::send_message_out_of_dialog_with_options)
    /// reporting a failure's stage as a typed [`RequestDispatchKind`].
    pub async fn send_message_out_of_dialog_with_options_classified(
        &self,
        opts: MessageRequestOptions,
    ) -> Result<Response, RequestDispatchError> {
        let body_string = String::from_utf8_lossy(&opts.body).to_string();
        let content_type = if opts.content_type.is_empty() {
            None
        } else {
            Some(opts.content_type.clone())
        };
        self.send_message_out_of_dialog_with_extras_classified(
            &opts.to_uri,
            &opts.from_uri,
            body_string,
            content_type,
            opts.authorization,
            opts.cseq.unwrap_or(1),
            opts.call_id,
            opts.from_tag,
            opts.extra_headers,
        )
        .await
    }

    /// Out-of-dialog OPTIONS with full options. RFC 3261 §11.
    pub async fn send_options_out_of_dialog_with_options(
        &self,
        opts: OptionsRequestOptions,
    ) -> ApiResult<Response> {
        self.send_options_out_of_dialog_with_options_classified(opts)
            .await
            .map_err(ApiError::from)
    }

    /// [`send_options_out_of_dialog_with_options`](Self::send_options_out_of_dialog_with_options)
    /// reporting a failure's stage as a typed [`RequestDispatchKind`]: for
    /// example [`RequestDispatchKind::DestinationUnresolved`] when the target
    /// host does not resolve.
    pub async fn send_options_out_of_dialog_with_options_classified(
        &self,
        opts: OptionsRequestOptions,
    ) -> Result<Response, RequestDispatchError> {
        let fail = |kind: RequestDispatchKind, error: ApiError| {
            RequestDispatchError::new(Method::Options, kind, error)
        };
        let dest_uri = opts
            .to_uri
            .parse::<rvoip_sip_core::Uri>()
            .map_err(|_error| {
                fail(
                    RequestDispatchKind::RequestBuildFailed,
                    ApiError::protocol("Invalid OPTIONS target URI"),
                )
            })?;
        let local_addr = self.manager.core().local_address_for_uri(&dest_uri);
        let extras_opt = if opts.extra_headers.is_empty() {
            None
        } else {
            Some(opts.extra_headers.clone())
        };
        let request = crate::transaction::dialog::options_out_of_dialog_with_extras(
            &opts.to_uri,
            &opts.from_uri,
            opts.cseq.unwrap_or(1),
            local_addr,
            opts.accept,
            opts.call_id,
            opts.from_tag,
            extras_opt,
        )
        .map_err(|_error| {
            fail(
                RequestDispatchKind::RequestBuildFailed,
                ApiError::protocol("Failed to build OPTIONS request"),
            )
        })?;

        let destination = self
            .manager
            .inner_manager()
            .resolve_uri_to_socketaddr(&dest_uri)
            .await
            .ok_or_else(|| {
                fail(
                    RequestDispatchKind::DestinationUnresolved,
                    ApiError::protocol("Failed to resolve OPTIONS target URI"),
                )
            })?;

        let timeout = opts.timeout.unwrap_or_else(|| Duration::from_secs(8));
        self.send_non_dialog_request_classified(request, destination, timeout)
            .await
            .map(|(response, _route)| response)
            .map_err(|(kind, error)| fail(RequestDispatchKind::from_register_kind(kind), error))
    }

    // ========================================
    // DIALOG MANAGEMENT (ALL MODES)
    // ========================================

    /// Get information about a dialog
    pub async fn get_dialog_info(&self, dialog_id: &DialogId) -> ApiResult<Dialog> {
        self.manager.get_dialog_info(dialog_id).await
    }

    /// Take the RFC 3326 Reason values (protocol, cause, text) the remote
    /// party sent on the BYE or CANCEL that ended a dialog.
    ///
    /// Values are available from the moment the request is accepted until
    /// they are taken or the dialog is removed; the list is empty otherwise.
    pub fn take_remote_reasons(
        &self,
        dialog_id: &DialogId,
    ) -> Vec<rvoip_sip_core::types::reason::Reason> {
        self.manager.core().take_remote_reasons(dialog_id)
    }

    /// Get the current state of a dialog
    pub async fn get_dialog_state(&self, dialog_id: &DialogId) -> ApiResult<DialogState> {
        self.manager.get_dialog_state(dialog_id).await
    }

    /// Terminate a dialog and clean up local resources.
    ///
    /// This bypasses SIP call teardown. Use explicit BYE/CANCEL operations, or
    /// session-core teardown APIs, when application intent is to hang up a call.
    pub async fn terminate_dialog(&self, dialog_id: &DialogId) -> ApiResult<()> {
        self.manager.terminate_dialog(dialog_id).await
    }

    /// List all active dialogs
    pub async fn list_active_dialogs(&self) -> Vec<DialogId> {
        self.manager.list_active_dialogs().await
    }

    /// Get a dialog handle for convenient operations
    ///
    /// # Arguments
    /// * `dialog_id` - The dialog ID to create a handle for
    ///
    /// # Returns
    /// DialogHandle for the specified dialog
    pub async fn get_dialog_handle(&self, dialog_id: &DialogId) -> ApiResult<DialogHandle> {
        // Verify dialog exists first
        self.get_dialog_info(dialog_id).await?;

        // Create handle using the core dialog manager
        Ok(DialogHandle::new(
            dialog_id.clone(),
            Arc::new(self.manager.core().clone()),
        ))
    }

    /// Get a call handle for convenient call operations
    ///
    /// # Arguments
    /// * `dialog_id` - The dialog ID representing the call
    ///
    /// # Returns
    /// CallHandle for the specified call
    pub async fn get_call_handle(&self, dialog_id: &DialogId) -> ApiResult<CallHandle> {
        // Verify dialog exists first
        self.get_dialog_info(dialog_id).await?;

        // Create call handle using the core dialog manager
        Ok(CallHandle::new(
            dialog_id.clone(),
            Arc::new(self.manager.core().clone()),
        ))
    }

    // ========================================
    // MONITORING & STATISTICS
    // ========================================

    /// Get comprehensive statistics for this API instance
    ///
    /// Returns detailed statistics including dialog counts, call metrics,
    /// and mode-specific information.
    pub async fn get_stats(&self) -> DialogStats {
        let manager_stats = self.manager.get_stats().await;

        DialogStats {
            active_dialogs: manager_stats.active_dialogs,
            total_dialogs: manager_stats.total_dialogs,
            successful_calls: manager_stats.successful_calls,
            failed_calls: manager_stats.failed_calls,
            avg_call_duration: if manager_stats.successful_calls > 0 {
                manager_stats.total_call_duration / manager_stats.successful_calls as f64
            } else {
                0.0
            },
        }
    }

    /// Get active dialogs with handles for easy management
    ///
    /// Returns a list of DialogHandle instances for all active dialogs.
    pub async fn active_dialogs(&self) -> Vec<DialogHandle> {
        let dialog_ids = self.list_active_dialogs().await;
        let mut handles = Vec::new();

        for dialog_id in dialog_ids {
            if let Ok(handle) = self.get_dialog_handle(&dialog_id).await {
                handles.push(handle);
            }
        }

        handles
    }

    /// Send ACK for 2xx response to INVITE
    ///
    /// Handles the automatic ACK sending required by RFC 3261 for 200 OK responses to INVITE.
    /// This method ensures proper completion of the 3-way handshake (INVITE → 200 OK → ACK).
    ///
    /// # Arguments
    /// * `dialog_id` - Dialog ID for the call
    /// * `original_invite_tx_id` - Transaction ID of the original INVITE
    /// * `response` - The 200 OK response to acknowledge
    ///
    /// # Returns
    /// Success or error
    pub async fn send_ack_for_2xx_response(
        &self,
        dialog_id: &DialogId,
        original_invite_tx_id: &TransactionKey,
        response: &Response,
    ) -> ApiResult<()> {
        self.manager
            .send_ack_for_2xx_response(dialog_id, original_invite_tx_id, response)
            .await
    }

    // ========================================
    // CONVENIENCE METHODS
    // ========================================

    /// Check if this API supports outgoing calls
    pub fn supports_outgoing_calls(&self) -> bool {
        self.config.supports_outgoing_calls()
    }

    /// Check if this API supports incoming calls
    pub fn supports_incoming_calls(&self) -> bool {
        self.config.supports_incoming_calls()
    }

    /// Get the from URI for outgoing requests (if configured)
    pub fn from_uri(&self) -> Option<&str> {
        self.config.from_uri()
    }

    /// Get the domain for server operations (if configured)
    pub fn domain(&self) -> Option<&str> {
        self.config.domain()
    }

    /// Check if automatic authentication is enabled
    pub fn auto_auth_enabled(&self) -> bool {
        self.config.auto_auth_enabled()
    }

    /// Check if automatic OPTIONS response is enabled
    pub fn auto_options_enabled(&self) -> bool {
        self.config.auto_options_enabled()
    }

    /// Check whether the legacy auto-REGISTER rejection flag is enabled.
    pub fn auto_register_enabled(&self) -> bool {
        self.config.auto_register_enabled()
    }

    /// Create a new unified dialog API with automatic transport setup (SIMPLE)
    ///
    /// This is the recommended constructor for most use cases. It automatically
    /// creates and configures the transport and transaction managers internally,
    /// providing a clean high-level API.
    ///
    /// # Arguments
    /// * `config` - Configuration determining the behavior mode and bind address
    ///
    /// # Returns
    /// New UnifiedDialogApi instance with automatic transport setup
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rvoip_sip_dialog::api::unified::UnifiedDialogApi;
    /// use rvoip_sip_dialog::config::DialogManagerConfig;
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let config = DialogManagerConfig::client("127.0.0.1:0".parse()?)
    ///     .with_from_uri("sip:alice@example.com")
    ///     .build();
    ///
    /// let api = UnifiedDialogApi::create(config).await?;
    /// api.start().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn create(config: DialogManagerConfig) -> ApiResult<Self> {
        use crate::transaction::{
            transport::{TransportManager, TransportManagerConfig},
            TransactionManager,
        };

        info!(
            "Creating UnifiedDialogApi with automatic transport setup in {:?} mode",
            Self::mode_name(&config)
        );

        // Create transport manager automatically with sensible defaults
        let bind_addr = config.local_address();
        let transport_config = TransportManagerConfig {
            enable_udp: true,
            enable_tcp: false,
            enable_ws: false,
            enable_tls: false,
            bind_addresses: vec![bind_addr],
            ..Default::default()
        };

        let (mut transport, transport_rx) =
            TransportManager::new(transport_config)
                .await
                .map_err(|_error| ApiError::Internal {
                    message: "Failed to create transport manager".to_string(),
                })?;

        transport
            .initialize()
            .await
            .map_err(|_error| ApiError::Internal {
                message: "Failed to initialize transport".to_string(),
            })?;

        // Create transaction manager with global events automatically
        // Use larger channel capacity for high-concurrency scenarios (e.g., 500+ concurrent calls)
        let (transaction_manager, global_rx) = TransactionManager::with_transport_manager_shared(
            transport,
            transport_rx,
            Some(10000), // Increased from 100 to handle high concurrent call volumes
        )
        .await
        .map_err(|_error| ApiError::Internal {
            message: "Failed to create transaction manager".to_string(),
        })?;

        // Create the unified dialog API with all components
        Self::with_shared_global_events(Arc::new(transaction_manager), global_rx, config).await
    }

    // ========================================
    // NON-DIALOG OPERATIONS
    // ========================================

    /// Send a non-dialog SIP request (for REGISTER, OPTIONS, etc.)
    ///
    /// This method allows sending SIP requests that don't establish or require
    /// a dialog context. Useful for:
    /// - REGISTER requests for endpoint registration
    /// - OPTIONS requests for capability discovery
    /// - MESSAGE requests for instant messaging
    /// - SUBSCRIBE requests for event subscriptions
    ///
    /// # Arguments
    /// * `request` - Complete SIP request to send
    /// * `destination` - Target address to send the request to
    /// * `timeout` - Maximum time to wait for a response
    ///
    /// # Returns
    /// The SIP response received
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rvoip_sip_core::builder::SimpleRequestBuilder;
    /// use rvoip_sip_core::builder::expires::ExpiresExt;
    /// use std::time::Duration;
    ///
    /// # async fn example(api: rvoip_sip_dialog::api::unified::UnifiedDialogApi) -> Result<(), Box<dyn std::error::Error>> {
    /// // Build a REGISTER request
    /// let request = SimpleRequestBuilder::register("sip:registrar.example.com")?
    ///     .from("", "sip:alice@example.com", Some("tag123"))
    ///     .to("", "sip:alice@example.com", None)
    ///     .call_id("reg-12345")
    ///     .cseq(1)
    ///     .via("192.168.1.100:5060", "UDP", Some("branch123"))
    ///     .contact("sip:alice@192.168.1.100:5060", None)
    ///     .expires(3600)
    ///     .build();
    ///
    /// let destination = "192.168.1.1:5060".parse()?;
    /// let response = api.send_non_dialog_request(
    ///     request,
    ///     destination,
    ///     Duration::from_secs(32)
    /// ).await?;
    ///
    /// println!("Registration response: {}", response.status_code());
    /// # Ok(())
    /// # }
    /// ```
    pub async fn send_non_dialog_request(
        &self,
        request: Request,
        destination: SocketAddr,
        timeout: std::time::Duration,
    ) -> ApiResult<Response> {
        self.send_non_dialog_request_with_route(request, destination, timeout)
            .await
            .map(|(response, _route)| response)
    }

    /// Send a non-dialog request and return the exact transport route bound by
    /// the transaction's initial send. This is intentionally captured before
    /// waiting for the final response, so fast peer closure cannot erase the
    /// opaque flow identity needed by lifecycle traffic.
    pub async fn send_non_dialog_request_with_route(
        &self,
        request: Request,
        destination: SocketAddr,
        timeout: std::time::Duration,
    ) -> ApiResult<(Response, rvoip_sip_transport::TransportRoute)> {
        self.send_non_dialog_request_classified(request, destination, timeout)
            .await
            .map_err(|(_kind, error)| error)
    }

    /// The non-dialog send behind
    /// [`send_non_dialog_request_with_route`](Self::send_non_dialog_request_with_route),
    /// reporting which stage failed alongside the categorized error.
    async fn send_non_dialog_request_classified(
        &self,
        request: Request,
        destination: SocketAddr,
        timeout: std::time::Duration,
    ) -> Result<(Response, rvoip_sip_transport::TransportRoute), (RegisterDispatchKind, ApiError)>
    {
        use RegisterDispatchKind as Kind;
        debug!(
            "Sending non-dialog {} request to {}",
            method_class(&request.method()),
            destination
        );

        let request_key = crate::manager::core::outbound_request_key(&request);
        let next_hop =
            crate::transaction::transport::multiplexed::next_hop_uri_for_request(&request);
        let selected_transport = self
            .manager
            .core()
            .transaction_manager()
            .get_best_transport_for_uri(&next_hop);

        // Create a non-dialog transaction directly with the transaction manager
        let transaction_id = match request.method() {
            Method::Invite => {
                return Err((
                    Kind::Other,
                    ApiError::protocol(
                        "INVITE requests must use dialog context. Use make_call() instead.",
                    ),
                ));
            }
            _ => {
                // Create non-INVITE client transaction
                self.manager
                    .core()
                    .transaction_manager()
                    .create_non_invite_client_transaction(request, destination)
                    .await
                    .map_err(|_error| {
                        (
                            Kind::TransactionCreateFailed,
                            ApiError::internal("Failed to create transaction"),
                        )
                    })?
            }
        };

        // Send the request
        self.manager
            .core()
            .transaction_manager()
            .send_request(&transaction_id)
            .await
            .map_err(|_error| {
                (
                    Kind::SendFailed,
                    ApiError::internal("Failed to send request"),
                )
            })?;
        let route = self
            .manager
            .core()
            .transaction_manager()
            .transaction_route(&transaction_id)
            .await
            .ok_or_else(|| {
                (
                    Kind::Other,
                    ApiError::internal("Sent transaction did not retain its route"),
                )
            })?;
        self.manager.core().record_outbound_transport_context(
            &transaction_id,
            request_key,
            selected_transport,
            destination,
        );

        // Wait for final response
        let response = self
            .manager
            .core()
            .transaction_manager()
            .wait_for_final_response(&transaction_id, timeout)
            .await
            .map_err(|_error| {
                (
                    Kind::Other,
                    ApiError::internal("Failed to wait for response"),
                )
            })?
            .ok_or_else(|| {
                (
                    Kind::Timeout,
                    ApiError::network(format!("Request timed out after {:?}", timeout)),
                )
            })?;

        debug!(
            "Received response {} for non-dialog request",
            response.status_code()
        );
        Ok((response, route))
    }
}

#[cfg(test)]
mod outbound_contact_tests {
    use super::build_outbound_contact;
    use rvoip_sip_core::types::outbound::OutboundContactParams;

    #[test]
    fn builds_contact_with_instance_regid_and_ob_flag() {
        let params = OutboundContactParams {
            instance_urn: "urn:uuid:00000000-0000-1000-8000-AABBCCDDEEFF".into(),
            reg_id: 1,
        };
        let contact = build_outbound_contact("sip:alice@192.168.1.10:5060", &params).unwrap();
        let s = contact.to_string();
        assert!(s.contains(";ob"), "Contact missing ;ob URI flag: {}", s);
        assert!(
            s.contains("+sip.instance=\"<urn:uuid:00000000-0000-1000-8000-AABBCCDDEEFF>\""),
            "Contact missing +sip.instance: {}",
            s
        );
        assert!(s.contains("reg-id=1"), "Contact missing reg-id: {}", s);
    }

    #[test]
    fn ob_flag_goes_on_uri_params_section() {
        // RFC 5626 §5.4: `;ob` is a URI parameter, inside the `<>`.
        // Contact-header params (`+sip.instance`, `reg-id`) go after the
        // URI's `>`. Validate the ordering by finding `;ob` before `>`.
        let params = OutboundContactParams {
            instance_urn: "urn:uuid:x".into(),
            reg_id: 1,
        };
        let s = build_outbound_contact("sip:alice@host:5060", &params)
            .unwrap()
            .to_string();
        let ob_pos = s.find(";ob").expect("missing ;ob");
        let angle_pos = s.find('>').expect("Contact missing closing angle bracket");
        assert!(
            ob_pos < angle_pos,
            "`;ob` must sit inside the URI angle brackets, got: {}",
            s
        );
    }

    #[test]
    fn invalid_uri_returns_error() {
        let params = OutboundContactParams {
            instance_urn: "urn:uuid:x".into(),
            reg_id: 1,
        };
        assert!(build_outbound_contact("not a uri", &params).is_err());
    }

    #[test]
    fn reg_id_value_propagates() {
        let params = OutboundContactParams {
            instance_urn: "urn:uuid:x".into(),
            reg_id: 7,
        };
        let s = build_outbound_contact("sip:alice@host", &params)
            .unwrap()
            .to_string();
        assert!(s.contains("reg-id=7"), "reg-id value not propagated: {}", s);
    }
}

#[cfg(test)]
mod exact_response_authority_tests {
    #[test]
    fn transaction_classified_response_has_no_session_or_dialog_rediscovery() {
        let source = include_str!("unified.rs");
        let classified = source
            .split("pub async fn send_response_classified")
            .nth(1)
            .and_then(|tail| tail.split("/// Build a response for a transaction").next())
            .expect("classified exact transaction response source");
        assert!(classified.contains("send_exact_final_response_classified"));
        assert!(!classified.contains("session_to_dialog"));
        assert!(!classified.contains("pending_response_transaction_for_dialog"));
        assert!(!classified.contains("server_transactions_for_dialog"));
        assert!(!classified.contains("contains(\""));

        let register = source
            .split("pub async fn send_register_response_with_extras_classified")
            .nth(1)
            .and_then(|tail| {
                tail.split("/// Retained compatibility signature for session-scoped redirects.")
                    .next()
            })
            .expect("classified REGISTER response source");
        assert!(register.contains("build_register_response_with_extras"));
        assert!(register.contains("send_response_classified(transaction_id, response)"));
        assert!(!register.contains("session_to_dialog"));
        assert!(!register.contains("find_dialog"));
    }

    #[test]
    fn terminal_response_retirement_clears_only_the_exact_pending_pointer() {
        let source = include_str!("unified.rs");
        let retirement = source
            .split("pub fn retire_terminal_response_pending_index")
            .nth(1)
            .and_then(|tail| {
                tail.split("async fn classify_exact_final_response_result")
                    .next()
            })
            .expect("terminal exact response retirement source");
        assert!(retirement.contains("entry.value() == transaction_id"));
        assert!(retirement.contains("clear_pending_response_transaction"));
        assert!(!retirement.contains("cleanup_transaction_receiver"));
        assert!(!retirement.contains("terminate_transaction"));

        let owned = source
            .split("pub async fn send_response_with_extras_for_session_transaction_classified")
            .nth(1)
            .and_then(|tail| {
                tail.split("pub async fn send_response_for_session_transaction_classified")
                    .next()
            })
            .expect("owned classified exact response source");
        assert!(owned.contains("WireUnknownErrorTerminal"));
        assert!(owned.contains("clear_pending_response_transaction"));
        assert!(owned.contains("ZeroWireRetryable) => false"));
    }

    #[test]
    fn session_scoped_response_facades_cannot_scan_for_a_wire_author() {
        let source = include_str!("unified.rs");
        let redirect = source
            .split("pub async fn send_redirect_response_with_extras_for_session")
            .nth(1)
            .and_then(|tail| tail.split("/// Send a response for a session").next())
            .expect("session redirect facade source");
        let response = source
            .split("async fn send_response_for_session_inner")
            .nth(1)
            .and_then(|tail| {
                tail.split("async fn send_response_for_known_transaction")
                    .next()
            })
            .expect("session response facade source");
        for facade in [redirect, response] {
            assert!(facade.contains("requires an exact inbound transaction"));
            assert!(!facade.contains("pending_response_transaction_for_dialog"));
            assert!(!facade.contains("server_transactions_for_dialog"));
            assert!(!facade.contains("send_response_for_known_transaction"));
        }
    }
}
