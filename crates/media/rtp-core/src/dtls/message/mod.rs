//! DTLS message types
//!
//! This module contains the different message types used in DTLS.

pub mod content;
pub mod extension;
pub mod handshake;
pub(crate) mod reader;

// Re-export common types for convenience
pub use content::ContentMessage;
pub use extension::Extension;
pub use handshake::HandshakeMessage;
