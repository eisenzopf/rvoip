//! API Error Types
//!
//! This module provides simplified error types for the dialog-core API layer,
//! abstracting internal complexity and providing clear error categories for
//! application developers.
//!
//! ## Error Categories
//!
//! - **Configuration**: Invalid configuration or setup parameters
//! - **Network**: Network connectivity or transport issues
//! - **Protocol**: SIP protocol violations or parsing errors
//! - **Dialog**: Dialog state or lifecycle errors
//! - **Internal**: Internal implementation errors
//!
//! ## Usage Examples
//!
//! ### Basic Error Handling
//!
//! ```rust,no_run
//! use rvoip_sip_dialog::api::{ApiError, ApiResult};
//!
//! async fn handle_api_error(result: ApiResult<String>) {
//!     match result {
//!         Ok(value) => println!("Success: {}", value),
//!         Err(ApiError::Configuration { message }) => {
//!             eprintln!("Please check your configuration: {}", message);
//!         },
//!         Err(ApiError::Network { message }) => {
//!             eprintln!("Network problem (check connectivity): {}", message);
//!         },
//!         Err(ApiError::Protocol { message }) => {
//!             eprintln!("SIP protocol issue: {}", message);
//!         },
//!         Err(ApiError::Dialog { message }) => {
//!             eprintln!("Dialog state problem: {}", message);
//!         },
//!         Err(ApiError::Internal { message }) => {
//!             eprintln!("Internal error (please report): {}", message);
//!         },
//!         // Later releases can add error kinds.
//!         Err(error) => eprintln!("Unexpected error: {}", error),
//!     }
//! }
//! ```
//!
//! ### Error Propagation
//!
//! ```rust,no_run
//! use rvoip_sip_dialog::api::{ApiError, ApiResult};
//!
//! async fn example_function() -> ApiResult<String> {
//!     // This automatically converts from internal errors
//!     let dialog = some_dialog_operation().await?;
//!     Ok(format!("Dialog created: {}", dialog))
//! }
//!
//! # async fn some_dialog_operation() -> Result<String, rvoip_sip_dialog::errors::DialogError> {
//! #     Ok("test".to_string())
//! # }
//! ```

use std::fmt;

use crate::errors::DialogError;

/// High-level result type for API operations
///
/// This is the standard Result type used throughout the dialog-core API,
/// providing simplified error handling for application developers.
///
/// ## Examples
///
/// ```rust,no_run
/// use rvoip_sip_dialog::api::{ApiResult, ApiError};
///
/// async fn example_function() -> ApiResult<String> {
///     Ok("Success".to_string())
/// }
///
/// # async fn usage() {
/// match example_function().await {
///     Ok(result) => println!("Got: {}", result),
///     Err(ApiError::Configuration { message }) => {
///         eprintln!("Config error: {}", message);
///     },
///     Err(e) => eprintln!("Other error: {}", e),
/// }
/// # }
/// ```
pub type ApiResult<T> = Result<T, ApiError>;

/// Simplified error type for API consumers
///
/// Provides high-level error categories that applications can handle
/// appropriately without needing to understand internal dialog-core details.
///
/// ## Design Principles
///
/// - **User-friendly**: Clear, actionable error messages
/// - **Categorized**: Logical grouping for appropriate handling
/// - **Abstracted**: Hides internal implementation complexity
/// - **Consistent**: Uniform error handling across all APIs
///
/// ## Error Categories
///
/// ### Configuration Errors
/// Issues with setup, parameters, or invalid configurations:
/// - Invalid URIs or addresses
/// - Missing required parameters
/// - Incompatible configuration combinations
///
/// ### Network Errors
/// Connectivity and transport-related issues:
/// - Connection failures
/// - Transport errors
/// - Timeout issues
///
/// ### Protocol Errors
/// SIP protocol violations and parsing errors:
/// - Malformed SIP messages
/// - Protocol state violations
/// - Unsupported SIP features
///
/// ### Dialog Errors
/// Dialog state and lifecycle issues:
/// - Dialog not found
/// - Invalid dialog state transitions
/// - Dialog termination errors
///
/// ### Internal Errors
/// Implementation or system-level errors:
/// - Unexpected internal states
/// - System resource issues
/// - Programming errors
#[derive(Clone)]
#[non_exhaustive]
pub enum ApiError {
    /// Configuration error
    ///
    /// Indicates an issue with configuration parameters, setup, or initialization.
    /// These errors typically require user intervention to fix the configuration.
    ///
    /// ## Common Causes
    /// - Invalid URI formats
    /// - Missing required parameters
    /// - Incompatible configuration options
    /// - Invalid network addresses
    ///
    /// ## Example Response
    /// Review and correct the configuration parameters.
    Configuration {
        /// Human-readable error message
        message: String,
    },

