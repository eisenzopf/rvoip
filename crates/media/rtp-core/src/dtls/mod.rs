//! Retained, incomplete DTLS (Datagram Transport Layer Security) API
//!
//! The protocol data types and internal parsing/cryptographic primitives remain
//! available for compatibility and testing. They do not form a complete,
//! interoperable DTLS 1.2 or DTLS-SRTP stack. Public connection construction
//! validates configuration and then returns `Error::UnsupportedFeature`.

pub mod alert;
pub mod connection;
pub mod crypto;
pub mod handshake;
pub mod message;
pub mod record;
pub mod srtp;
pub mod transport;

// Re-export key public API types
pub use connection::DtlsConnection;
pub use crypto::keys::DtlsKeyingMaterial;
pub use srtp::extractor::DtlsSrtpContext;

/// DTLS protocol version
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DtlsVersion {
    /// DTLS 1.0 (equivalent to TLS 1.1)
    Dtls10 = 0xFEFF,

    /// DTLS 1.2 (equivalent to TLS 1.2)
    Dtls12 = 0xFEFD,
}

/// DTLS connection role
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DtlsRole {
    /// DTLS client role
    Client,

    /// DTLS server role
    Server,
}

/// DTLS connection configuration
#[derive(Debug, Clone)]
pub struct DtlsConfig {
    /// The DTLS role (client or server)
    pub role: DtlsRole,

    /// The DTLS protocol version
    pub version: DtlsVersion,

    /// Maximum transmission unit (MTU) size
    pub mtu: usize,

    /// Maximum number of retransmissions
    pub max_retransmissions: usize,

    /// SRTP profiles to offer/accept
    pub srtp_profiles: Vec<crate::srtp::SrtpCryptoSuite>,
}

impl Default for DtlsConfig {
    fn default() -> Self {
        Self {
            role: DtlsRole::Client,
            version: DtlsVersion::Dtls12,
            mtu: 1200,
            max_retransmissions: 5,
            srtp_profiles: vec![
                crate::srtp::SRTP_AES128_CM_SHA1_80,
                crate::srtp::SRTP_AES128_CM_SHA1_32,
            ],
        }
    }
}

impl DtlsConfig {
    /// Validate that every configured SRTP profile can actually be used.
    pub fn validate(&self) -> Result<()> {
        if self.srtp_profiles.is_empty() {
            return Err(crate::error::Error::InvalidParameter(
                "at least one implemented SRTP profile is required".to_string(),
            ));
        }
        for profile in &self.srtp_profiles {
            profile.validate()?;
            if profile != &crate::srtp::SRTP_AES128_CM_SHA1_80
                && profile != &crate::srtp::SRTP_AES128_CM_SHA1_32
            {
                return Err(crate::Error::UnsupportedFeature(format!(
                    "SRTP suite {profile:?} is not implemented for DTLS-SRTP"
                )));
            }
        }
        Ok(())
    }
}

/// Result type for DTLS operations
pub type Result<T> = std::result::Result<T, crate::error::Error>;

/// Creates a new DTLS connection with the given configuration
///
/// # Arguments
/// * `config` - The DTLS connection configuration
///
/// # Returns
/// A typed unsupported-feature error after validating the configuration. The
/// signature is retained so callers can handle this release's fail-closed
/// behavior without a panic.
pub async fn create_connection(config: DtlsConfig) -> Result<DtlsConnection> {
    config.validate()?;

    Err(crate::error::Error::UnsupportedFeature(
        "DTLS connection construction is not supported in this release".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn construction_fails_without_panicking() {
        let Err(error) = create_connection(DtlsConfig::default()).await else {
            panic!("incomplete DTLS must fail closed");
        };
        assert!(matches!(error, crate::Error::UnsupportedFeature(_)));
    }

    #[tokio::test]
    async fn construction_rejects_unimplemented_gcm_profile_first() {
        let mut config = DtlsConfig::default();
        config.srtp_profiles = vec![crate::srtp::SRTP_AEAD_AES_128_GCM];
        let Err(error) = create_connection(config).await else {
            panic!("AES-GCM must not be negotiated as AES-CM");
        };
        assert!(
            matches!(error, crate::Error::UnsupportedFeature(message) if message.contains("AES-GCM"))
        );
    }

    #[test]
    fn incomplete_constructor_is_test_only() {
        let connection = connection::DtlsConnection::new_for_test(DtlsConfig::default());
        assert_eq!(connection.state(), connection::ConnectionState::New);
    }

    /// A ClientHello body that ends right after an empty cipher-suite list.
    /// The first byte is the handshake type; the rest is the message body.
    /// It used to panic in `ClientHello::parse` when the compression-method
    /// length was read past the end of the buffer.
    const TRUNCATED_CLIENT_HELLO: &[u8] =
        include_bytes!("../../tests/fixtures/dtls/clienthello_ends_after_cipher_suites.bin");

    /// Wrap a handshake body in a handshake header and a DTLS 1.2 record.
    fn handshake_record(msg_type: u8, body: &[u8]) -> Vec<u8> {
        let body_len = (body.len() as u32).to_be_bytes();
        let mut handshake = vec![msg_type];
        handshake.extend_from_slice(&body_len[1..]); // length
        handshake.extend_from_slice(&[0, 0]); // message_seq
        handshake.extend_from_slice(&[0, 0, 0]); // fragment_offset
        handshake.extend_from_slice(&body_len[1..]); // fragment_length
        handshake.extend_from_slice(body);

        let mut record = vec![22, 0xfe, 0xfd, 0, 0, 0, 0, 0, 0, 0, 0];
        record.extend_from_slice(&(handshake.len() as u16).to_be_bytes());
        record.extend_from_slice(&handshake);
        record
    }

    #[tokio::test]
    async fn connection_rejects_truncated_client_hello_without_panicking() {
        let (msg_type, body) = TRUNCATED_CLIENT_HELLO
            .split_first()
            .expect("fixture is not empty");
        let packet = handshake_record(*msg_type, body);

        let config = DtlsConfig {
            role: DtlsRole::Server,
            ..DtlsConfig::default()
        };
        let mut connection = connection::DtlsConnection::new_for_test(config);

        let error = connection
            .process_packet(&packet)
            .await
            .expect_err("a truncated ClientHello must be rejected");
        assert!(
            matches!(error, crate::Error::PacketTooShort),
            "the parse itself must fail, got {error:?}"
        );
    }

    #[tokio::test]
    async fn connection_survives_every_prefix_of_a_client_hello_record() {
        let hello = message::handshake::ClientHello::with_defaults(DtlsVersion::Dtls12)
            .serialize()
            .expect("default ClientHello serializes");
        let config = DtlsConfig {
            role: DtlsRole::Server,
            ..DtlsConfig::default()
        };

        for len in 0..hello.len() {
            let packet = handshake_record(1, &hello[..len]);
            let mut connection = connection::DtlsConnection::new_for_test(config.clone());
            let _ = connection.process_packet(&packet).await;
        }
    }
}
