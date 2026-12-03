use std::fmt;

use crate::{VerifiedPrincipal, MAX_PRINCIPAL_COMPONENT_BYTES};

/// Canonical ownership of a provisioned trunk, independent of its credentials.
#[derive(Clone, PartialEq, Eq)]
pub struct ProvisionedTrunk {
    issuer: String,
    tenant_id: String,
    trunk_id: String,
}

impl ProvisionedTrunk {
    /// Set the canonical issuer, tenant and trunk identifiers from provisioning.
    ///
    /// Each identifier must already be trimmed, contain no control characters,
    /// and have between one and [`MAX_PRINCIPAL_COMPONENT_BYTES`] UTF-8 bytes.
    pub fn new(
        issuer: impl Into<String>,
        tenant_id: impl Into<String>,
        trunk_id: impl Into<String>,
    ) -> Result<Self, InvalidProvisionedTrunk> {
        let issuer = issuer.into();
        let tenant_id = tenant_id.into();
        let trunk_id = trunk_id.into();
        if [&issuer, &tenant_id, &trunk_id].into_iter().any(|part| {
            part.is_empty()
                || part.len() > MAX_PRINCIPAL_COMPONENT_BYTES
                || part.trim() != part
                || part.chars().any(char::is_control)
        }) {
            return Err(InvalidProvisionedTrunk);
        }
        Ok(Self {
            issuer,
            tenant_id,
            trunk_id,
        })
    }

    /// Canonical issuer configured by provisioning.
    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    /// Tenant owning the provisioned trunk.
    pub fn tenant_id(&self) -> &str {
        &self.tenant_id
    }

    /// Canonical trunk identifier in the issuer and tenant namespace.
    pub fn trunk_id(&self) -> &str {
        &self.trunk_id
    }

    /// Borrow the policy identity after verifying the credential mapped here.
    ///
    /// Authentication adapters call this only after successful verification
    /// and exact lookup of the accepted credential in trusted provisioning.
    pub fn verified_principal(&self) -> VerifiedPrincipal<'_> {
        VerifiedPrincipal::new(self.issuer(), self.tenant_id(), self.trunk_id())
    }
}

impl fmt::Debug for ProvisionedTrunk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProvisionedTrunk").finish_non_exhaustive()
    }
}

/// A provisioning record has an invalid canonical identity component.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidProvisionedTrunk;

impl fmt::Display for InvalidProvisionedTrunk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid canonical issuer, tenant or trunk identifier")
    }
}

impl std::error::Error for InvalidProvisionedTrunk {}