    /// Network error
    ///
    /// Indicates connectivity or transport-related issues.
    /// These errors may be transient and worth retrying.
    ///
    /// ## Common Causes
    /// - Network connectivity issues
    /// - Server unavailable
    /// - Connection timeouts
    /// - Transport layer failures
    ///
    /// ## Example Response
    /// Check network connectivity and retry the operation.
    Network {
        /// Human-readable error message
        message: String,
    },

    /// SIP protocol error
    ///
    /// Indicates violations of the SIP protocol or parsing errors.
    /// These errors suggest malformed messages or protocol misuse.
    ///
    /// ## Common Causes
    /// - Malformed SIP messages
    /// - Invalid SIP headers
    /// - Protocol state violations
    /// - Unsupported SIP extensions
    ///
    /// ## Example Response
    /// Review SIP message formatting and protocol compliance.
    Protocol {
        /// Human-readable error message
        message: String,
    },

    /// Dialog error
    ///
    /// Indicates issues with dialog state, lifecycle, or operations.
    /// These errors suggest problems with dialog management.
    ///
    /// ## Common Causes
    /// - Dialog not found
    /// - Invalid state transitions
    /// - Dialog already terminated
    /// - Concurrent access issues
    ///
    /// ## Example Response
    /// Check dialog state and ensure proper lifecycle management.
    Dialog {
        /// Human-readable error message
        message: String,
    },

    /// Internal error
    ///
    /// Indicates unexpected internal errors or system issues.
    /// These errors suggest bugs or system-level problems.
    ///
    /// ## Common Causes
    /// - Programming errors
    /// - System resource exhaustion
    /// - Unexpected internal states
    /// - Concurrency issues
    ///
    /// ## Example Response
    /// These errors should be reported as potential bugs.
    Internal {
        /// Human-readable error message
        message: String,
    },
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "SIP dialog API failed (class={})",
            self.diagnostic_class()
        )
    }
}

impl fmt::Debug for ApiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ApiError")
            .field("class", &self.diagnostic_class())
            .field("message_bytes", &self.message().len())
            .finish()
    }
}

impl std::error::Error for ApiError {}

impl ApiError {
    pub const fn diagnostic_class(&self) -> &'static str {
        match self {
            Self::Configuration { .. } => "configuration",
            Self::Network { .. } => "network",
            Self::Protocol { .. } => "protocol",
            Self::Dialog { .. } => "dialog",
            Self::Internal { .. } => "internal",
        }
    }

    fn message(&self) -> &str {
        match self {
            Self::Configuration { message }
            | Self::Network { message }
            | Self::Protocol { message }
            | Self::Dialog { message }
            | Self::Internal { message } => message,
        }
    }

    /// Create a configuration error
    pub fn configuration(message: impl Into<String>) -> Self {
        Self::Configuration {
            message: message.into(),
        }
    }

    /// Create a network error
    pub fn network(message: impl Into<String>) -> Self {
        Self::Network {
            message: message.into(),
        }
    }

    /// Create a protocol error
    pub fn protocol(message: impl Into<String>) -> Self {
        Self::Protocol {
            message: message.into(),
        }
    }

    /// Create a dialog error
    pub fn dialog(message: impl Into<String>) -> Self {
        Self::Dialog {
            message: message.into(),
        }
    }

    /// Create an internal error
    pub fn internal(message: impl Into<String>) -> Self {
        Self::Internal {
            message: message.into(),
        }
    }
}

