use std::collections::HashMap;
use std::fmt;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use rvoip_core_traits::identity::{AuthenticatedPrincipal, AuthenticationMethod};
use rvoip_sip_core::framing::MAX_SIP_LINE_BYTES;
use rvoip_sip_policy::auth_failure::{
    AuthFailureObserver, AuthFailureScope, AuthFailureTarget, VerifiedAuthFailure,
};
use rvoip_sip_policy::ProvisionedTrunk;

use super::{
    AuthAttemptScheme, AuthFailureReason, AuthIdentity, DigestAuthenticator, SipAuthDecision,
    SipAuthScheme,
};
use crate::errors::{Result, SessionError};

static NEXT_COMMITTED_FAILURE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
pub(crate) struct DigestFailureObserver {
    observer: Arc<AuthFailureObserver>,
    scope: AuthFailureScope,
}

impl DigestFailureObserver {
    pub(crate) fn new(scope: AuthFailureScope, observer: Arc<AuthFailureObserver>) -> Self {
        Self { observer, scope }
    }

    pub(crate) fn tenant(&self) -> &str {
        self.scope.tenant_id()
    }

    pub(crate) fn record_committed(&self, source: IpAddr, target: Option<&ProvisionedTrunk>) {
        // This is called after a once-only native dispatch. A fresh process
        // sequence prevents branch reuse or another manager from aliasing it.
        let transaction = NEXT_COMMITTED_FAILURE.fetch_add(1, Ordering::Relaxed);
        let target = target
            .filter(|target| target.tenant_id() == self.tenant())
            .and_then(|target| AuthFailureTarget::new(target.issuer(), target.trunk_id()));
        self.observer.observe_failure(VerifiedAuthFailure::new(
            &self.scope,
            source,
            self.observer
                .transaction_id(&("rvoip-native-digest-failure", transaction)),
            target,
        ));
    }
}

/// Exact SIP Digest credential bindings for a provisioned listener.
///
/// Bindings are looked up after the listener's Digest verifier establishes
/// the realm and account. Owning a bound credential establishes the
/// provisioned trunk identity for subsequent route checks. Clones share
/// cumulative counters for this set of bindings.
#[derive(Clone, Default)]
pub struct SipDigestPolicyBindings {
    realms: Arc<HashMap<String, HashMap<String, ProvisionedTrunk>>>,
    counters: Arc<DigestPolicyCounters>,
}

impl fmt::Debug for SipDigestPolicyBindings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SipDigestPolicyBindings")
            .field("realm_count", &self.realms.len())
            .finish_non_exhaustive()
    }
}

/// Aggregate outcomes for one opt-in SIP Digest binding configuration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SipDigestPolicyStats {
    /// Initial challenges issued because the request supplied no credentials.
    pub initial_challenges: u64,
    /// Challenges issued to refresh a stale Digest nonce.
    pub stale_challenges: u64,
    /// Failed Digest proofs, including malformed Digest values and replays.
    pub invalid_proofs: u64,
    /// Verified Digest credentials that established a provisioned trunk.
    pub bound: u64,
    /// Verified credentials that lacked an applicable provisioned binding.
    pub unbound: u64,
}

#[derive(Default)]
struct DigestPolicyCounters {
    initial_challenges: AtomicU64,
    stale_challenges: AtomicU64,
    invalid_proofs: AtomicU64,
    bound: AtomicU64,
    unbound: AtomicU64,
}

/// Fixed Digest observations from the native verifier's completed evaluation.
#[derive(Clone, Copy)]
pub(crate) enum DigestObservation {
    None,
    InitialChallenge,
    StaleChallenge,
    InvalidProof,
    FailedProof,
}

impl DigestObservation {
    pub(super) fn from_result(
        attempt: AuthAttemptScheme,
        decision: &SipAuthDecision,
        reason: Option<&AuthFailureReason>,
        final_failure: bool,
    ) -> Self {
        let SipAuthDecision::Rejected { challenges } = decision else {
            return Self::None;
        };
        if final_failure {
            return Self::FailedProof;
        }
        match (attempt, reason) {
            (AuthAttemptScheme::Missing, Some(AuthFailureReason::MissingCredential))
                if challenges
                    .iter()
                    .any(|challenge| challenge.scheme == SipAuthScheme::Digest) =>
            {
                Self::InitialChallenge
            }
            (AuthAttemptScheme::Digest, Some(AuthFailureReason::StaleNonce)) => {
                // The static Digest compatibility verifier's reason can come
                // from its formatted challenge. Confirm the exact parameter
                // on the locally generated Digest challenge.
                let stale = challenges.iter().any(|challenge| {
                    challenge.scheme == SipAuthScheme::Digest
                        && DigestAuthenticator::parse_challenge_details(&challenge.value)
                            .is_ok_and(|details| details.stale)
                });
                if stale {
                    Self::StaleChallenge
                } else {
                    Self::InvalidProof
                }
            }
            (
                AuthAttemptScheme::Digest,
                Some(
                    AuthFailureReason::MalformedCredential
                    | AuthFailureReason::InvalidCredential
                    | AuthFailureReason::ReplayRejected,
                ),
            ) => Self::InvalidProof,
            _ => Self::None,
        }
    }
}

