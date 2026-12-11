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