/// Convert from internal DialogError to public ApiError
///
/// This conversion abstracts internal error details and provides
/// user-friendly error categories for API consumers.
impl From<DialogError> for ApiError {
    fn from(error: DialogError) -> Self {
        match error {
            // Configuration-related errors
            DialogError::ConfigError { .. } => ApiError::Configuration {
                message: "Invalid configuration".to_string(),
            },

            // Network and transport errors
            DialogError::NetworkError { .. } => ApiError::Network {
                message: "Network operation failed".to_string(),
            },

            // SIP protocol errors
            DialogError::ProtocolError { .. } => ApiError::Protocol {
                message: "SIP protocol operation failed".to_string(),
            },
            DialogError::RoutingError { .. } => ApiError::Protocol {
                message: "SIP routing operation failed".to_string(),
            },

            // Dialog-specific errors
            DialogError::DialogNotFound { .. } => ApiError::Dialog {
                message: "Dialog not found".to_string(),
            },
            DialogError::InvalidState { .. } => ApiError::Dialog {
                message: "Invalid dialog state".to_string(),
            },
            DialogError::DialogAlreadyExists { .. } => ApiError::Dialog {
                message: "Dialog already exists".to_string(),
            },

            // Transaction errors (map to internal for simplicity)
            DialogError::TransactionError { .. } => ApiError::Internal {
                message: "Transaction operation failed".to_string(),
            },

            // SDP and other internal errors
            DialogError::SdpError { .. } => ApiError::Internal {
                message: "SDP operation failed".to_string(),
            },
            DialogError::InternalError { .. } => ApiError::Internal {
                message: "Internal operation failed".to_string(),
            },
            DialogError::TimeoutError { .. } => ApiError::Internal {
                message: "Operation timed out".to_string(),
            },
        }
    }
}

/// Convert from standard io::Error to ApiError
impl From<std::io::Error> for ApiError {
    fn from(_error: std::io::Error) -> Self {
        ApiError::Network {
            message: "I/O operation failed".to_string(),
        }
    }
}

/// Convert from serialization errors to ApiError
impl From<serde_json::Error> for ApiError {
    fn from(_error: serde_json::Error) -> Self {
        ApiError::Configuration {
            message: "Serialization failed".to_string(),
        }
    }
}

/// Convert from address parsing errors to ApiError
impl From<std::net::AddrParseError> for ApiError {
    fn from(_error: std::net::AddrParseError) -> Self {
        ApiError::Configuration {
            message: "Invalid address".to_string(),
        }
    }
}

/// Convert from URI parsing errors to ApiError
impl From<http::uri::InvalidUri> for ApiError {
    fn from(_error: http::uri::InvalidUri) -> Self {
        ApiError::Configuration {
            message: "Invalid URI".to_string(),
        }
    }
}

/// Why a REGISTER could not be dispatched or completed by
/// [`UnifiedDialogApi::send_register_classified`](crate::api::unified::UnifiedDialogApi::send_register_classified).
///
/// Each kind names a fixed stage of the REGISTER send. None carries
/// addresses, URIs or header values, so it is safe to show to a user or to
/// record in metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum RegisterDispatchKind {
    /// The registrar (or outbound proxy) host did not resolve to an address.
    DestinationUnresolved,
    /// The REGISTER request could not be built from the configured URIs,
    /// options or headers.
    RequestBuildFailed,
    /// The client transaction for the REGISTER could not be created.
    TransactionCreateFailed,
    /// The transport did not send the REGISTER.
    SendFailed,
    /// No final response arrived before the transaction timed out.
    Timeout,
    /// Any other failure of the REGISTER send.
    Other,
}