impl SipDigestPolicyBindings {
    /// Start with no provisioned accounts.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add an exact configured credential realm and username for a trunk.
    ///
    /// Both values must be nonempty and fit within the SIP line bound.
    /// Repeating an existing realm and username returns a configuration error.
    pub fn with_account(
        mut self,
        realm: impl Into<String>,
        username: impl Into<String>,
        trunk: ProvisionedTrunk,
    ) -> Result<Self> {
        let realm = realm.into();
        let username = username.into();
        if [&realm, &username].into_iter().any(|value| {
            value.is_empty()
                || value.len() > MAX_SIP_LINE_BYTES
                || value.chars().any(char::is_control)
        }) {
            return Err(SessionError::ConfigError(
                "invalid provisioned SIP Digest realm or username".to_string(),
            ));
        }
        let accounts = Arc::make_mut(&mut self.realms).entry(realm).or_default();
        if accounts.insert(username, trunk).is_some() {
            return Err(SessionError::ConfigError(
                "duplicate provisioned SIP Digest credential".to_string(),
            ));
        }
        Ok(self)
    }

    /// Sample cumulative outcomes without returning credential identifiers.
    pub fn stats(&self) -> SipDigestPolicyStats {
        SipDigestPolicyStats {
            initial_challenges: self.counters.initial_challenges.load(Ordering::Relaxed),
            stale_challenges: self.counters.stale_challenges.load(Ordering::Relaxed),
            invalid_proofs: self.counters.invalid_proofs.load(Ordering::Relaxed),
            bound: self.counters.bound.load(Ordering::Relaxed),
            unbound: self.counters.unbound.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn validate_tenant(&self, tenant: &str) -> Result<()> {
        if self
            .realms
            .values()
            .flat_map(|accounts| accounts.values())
            .any(|trunk| trunk.tenant_id() != tenant)
        {
            return Err(SessionError::ConfigError(
                "provisioned SIP Digest trunk must belong to the listener tenant".to_string(),
            ));
        }
        Ok(())
    }

    pub(crate) fn validate_telemetry_scope(
        &self,
        scope: &rvoip_sip_policy::telemetry::TelemetryScope,
    ) -> Result<()> {
        if scope.is_tenant_scoped()
            && self
                .realms
                .values()
                .flat_map(|accounts| accounts.values())
                .any(|trunk| !scope.matches_tenant(trunk.tenant_id()))
        {
            return Err(SessionError::ConfigError(
                "SIP Digest telemetry scope must match the provisioned tenant".into(),
            ));
        }
        Ok(())
    }

    pub(super) fn observe(&self, outcome: DigestObservation) {
        let counter = match outcome {
            DigestObservation::None => return,
            DigestObservation::InitialChallenge => &self.counters.initial_challenges,
            DigestObservation::StaleChallenge => &self.counters.stale_challenges,
            DigestObservation::InvalidProof | DigestObservation::FailedProof => {
                &self.counters.invalid_proofs
            }
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn bind_verified(
        &self,
        identity: &AuthIdentity,
        mut principal: AuthenticatedPrincipal,
        tenant: &str,
    ) -> Option<AuthenticatedPrincipal> {
        let trunk = self.lookup_verified(identity, &principal, tenant);
        let Some(trunk) = trunk else {
            self.counters.unbound.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        principal.issuer = Some(trunk.issuer().to_owned());
        principal.tenant = Some(trunk.tenant_id().to_owned());
        principal.subject = trunk.trunk_id().to_owned();
        self.counters.bound.fetch_add(1, Ordering::Relaxed);
        Some(principal)
    }

    pub(crate) fn resolve_verified_account(
        &self,
        realm: &str,
        username: &str,
    ) -> Option<&ProvisionedTrunk> {
        self.realms.get(realm)?.get(username)
    }

    fn lookup_verified(
        &self,
        identity: &AuthIdentity,
        principal: &AuthenticatedPrincipal,
        tenant: &str,
    ) -> Option<&ProvisionedTrunk> {
        if principal.method != AuthenticationMethod::SipDigest
            || principal
                .tenant
                .as_deref()
                .is_some_and(|existing| existing != tenant)
        {
            return None;
        }
        self.resolve_verified_account(identity.realm.as_deref()?, identity.username.as_deref()?)
            .filter(|trunk| trunk.tenant_id() == tenant)
    }
}
