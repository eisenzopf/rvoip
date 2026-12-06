use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::fmt;

use rvoip_sip_core::Message;
use rvoip_sip_policy::{ProvisionedTrunk, VerifiedPrincipal};

use super::{TransportEvent, TransportType};

/// Exact leaf certificate bindings for requests received by a TLS or WSS listener.
///
/// Populate this table from trusted provisioning and use it only with events
/// from that listener. Each fingerprint maps to a single tenant and trunk
/// within the table. Route authorization still needs a grant for the operation.
#[derive(Clone, Default)]
pub struct TlsPolicyBindings {
    trunks: HashMap<String, ProvisionedTrunk>,
}

impl fmt::Debug for TlsPolicyBindings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsPolicyBindings")
            .field("binding_count", &self.trunks.len())
            .finish_non_exhaustive()
    }
}

impl TlsPolicyBindings {
    /// Add the SHA-256 leaf certificate fingerprint of a provisioned peer.
    ///
    /// Accepts exactly 64 hexadecimal digits. Duplicate fingerprints are
    /// rejected, including spellings that differ only in case.
    pub fn insert(
        &mut self,
        fingerprint: &str,
        trunk: ProvisionedTrunk,
    ) -> Result<(), TlsPolicyBindingError> {
        if fingerprint.len() != 64 || !fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(TlsPolicyBindingError::InvalidFingerprint);
        }
        match self.trunks.entry(fingerprint.to_ascii_lowercase()) {
            Entry::Vacant(entry) => {
                entry.insert(trunk);
                Ok(())
            }
            Entry::Occupied(_) => Err(TlsPolicyBindingError::DuplicateFingerprint),
        }
    }

    /// Resolve the verified peer of this exact received request.
    ///
    /// The native TLS and WSS listeners attach verified client certificate
    /// metadata from the accepted flow. Use the event from the transport
    /// boundary or an equivalent trusted transport adapter. Select this table
    /// using the configured receive path. SIP fields, source addresses and
    /// dialed TLS server certificates cannot provide this proof.
    pub fn verified_principal<'a>(
        &'a self,
        event: &'a TransportEvent,
    ) -> Option<VerifiedPrincipal<'a>> {
        let TransportEvent::MessageReceived {
            message: Message::Request(_),
            transport_type: TransportType::Tls | TransportType::Wss,
            flow_id: Some(_),
            connection_metadata: Some(metadata),
            ..
        } = event
        else {
            return None;
        };
        let identity = &metadata.tls_peer_identity;
        self.trunks
            .get(identity.leaf_certificate_sha256.as_str())
            .map(ProvisionedTrunk::verified_principal)
    }
}

/// Invalid or ambiguous TLS peer provisioning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TlsPolicyBindingError {
    /// Expected a SHA-256 fingerprint encoded as 64 hexadecimal characters.
    InvalidFingerprint,
    /// The fingerprint already has a provisioned binding in this table.
    DuplicateFingerprint,
}

impl fmt::Display for TlsPolicyBindingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFingerprint => f.write_str("invalid TLS peer SHA-256 fingerprint"),
            Self::DuplicateFingerprint => f.write_str("duplicate TLS peer certificate binding"),
        }
    }
}

impl std::error::Error for TlsPolicyBindingError {}