impl RegisterDispatchKind {
    /// Stable lower-case label for logs and metrics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DestinationUnresolved => "destination-unresolved",
            Self::RequestBuildFailed => "request-build-failed",
            Self::TransactionCreateFailed => "transaction-create-failed",
            Self::SendFailed => "send-failed",
            Self::Timeout => "timeout",
            Self::Other => "other",
        }
    }
}

impl fmt::Display for RegisterDispatchKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A REGISTER send failure with its typed [`RegisterDispatchKind`].
///
/// Converts into the same [`ApiError`] that
/// [`UnifiedDialogApi::send_register_with_options_and_route`](crate::api::unified::UnifiedDialogApi::send_register_with_options_and_route)
/// returns.
#[derive(Clone)]
#[non_exhaustive]
pub struct RegisterDispatchError {
    kind: RegisterDispatchKind,
    error: ApiError,
}

impl RegisterDispatchError {
    pub(crate) fn new(kind: RegisterDispatchKind, error: ApiError) -> Self {
        Self { kind, error }
    }

    /// The stage at which the REGISTER failed.
    pub fn kind(&self) -> RegisterDispatchKind {
        self.kind
    }

    /// The categorized API error for this failure.
    pub fn api_error(&self) -> &ApiError {
        &self.error
    }

    /// Discard the kind and keep the categorized API error.
    pub fn into_api_error(self) -> ApiError {
        self.error
    }
}

impl fmt::Display for RegisterDispatchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "REGISTER dispatch failed (reason={}, class={})",
            self.kind,
            self.error.diagnostic_class()
        )
    }
}

impl fmt::Debug for RegisterDispatchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RegisterDispatchError")
            .field("kind", &self.kind)
            .field("error", &self.error)
            .finish()
    }
}

impl std::error::Error for RegisterDispatchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

impl From<RegisterDispatchError> for ApiError {
    fn from(error: RegisterDispatchError) -> Self {
        error.error
    }
}

/// Why a SIP request could not be dispatched by one of the `*_classified`
/// send methods on
/// [`UnifiedDialogApi`](crate::api::unified::UnifiedDialogApi), such as
/// [`send_invite_with_options_classified`](crate::api::unified::UnifiedDialogApi::send_invite_with_options_classified)
/// or
/// [`send_request_in_dialog_classified`](crate::api::unified::UnifiedDialogApi::send_request_in_dialog_classified).
///
/// Each kind names a fixed stage of the send. None carries addresses, URIs
/// or header values, so it is safe to show to a user or to record in
/// metrics. [`RegisterDispatchKind`] is the REGISTER counterpart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum RequestDispatchKind {
    /// The request's next hop (target, proxy or route) did not resolve to an
    /// address.
    DestinationUnresolved,
    /// The request could not be built from the supplied URIs, options,
    /// headers or body.
    RequestBuildFailed,
    /// The dialog the request belongs to does not exist or is in a state that
    /// does not allow the request.
    DialogUnavailable,
    /// The dialog layer refused to admit the request: it is shutting down,
    /// at capacity, or the request's owner is already taken.
    AdmissionRefused,
    /// The client transaction for the request could not be created.
    TransactionCreateFailed,
    /// The transport did not send the request.
    SendFailed,
    /// No final response arrived before the transaction timed out.
    Timeout,
    /// Any other failure of the send.
    Other,
}

impl RequestDispatchKind {
    /// Stable lower-case label for logs and metrics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DestinationUnresolved => "destination-unresolved",
            Self::RequestBuildFailed => "request-build-failed",
            Self::DialogUnavailable => "dialog-unavailable",
            Self::AdmissionRefused => "admission-refused",
            Self::TransactionCreateFailed => "transaction-create-failed",
            Self::SendFailed => "send-failed",
            Self::Timeout => "timeout",
            Self::Other => "other",
        }
    }

    /// The same stage named by a REGISTER-shaped non-dialog send.
    pub(crate) fn from_register_kind(kind: RegisterDispatchKind) -> Self {
        match kind {
            RegisterDispatchKind::DestinationUnresolved => Self::DestinationUnresolved,
            RegisterDispatchKind::RequestBuildFailed => Self::RequestBuildFailed,
            RegisterDispatchKind::TransactionCreateFailed => Self::TransactionCreateFailed,
            RegisterDispatchKind::SendFailed => Self::SendFailed,
            RegisterDispatchKind::Timeout => Self::Timeout,
            RegisterDispatchKind::Other => Self::Other,
        }
    }

    /// Classify a dialog-layer failure by its variant and the fixed,
    /// address-free text the dialog layer writes for it.
    pub(crate) fn from_dialog_error(error: &DialogError) -> Self {
        match error {
            DialogError::ConfigError { .. }
            | DialogError::ProtocolError { .. }
            | DialogError::SdpError { .. } => Self::RequestBuildFailed,
            DialogError::RoutingError { message } => {
                if crate::errors::NoAddressCandidates::from_message(message).is_some() {
                    Self::DestinationUnresolved
                } else if message.contains("unusable Route header")
                    || message.contains("non-SIPS Contact")
                {
                    Self::RequestBuildFailed
                } else if message.starts_with("TLS proxy flow") {
                    Self::SendFailed
                } else if crate::manager::dialog_peers::is_peer_refused(error) {
                    Self::AdmissionRefused
                } else {
                    Self::Other
                }
            }
            DialogError::DialogNotFound { .. }
            | DialogError::InvalidState { .. }
            | DialogError::DialogAlreadyExists { .. } => Self::DialogUnavailable,
            DialogError::TransactionError { message } => {
                let operation = Self::operation_token(message);
                if operation.ends_with("transaction_create") {
                    Self::TransactionCreateFailed
                } else if operation.contains("admission") {
                    Self::AdmissionRefused
                } else if operation.ends_with("_send") || message.ends_with("=transport_error") {
                    Self::SendFailed
                } else {
                    Self::Other
                }
            }
            DialogError::NetworkError { .. } => Self::SendFailed,
            DialogError::TimeoutError { .. } => Self::Timeout,
            DialogError::InternalError { message, .. } => {
                if Self::operation_token(message).ends_with("_build") {
                    Self::RequestBuildFailed
                } else {
                    Self::Other
                }
            }
        }
    }

    /// The `operation=` token of the dialog layer's fixed
    /// `operation=<name>; …` diagnostics, or `""` for any other message.
    fn operation_token(message: &str) -> &str {
        message
            .strip_prefix("operation=")
            .and_then(|rest| rest.split(';').next())
            .unwrap_or_default()
    }
}

impl fmt::Display for RequestDispatchKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A request send failure with its method and typed [`RequestDispatchKind`].
///
/// Converts into the same [`ApiError`] that the matching untyped send
/// method returns.
#[derive(Clone)]
#[non_exhaustive]
pub struct RequestDispatchError {
    method: rvoip_sip_core::Method,
    kind: RequestDispatchKind,
    error: ApiError,
}

impl RequestDispatchError {
    pub(crate) fn new(
        method: rvoip_sip_core::Method,
        kind: RequestDispatchKind,
        error: ApiError,
    ) -> Self {
        Self {
            method,
            kind,
            error,
        }
    }

    pub(crate) fn from_dialog_error(method: rvoip_sip_core::Method, error: DialogError) -> Self {
        let kind = RequestDispatchKind::from_dialog_error(&error);
        Self::new(method, kind, ApiError::from(error))
    }

    /// The method of the request that failed.
    pub fn method(&self) -> &rvoip_sip_core::Method {
        &self.method
    }

    /// The stage at which the request failed.
    pub fn kind(&self) -> RequestDispatchKind {
        self.kind
    }

    /// The categorized API error for this failure.
    pub fn api_error(&self) -> &ApiError {
        &self.error
    }

    /// Discard the method and kind and keep the categorized API error.
    pub fn into_api_error(self) -> ApiError {
        self.error
    }
}

impl fmt::Display for RequestDispatchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} dispatch failed (reason={}, class={})",
            crate::transaction::safe_diagnostics::SafeMethod::new(&self.method),
            self.kind,
            self.error.diagnostic_class()
        )
    }
}

impl fmt::Debug for RequestDispatchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RequestDispatchError")
            .field(
                "method",
                &format_args!(
                    "{}",
                    crate::transaction::safe_diagnostics::SafeMethod::new(&self.method)
                ),
            )
            .field("kind", &self.kind)
            .field("error", &self.error)
            .finish()
    }
}

impl std::error::Error for RequestDispatchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

impl From<RequestDispatchError> for ApiError {
    fn from(error: RequestDispatchError) -> Self {
        error.error
    }
}

#[cfg(test)]
mod request_dispatch_kind_tests {
    use super::*;
    use rvoip_sip_core::Method;

    #[test]
    fn dialog_errors_classify_by_fixed_stage() {
        for (error, kind) in [
            (
                DialogError::routing_error("No address candidates for the exact"),
                RequestDispatchKind::Other,
            ),
            (
                DialogError::InternalError {
                    message: "operation=dialog_request_build; method=INFO; error_class=builder_error".into(),
                    context: None,
                },
                RequestDispatchKind::RequestBuildFailed,
            ),
            (
                DialogError::InternalError {
                    message: "operation=initial_invite_attempt_build; error_class=builder_error".into(),
                    context: None,
                },
                RequestDispatchKind::RequestBuildFailed,
            ),
            (
                DialogError::InternalError {
                    message: "operation=prack_build; error_class=builder_error".into(),
                    context: None,
                },
                RequestDispatchKind::RequestBuildFailed,
            ),
            (
                DialogError::InternalError {
                    message: "Failed to build BYE request".into(),
                    context: None,
                },
                RequestDispatchKind::Other,
            ),
            (
                DialogError::routing_error("Initial INVITE contains an unusable Route header"),
                RequestDispatchKind::RequestBuildFailed,
            ),
            (
                DialogError::routing_error(
                    "TLS proxy flow preparation failed before request submission",
                ),
                RequestDispatchKind::SendFailed,
            ),
            (
                DialogError::routing_error("INVITE candidate missing"),
                RequestDispatchKind::Other,
            ),
            (
                DialogError::protocol_error("BYE requires remote tag in established dialog"),
                RequestDispatchKind::RequestBuildFailed,
            ),
            (
                DialogError::DialogNotFound { id: "d".into() },
                RequestDispatchKind::DialogUnavailable,
            ),
            (
                DialogError::TransactionError {
                    message: "operation=candidate_transaction_create; method=INVITE; error_class=transaction_error".into(),
                },
                RequestDispatchKind::TransactionCreateFailed,
            ),
            (
                DialogError::TransactionError {
                    message: "operation=candidate_request_send; method=INFO; error_class=transport_error".into(),
                },
                RequestDispatchKind::SendFailed,
            ),
            (
                DialogError::TransactionError {
                    message: "operation=invite_failover_admission; error_class=capacity".into(),
                },
                RequestDispatchKind::AdmissionRefused,
            ),
            (
                DialogError::TimeoutError {
                    operation: "operation=x; error_class=setup_deadline".into(),
                },
                RequestDispatchKind::Timeout,
            ),
            (
                DialogError::NetworkError {
                    message: "n".into(),
                },
                RequestDispatchKind::SendFailed,
            ),
        ] {
            assert_eq!(RequestDispatchKind::from_dialog_error(&error), kind, "{error:?}");
        }
        for next_hop in crate::errors::NoAddressCandidates::ALL {
            assert_eq!(
                RequestDispatchKind::from_dialog_error(&DialogError::no_address_candidates(
                    next_hop
                )),
                RequestDispatchKind::DestinationUnresolved,
                "{next_hop:?}"
            );
        }
    }

    #[test]
    fn request_dispatch_error_text_is_redacted() {
        let secret = format!("dispatch-secret-{:016x}", rand::random::<u64>());
        let error = RequestDispatchError::from_dialog_error(
            Method::Extension(secret.clone()),
            DialogError::no_address_candidates(crate::errors::NoAddressCandidates::Request),
        );
        assert_eq!(error.kind(), RequestDispatchKind::DestinationUnresolved);
        for rendered in [error.to_string(), format!("{error:?}")] {
            assert!(!rendered.contains(&secret), "{rendered}");
        }
        assert_eq!(
            error.to_string(),
            "extension dispatch failed (reason=destination-unresolved, class=protocol)"
        );
        assert_eq!(ApiError::from(error).diagnostic_class(), "protocol");
    }

    #[test]
    fn register_kinds_map_to_matching_request_kinds() {
        for kind in [
            RegisterDispatchKind::DestinationUnresolved,
            RegisterDispatchKind::RequestBuildFailed,
            RegisterDispatchKind::TransactionCreateFailed,
            RegisterDispatchKind::SendFailed,
            RegisterDispatchKind::Timeout,
            RegisterDispatchKind::Other,
        ] {
            assert_eq!(
                RequestDispatchKind::from_register_kind(kind).as_str(),
                kind.as_str()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_display() {
        let config_error = ApiError::Configuration {
            message: "api-error-direct-secret-canary".to_string(),
        };
        assert_eq!(
            format!("{}", config_error),
            "SIP dialog API failed (class=configuration)"
        );

        let network_error = ApiError::Network {
            message: "api-error-direct-secret-canary".to_string(),
        };
        assert_eq!(
            format!("{}", network_error),
            "SIP dialog API failed (class=network)"
        );
    }

    #[test]
    fn every_api_error_variant_is_payload_free() {
        const CANARY: &str = "api-error-direct-secret-canary";
        let errors = [
            ApiError::Configuration {
                message: CANARY.into(),
            },
            ApiError::Network {
                message: CANARY.into(),
            },
            ApiError::Protocol {
                message: CANARY.into(),
            },
            ApiError::Dialog {
                message: CANARY.into(),
            },
            ApiError::Internal {
                message: CANARY.into(),
            },
        ];
        for error in errors {
            let rendered = format!("{error:?} {error}");
            assert!(!rendered.contains(CANARY));
            assert!(!error.diagnostic_class().is_empty());
            assert!(std::error::Error::source(&error).is_none());
        }
    }

    #[test]
    fn test_error_constructors() {
        let error = ApiError::configuration("test config error");
        match error {
            ApiError::Configuration { message } => assert_eq!(message, "test config error"),
            _ => panic!("Expected configuration error"),
        }

        let error = ApiError::network("test network error");
        match error {
            ApiError::Network { message } => assert_eq!(message, "test network error"),
            _ => panic!("Expected network error"),
        }
    }

    #[test]
    fn test_io_error_conversion() {
        let io_error =
            std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "connection refused");
        let api_error: ApiError = io_error.into();

        match api_error {
            ApiError::Network { message } => assert_eq!(message, "I/O operation failed"),
            _ => panic!("Expected network error"),
        }
    }

    #[test]
    fn test_addr_parse_error_conversion() {
        let parse_error: std::net::AddrParseError = "invalid:address"
            .parse::<std::net::SocketAddr>()
            .unwrap_err();
        let api_error: ApiError = parse_error.into();

        match api_error {
            ApiError::Configuration { message } => assert!(message.contains("Invalid address")),
            _ => panic!("Expected configuration error"),
        }
    }
}
