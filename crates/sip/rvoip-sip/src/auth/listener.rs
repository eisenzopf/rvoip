//! Enforceable listener-level SIP authentication policy.

#[cfg(feature = "sip-policy")]
use super::digest_policy::{DigestFailureObserver, DigestObservation};
#[cfg(feature = "sip-policy")]
use super::{DigestAuthenticator, SipDigestPolicyBindings};
#[cfg(feature = "sip-policy")]
use rvoip_sip_dialog::transaction::SipRequestRejectionCommit;
#[cfg(feature = "sip-policy")]
use rvoip_sip_policy::auth_failure::{AuthFailureObserver, AuthFailureScope};
#[cfg(feature = "sip-policy")]
use rvoip_sip_policy::telemetry::{TelemetryAuthOutcome, TelemetryScope};

use super::{
    SipAuthContext, SipAuthService, SipAuthSource, SipPrincipalAuthDecision,
    SipPrincipalAuthEvaluation, SipTransportSecurityContext,
};
use async_trait::async_trait;
use ipnet::IpNet;
use rvoip_core_traits::identity::{AuthenticatedPrincipal, AuthenticationMethod};
use rvoip_sip_core::types::headers::HeaderAccess;
use rvoip_sip_core::{HeaderName, HeaderValue, StatusCode, TypedHeader};
use rvoip_sip_dialog::transaction::{
    SipRequestAuthorization, SipRequestIngressAuthorizer, SipRequestIngressContext,
    SipRequestRejection,
};
use rvoip_sip_transport::transport::TransportType;
use std::collections::HashMap;
use std::fmt;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const DEFAULT_AUTH_RATE_LIMIT_RETRY_AFTER_SECS: u32 = 1;
const MAX_AUTH_RATE_LIMIT_RETRY_AFTER_SECS: u32 = 3_600;

fn bounded_auth_retry_after_secs(retry_after: Option<Duration>) -> u32 {
    let retry_after = retry_after
        .unwrap_or_else(|| Duration::from_secs(DEFAULT_AUTH_RATE_LIMIT_RETRY_AFTER_SECS.into()));
    let rounded_seconds = retry_after
        .as_secs()
        .saturating_add(u64::from(retry_after.subsec_nanos() != 0));
    rounded_seconds
        .clamp(
            u64::from(DEFAULT_AUTH_RATE_LIMIT_RETRY_AFTER_SECS),
            u64::from(MAX_AUTH_RATE_LIMIT_RETRY_AFTER_SECS),
        )
        .try_into()
        .expect("bounded authentication Retry-After fits u32")
}

/// A per-source request budget applied before any other admission check.
///
/// Every source address, trusted or not, may spend `burst` requests at once
/// and then `requests_per_second` sustained; beyond that its requests are
/// dropped without a response. The budget is keyed by IP, never by port,
/// because ports are the sender's to choose. Tracking is bounded by
/// `max_tracked_sources`; when a spray of addresses fills it, the stalest
/// entries are forgotten, which errs toward admitting rather than toward
/// losing a real peer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SipSourceRateLimit {
    /// Sustained requests per second per source address.
    pub requests_per_second: f64,
    /// Requests a source may spend at once before the sustained rate applies.
    pub burst: u32,
    /// How many source addresses are tracked at once.
    pub max_tracked_sources: usize,
}

impl Default for SipSourceRateLimit {
    fn default() -> Self {
        Self {
            requests_per_second: 20.0,
            burst: 60,
            max_tracked_sources: 10_000,
        }
    }
}

impl SipSourceRateLimit {
    fn validate(&self) -> crate::errors::Result<()> {
        if self.requests_per_second <= 0.0
            || !self.requests_per_second.is_finite()
            || self.burst == 0
            || self.max_tracked_sources == 0
        {
            return Err(crate::errors::SessionError::ConfigError(
                "SIP source rate limit needs a positive rate, a non-zero burst, and a non-zero tracking bound"
                    .to_string(),
            ));
        }
        Ok(())
    }
}

/// One source's token bucket.
#[derive(Clone, Copy, Debug)]
struct SourceBucket {
    tokens: f64,
    refilled_at: Instant,
}

#[derive(Debug, Default)]
struct SourceBudgets {
    buckets: HashMap<IpAddr, SourceBucket>,
}

impl SourceBudgets {
    /// Spend one request from `source`'s bucket; `false` means the source is
    /// over budget and the request is to be dropped.
    fn admit(&mut self, limit: &SipSourceRateLimit, source: IpAddr, now: Instant) -> bool {
        if self.buckets.len() >= limit.max_tracked_sources && !self.buckets.contains_key(&source) {
            // Forget every bucket that has fully refilled; they hold no
            // information. If the map is still full, forget the stalest half.
            let full_after =
                Duration::from_secs_f64(f64::from(limit.burst) / limit.requests_per_second);
            self.buckets
                .retain(|_, bucket| now.duration_since(bucket.refilled_at) < full_after);
            if self.buckets.len() >= limit.max_tracked_sources {
                let mut by_age: Vec<(IpAddr, Instant)> = self
                    .buckets
                    .iter()
                    .map(|(address, bucket)| (*address, bucket.refilled_at))
                    .collect();
                by_age.sort_by_key(|(_, refilled_at)| *refilled_at);
                for (address, _) in by_age.iter().take(by_age.len() / 2 + 1) {
                    self.buckets.remove(address);
                }
            }
        }
        let burst = f64::from(limit.burst);
        let bucket = self.buckets.entry(source).or_insert(SourceBucket {
            tokens: burst,
            refilled_at: now,
        });
        let elapsed = now.duration_since(bucket.refilled_at).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * limit.requests_per_second).min(burst);
        bucket.refilled_at = now;
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// What the listener decided about one inbound request, for whoever counts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SipIngressOutcome {
    /// The request was admitted under a principal.
    Admitted,
    /// The request was answered with this status and not dispatched.
    Rejected {
        /// The SIP status sent to the peer.
        status: StatusCode,
    },
    /// The request was discarded without a response (over its budget).
    Dropped,
}

/// One admission decision, with the source it concerned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SipIngressEvent {
    /// The peer's address; the port is included for diagnostics only.
    pub source: std::net::SocketAddr,
    /// The request method, as sent.
    pub method: String,
    /// What was decided.
    pub outcome: SipIngressOutcome,
}

/// Receives every admission decision the listener makes.
///
/// Implementations must be cheap and must not block: an observer that counts
/// into atomics is the intended shape. A flood reaches this hook once per
/// request, so anything heavier belongs behind a channel the observer owns.
pub trait SipIngressObserver: Send + Sync + fmt::Debug {
    /// Record one decision.
    fn observe(&self, event: &SipIngressEvent);
}

/// Disabled-by-default policy enforced before a new SIP request reaches the
/// dialog layer or application callbacks.
///
/// Enabled mechanisms are alternatives. A request is accepted when its
/// transport-verified certificate fingerprint has an explicit principal,
/// its source IP belongs to an explicitly trusted CIDR with a principal, or
/// its `Authorization` header is accepted by the configured
/// [`SipAuthService`].
#[derive(Clone, Default)]
pub struct SipListenerAuthPolicy {
    enabled: bool,
    /// Ownership namespace for every principal admitted by this listener.
    ///
    /// `None` is valid only while admission is disabled. It is intentionally
    /// retained in the representation so pre-tenant builder calls remain
    /// source compatible but fail closed during validation and admission.
    tenant: Option<String>,
    auth_service: Option<SipAuthService>,
    #[cfg(feature = "sip-policy")]
    digest_policy_bindings: Option<SipDigestPolicyBindings>,
    #[cfg(feature = "sip-policy")]
    auth_failure_observer: Option<DigestFailureObserver>,
    #[cfg(feature = "sip-policy")]
    telemetry: Option<TelemetryScope>,
    trusted_sources: Vec<(IpNet, AuthenticatedPrincipal)>,
    mtls_principals: HashMap<String, AuthenticatedPrincipal>,
    /// Per-source request budget, checked before every other mechanism. The
    /// bucket state is shared by every clone of the policy, so the budget
    /// is one budget however the policy is passed around.
    source_rate_limit: Option<(SipSourceRateLimit, Arc<Mutex<SourceBudgets>>)>,
    observer: Option<Arc<dyn SipIngressObserver>>,
}

impl fmt::Debug for SipListenerAuthPolicy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SipListenerAuthPolicy")
            .field("enabled", &self.enabled)
            .field("tenant_configured", &self.tenant.is_some())
            .field("auth_service_configured", &self.auth_service.is_some())
            .field("trusted_source_count", &self.trusted_sources.len())
            .field("mtls_principal_count", &self.mtls_principals.len())
            .field(
                "source_rate_limit",
                &self.source_rate_limit.as_ref().map(|(limit, _)| *limit),
            )
            .field("observer_configured", &self.observer.is_some())
            .finish()
    }
}

impl SipListenerAuthPolicy {
    /// Preserve the historical unauthenticated listener behavior.
    pub fn disabled() -> Self {
        Self::default()
    }

    /// Legacy builder for credentials accepted by an existing Digest/Bearer
    /// [`SipAuthService`].
    ///
    /// An enabled tenantless policy fails closed. Complete migration with
    /// [`Self::with_tenant`] or prefer [`Self::authenticated_for_tenant`].
    pub fn authenticated(auth_service: SipAuthService) -> Self {
        Self {
            enabled: true,
            tenant: None,
            auth_service: Some(auth_service),
            ..Self::default()
        }
    }

    /// Legacy builder that enables this policy without header authentication.
    ///
    /// Add a tenant with [`Self::with_tenant`] plus at least one trusted CIDR
    /// or mTLS identity before coordinator startup, or prefer
    /// [`Self::enabled_for_tenant`]. A tenantless enabled policy fails closed.
    pub fn enabled() -> Self {
        Self {
            enabled: true,
            ..Self::default()
        }
    }

    /// Require credentials and bind every accepted identity to one tenant.
    ///
    /// This is the production replacement for [`Self::authenticated`]. The
    /// tenant is validated immediately: it must be 1–128 characters, already
    /// trimmed, and contain no control characters.
    pub fn authenticated_for_tenant(
        tenant: impl Into<String>,
        auth_service: SipAuthService,
    ) -> crate::errors::Result<Self> {
        Ok(Self {
            enabled: true,
            tenant: Some(validated_listener_tenant(tenant.into())?),
            auth_service: Some(auth_service),
            ..Self::default()
        })
    }

    /// Enable a tenant-bound policy for trusted-CIDR and/or mTLS mappings.
    ///
    /// At least one mechanism must still be added before coordinator startup.
    pub fn enabled_for_tenant(tenant: impl Into<String>) -> crate::errors::Result<Self> {
        Ok(Self {
            enabled: true,
            tenant: Some(validated_listener_tenant(tenant.into())?),
            ..Self::default()
        })
    }

    /// Migrate a legacy enabled policy to an explicit tenant namespace.
    ///
    /// This method is additive so existing builder chains can migrate without
    /// changing how authentication mechanisms are assembled. Static mappings
    /// are checked by [`Self::validate`] before a listener is opened.
    pub fn with_tenant(mut self, tenant: impl Into<String>) -> crate::errors::Result<Self> {
        self.tenant = Some(validated_listener_tenant(tenant.into())?);
        Ok(self)
    }

    /// The configured listener tenant, if admission is tenant-bound.
    pub fn tenant(&self) -> Option<&str> {
        self.tenant.as_deref()
    }

    /// Whether this policy contains certificate-fingerprint mappings and
    /// therefore requires transport-level client-certificate verification.
    pub fn has_verified_mtls_peers(&self) -> bool {
        !self.mtls_principals.is_empty()
    }

    /// Add Digest/Bearer header authentication as an accepted mechanism.
    pub fn with_auth_service(mut self, auth_service: SipAuthService) -> Self {
        self.enabled = true;
        self.auth_service = Some(auth_service);
        self
    }

    /// Require verified Digest accounts on this listener to bind to a
    /// provisioned trunk in its configured tenant before admission.
    ///
    /// Configure the tenant and Digest service before adding bindings.
    /// Non-Digest authentication keeps its configured behavior.
    #[cfg(feature = "sip-policy")]
    pub fn with_digest_policy_bindings(
        mut self,
        bindings: SipDigestPolicyBindings,
    ) -> crate::errors::Result<Self> {
        self.validate_digest_policy_bindings(&bindings)?;
        self.digest_policy_bindings = Some(bindings);
        Ok(self)
    }

    /// Observe final Digest failures for this listener after transaction commit.
    ///
    /// Configure a tenant and Digest verifier first. The observer's capacity
    /// and alerts have no effect on the listener's authentication decisions.
    #[cfg(feature = "sip-policy")]
    pub fn with_auth_failure_observer(
        mut self,
        listener_id: impl Into<Arc<str>>,
        observer: Arc<AuthFailureObserver>,
    ) -> crate::errors::Result<Self> {
        let tenant = self.tenant.as_deref().ok_or_else(|| {
            crate::errors::SessionError::ConfigError(
                "Digest failure observation requires an explicit listener tenant".into(),
            )
        })?;
        if !self
            .auth_service
            .as_ref()
            .is_some_and(SipAuthService::verifies_digest)
        {
            return Err(crate::errors::SessionError::ConfigError(
                "Digest failure observation requires a Digest verifier".into(),
            ));
        }
        let scope = AuthFailureScope::new(listener_id, tenant)
            .map_err(|error| crate::errors::SessionError::ConfigError(error.to_string()))?;
        self.auth_failure_observer = Some(DigestFailureObserver::new(scope, observer));
        Ok(self)
    }

    /// Trust a source network as the explicitly supplied principal.
    ///
    /// Source IP is only a selector for configured identity; it is never
    /// promoted into a principal automatically. The returned principal's
    /// method is normalized to `trusted-network` and its
    /// [`trusted_network`](AuthenticatedPrincipal::trusted_network) is set to
    /// `cidr`; its assurance is kept as supplied.
    pub fn with_trusted_cidr(mut self, cidr: IpNet, mut principal: AuthenticatedPrincipal) -> Self {
        self.enabled = true;
        principal.method = AuthenticationMethod::TrustedNetwork;
        principal.trusted_network = Some(cidr);
        self.trusted_sources.push((cidr, principal));
        self
    }

    /// Map a rustls-verified client leaf-certificate SHA-256 fingerprint to
    /// an explicit principal.
    ///
    /// The transport must have produced the fingerprint after successful
    /// `WebPkiClientVerifier` validation. The returned principal's method is
    /// normalized to `mutual-tls`.
    pub fn with_verified_mtls_peer(
        mut self,
        leaf_certificate_sha256: impl Into<String>,
        mut principal: AuthenticatedPrincipal,
    ) -> Self {
        self.enabled = true;
        principal.method = AuthenticationMethod::MutualTls;
        self.mtls_principals.insert(
            leaf_certificate_sha256.into().to_ascii_lowercase(),
            principal,
        );
        self
    }

    /// Drop requests from any source that exceeds `limit`, before any other
    /// admission check runs -- a trusted trunk included, because a trusted
    /// address is exactly the one a flood will forge.
    pub fn with_source_rate_limit(mut self, limit: SipSourceRateLimit) -> Self {
        self.source_rate_limit = Some((limit, Arc::new(Mutex::new(SourceBudgets::default()))));
        self
    }

    /// Observe completed listener authentication evaluations.
    ///
    /// A tenant-scoped handle must match the configured listener tenant.
    /// Counts include competing evaluations made before transaction publication.
    #[cfg(feature = "sip-policy")]
    pub fn with_telemetry(mut self, telemetry: TelemetryScope) -> crate::errors::Result<Self> {
        self.validate_telemetry(&telemetry)?;
        self.telemetry = Some(telemetry);
        Ok(self)
    }

    /// Report every admission decision to `observer`.
    pub fn with_ingress_observer(mut self, observer: Arc<dyn SipIngressObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Whether transaction ingress enforcement should be installed.
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Validate static policy identity mappings before opening listeners.
    pub fn validate(&self) -> crate::errors::Result<()> {
        if !self.enabled {
            return Ok(());
        }
        let tenant = self.tenant.as_deref().ok_or_else(|| {
            crate::errors::SessionError::ConfigError(
                "enabled SIP listener auth policy requires an explicit tenant; migrate with SipListenerAuthPolicy::authenticated_for_tenant, enabled_for_tenant, or with_tenant"
                    .to_string(),
            )
        })?;
        validate_listener_tenant(tenant)?;
        if let Some((limit, _)) = &self.source_rate_limit {
            limit.validate()?;
        }
        #[cfg(feature = "sip-policy")]
        if let Some(bindings) = &self.digest_policy_bindings {
            self.validate_digest_policy_bindings(bindings)?;
        }
        #[cfg(feature = "sip-policy")]
        if let Some(telemetry) = &self.telemetry {
            self.validate_telemetry(telemetry)?;
        }
        #[cfg(feature = "sip-policy")]
        if let Some(observer) = &self.auth_failure_observer {
            if observer.tenant() != tenant
                || !self
                    .auth_service
                    .as_ref()
                    .is_some_and(SipAuthService::verifies_digest)
            {
                return Err(crate::errors::SessionError::ConfigError(
                    "Digest failure observation must match the listener tenant and verifier".into(),
                ));
            }
        }
        if self.auth_service.is_none()
            && self.trusted_sources.is_empty()
            && self.mtls_principals.is_empty()
        {
            return Err(crate::errors::SessionError::ConfigError(
                "enabled SIP listener auth policy has no authentication mechanisms".to_string(),
            ));
        }
        for (_, principal) in &self.trusted_sources {
            validate_static_principal(principal, "trusted CIDR")?;
            validate_static_principal_tenant(principal, tenant, "trusted CIDR")?;
        }
        for (fingerprint, principal) in &self.mtls_principals {
            if fingerprint.len() != 64 || !fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                return Err(crate::errors::SessionError::ConfigError(
                    "mTLS leaf certificate SHA-256 fingerprint must be 64 hexadecimal characters"
                        .to_string(),
                ));
            }
            validate_static_principal(principal, "mTLS fingerprint")?;
            validate_static_principal_tenant(principal, tenant, "mTLS fingerprint")?;
        }
        Ok(())
    }

    #[cfg(feature = "sip-policy")]
    fn validate_digest_policy_bindings(
        &self,
        bindings: &SipDigestPolicyBindings,
    ) -> crate::errors::Result<()> {
        let tenant = self.tenant.as_deref().ok_or_else(|| {
            crate::errors::SessionError::ConfigError(
                "provisioned SIP Digest bindings require an explicit listener tenant".into(),
            )
        })?;
        if !self
            .auth_service
            .as_ref()
            .is_some_and(SipAuthService::verifies_digest)
        {
            return Err(crate::errors::SessionError::ConfigError(
                "provisioned SIP Digest bindings require a Digest verifier".into(),
            ));
        }
        bindings.validate_tenant(tenant)
    }

    #[cfg(feature = "sip-policy")]
    fn validate_telemetry(&self, telemetry: &TelemetryScope) -> crate::errors::Result<()> {
        if telemetry.is_tenant_scoped()
            && !self
                .tenant
                .as_deref()
                .is_some_and(|tenant| telemetry.matches_tenant(tenant))
        {
            return Err(crate::errors::SessionError::ConfigError(
                "SIP authentication telemetry scope must match the listener tenant".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn into_authorizer(self) -> Option<Arc<dyn SipRequestIngressAuthorizer>> {
        self.enabled
            .then(|| Arc::new(self) as Arc<dyn SipRequestIngressAuthorizer>)
    }

    fn mapped_transport_principal(
        &self,
        context: &SipRequestIngressContext,
    ) -> Option<AuthenticatedPrincipal> {
        if !matches!(
            context.transport_type,
            TransportType::Tls | TransportType::Wss
        ) {
            return None;
        }
        let fingerprint = context
            .connection_metadata
            .as_ref()?
            .tls_peer_identity
            .leaf_certificate_sha256
            .to_ascii_lowercase();
        self.mtls_principals.get(&fingerprint).cloned()
    }

    fn trusted_source_principal(
        &self,
        context: &SipRequestIngressContext,
    ) -> Option<AuthenticatedPrincipal> {
        self.trusted_sources
            .iter()
            .find(|(cidr, _)| cidr.contains(&context.source.ip()))
            .map(|(_, principal)| principal.clone())
    }

    fn rejection_from_challenges(
        challenges: Vec<super::SipAuthChallenge>,
    ) -> SipRequestAuthorization {
        let mut rejection = SipRequestRejection::new(StatusCode::Unauthorized)
            .with_reason("SIP listener credentials rejected");
        for challenge in challenges {
            let name = match challenge.source {
                SipAuthSource::Origin => HeaderName::WwwAuthenticate,
                SipAuthSource::Proxy => HeaderName::ProxyAuthenticate,
            };
            rejection = rejection.with_header(TypedHeader::Other(
                name,
                HeaderValue::Raw(challenge.value.into_bytes()),
            ));
        }
        SipRequestAuthorization::Rejected(rejection)
    }

    fn tenant_bound_static_principal(
        &self,
        principal: AuthenticatedPrincipal,
    ) -> Option<AuthenticatedPrincipal> {
        let tenant = self.tenant.as_deref()?;
        (principal.tenant.as_deref() == Some(tenant)).then_some(principal)
    }

    fn tenant_bound_header_principal(
        &self,
        mut principal: AuthenticatedPrincipal,
        #[cfg(feature = "sip-policy")] identity: &super::AuthIdentity,
    ) -> Option<AuthenticatedPrincipal> {
        let tenant = self.tenant.as_deref()?;
        #[cfg(feature = "sip-policy")]
        if identity.scheme == super::SipAuthScheme::Digest {
            if let Some(bindings) = &self.digest_policy_bindings {
                return bindings.bind_verified(identity, principal, tenant);
            }
        }
        match principal.tenant.as_deref() {
            Some(principal_tenant) if principal_tenant == tenant => Some(principal),
            Some(_) => None,
            None if principal.method == AuthenticationMethod::SipDigest => {
                principal.tenant = Some(tenant.to_string());
                Some(principal)
            }
            None => None,
        }
    }
}

impl SipListenerAuthPolicy {
    /// Spend one request from the source's budget, if a budget is configured.
    fn within_source_budget(&self, context: &SipRequestIngressContext) -> bool {
        let Some((limit, budgets)) = &self.source_rate_limit else {
            return true;
        };
        let mut budgets = budgets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        budgets.admit(limit, context.source.ip(), Instant::now())
    }

    fn observe(
        &self,
        request: &rvoip_sip_core::Request,
        context: &SipRequestIngressContext,
        decision: &SipRequestAuthorization,
        #[cfg(feature = "sip-policy")] telemetry_outcome: Option<TelemetryAuthOutcome>,
    ) {
        #[cfg(feature = "sip-policy")]
        if let Some(telemetry) = &self.telemetry {
            let outcome = telemetry_outcome.unwrap_or(match decision {
                SipRequestAuthorization::Authorized { .. } => TelemetryAuthOutcome::Authenticated,
                SipRequestAuthorization::Rejected(_) => TelemetryAuthOutcome::Rejected,
                SipRequestAuthorization::Dropped { .. } => TelemetryAuthOutcome::RateLimited,
            });
            telemetry.record_authentication(
                &request.method,
                context.transport_type.into(),
                context.source.ip(),
                outcome,
            );
        }
        let Some(observer) = &self.observer else {
            return;
        };
        let outcome = match decision {
            SipRequestAuthorization::Authorized { .. } => SipIngressOutcome::Admitted,
            SipRequestAuthorization::Rejected(rejection) => SipIngressOutcome::Rejected {
                status: rejection.status,
            },
            SipRequestAuthorization::Dropped { .. } => SipIngressOutcome::Dropped,
        };
        observer.observe(&SipIngressEvent {
            source: context.source,
            method: request.method().to_string(),
            outcome,
        });
    }

    #[cfg(feature = "sip-policy")]
    fn prepare_failure_observation(
        &self,
        request: &rvoip_sip_core::Request,
        context: &SipRequestIngressContext,
        authorization: Option<&str>,
    ) -> Option<SipRequestRejectionCommit> {
        use rvoip_sip_core::Method;
        let observer = self.auth_failure_observer.as_ref()?.clone();
        if !matches!(
            request.method,
            Method::Invite | Method::Options | Method::Register
        ) {
            return None;
        }
        let target = self.digest_policy_bindings.as_ref().and_then(|bindings| {
            let digest = DigestAuthenticator::parse_authorization(authorization?.trim()).ok()?;
            bindings
                .resolve_verified_account(&digest.realm, &digest.username)
                .cloned()
        });
        let source = context.source.ip();
        Some(Box::new(move || {
            observer.record_committed(source, target.as_ref());
        }))
    }

    async fn decide(
        &self,
        request: &rvoip_sip_core::Request,
        context: &SipRequestIngressContext,
        #[cfg(feature = "sip-policy")] rejection_commit: Option<
            &mut Option<SipRequestRejectionCommit>,
        >,
        #[cfg(feature = "sip-policy")] telemetry_outcome: Option<&mut Option<TelemetryAuthOutcome>>,
    ) -> SipRequestAuthorization {
        if !self.within_source_budget(context) {
            return SipRequestAuthorization::Dropped {
                reason: Some("SIP source exceeded its request budget".to_string()),
            };
        }
        if !self.enabled {
            return SipRequestAuthorization::Rejected(
                SipRequestRejection::new(StatusCode::ServerInternalError)
                    .with_reason("disabled SIP listener policy was installed"),
            );
        }

        if self.tenant.is_none() {
            return SipRequestAuthorization::Rejected(
                SipRequestRejection::new(StatusCode::ServerInternalError)
                    .with_reason("SIP listener tenant is not configured"),
            );
        }

        if let Some(principal) = self
            .mapped_transport_principal(context)
            .or_else(|| self.trusted_source_principal(context))
        {
            if principal.is_expired() {
                return SipRequestAuthorization::Rejected(
                    SipRequestRejection::new(StatusCode::Forbidden)
                        .with_reason("configured SIP listener principal is expired"),
                );
            }
            return match self.tenant_bound_static_principal(principal) {
                Some(principal) => SipRequestAuthorization::Authorized { principal },
                None => SipRequestAuthorization::Rejected(
                    SipRequestRejection::new(StatusCode::Forbidden)
                        .with_reason("SIP listener principal tenant is not authorized"),
                ),
            };
        }

        let Some(auth_service) = &self.auth_service else {
            return SipRequestAuthorization::Rejected(
                SipRequestRejection::new(StatusCode::Forbidden)
                    .with_reason("SIP listener peer is not trusted"),
            );
        };

        let authorization = request.raw_header_value(&HeaderName::Authorization);
        let transport = SipTransportSecurityContext {
            transport: Some(context.transport_type.to_string()),
            local_addr: Some(context.destination.to_string()),
            remote_addr: Some(context.source.to_string()),
            secure: matches!(
                context.transport_type,
                rvoip_sip_transport::transport::TransportType::Tls
                    | rvoip_sip_transport::transport::TransportType::Wss
            ),
            flow_id: context.flow_id.map(|flow_id| flow_id.as_u64()),
        };
        let auth_context = SipAuthContext::new()
            // Source ports are ephemeral and attacker-controlled. Aggregate
            // auth attempts by source IP so reconnecting or rotating ports
            // cannot bypass the listener's peer rate limit.
            .with_peer(rate_limit_peer(context.source))
            .with_metadata("transport", context.transport_type.to_string());
        let body = (!request.body().is_empty()).then(|| request.body());

        match auth_service
            .evaluate_principal_with_context_and_transport(
                authorization.as_deref(),
                request.method().as_str(),
                &request.uri().to_string(),
                body,
                SipAuthSource::Origin,
                &transport,
                &auth_context,
            )
            .await
        {
            Ok(SipPrincipalAuthEvaluation::Decision {
                decision:
                    SipPrincipalAuthDecision::Authorized {
                        principal,
                        #[cfg(feature = "sip-policy")]
                        identity,
                        ..
                    },
                ..
            }) if !principal.is_expired() => {
                match self.tenant_bound_header_principal(
                    principal,
                    #[cfg(feature = "sip-policy")]
                    &identity,
                ) {
                    Some(principal) => SipRequestAuthorization::Authorized { principal },
                    None => SipRequestAuthorization::Rejected(
                        SipRequestRejection::new(StatusCode::Forbidden)
                            .with_reason("SIP listener principal tenant is not authorized"),
                    ),
                }
            }
            Ok(SipPrincipalAuthEvaluation::Decision {
                decision: SipPrincipalAuthDecision::Authorized { .. },
                ..
            }) => SipRequestAuthorization::Rejected(
                SipRequestRejection::new(StatusCode::Unauthorized)
                    .with_reason("SIP listener principal is expired"),
            ),
            Ok(SipPrincipalAuthEvaluation::Decision {
                decision: SipPrincipalAuthDecision::Rejected { challenges },
                #[cfg(feature = "sip-policy")]
                digest_observation,
            }) => {
                #[cfg(feature = "sip-policy")]
                {
                    if let Some(outcome) = telemetry_outcome {
                        *outcome = Some(match digest_observation {
                            DigestObservation::InitialChallenge => {
                                TelemetryAuthOutcome::InitialChallenge
                            }
                            DigestObservation::StaleChallenge => {
                                TelemetryAuthOutcome::StaleChallenge
                            }
                            DigestObservation::FailedProof => TelemetryAuthOutcome::VerifiedFailure,
                            DigestObservation::None
                                if authorization.is_none() && !challenges.is_empty() =>
                            {
                                TelemetryAuthOutcome::InitialChallenge
                            }
                            _ => TelemetryAuthOutcome::Rejected,
                        });
                    }
                    if let Some(bindings) = &self.digest_policy_bindings {
                        bindings.observe(digest_observation);
                    }
                    if matches!(digest_observation, DigestObservation::FailedProof) {
                        if let Some(rejection_commit) = rejection_commit {
                            *rejection_commit = self.prepare_failure_observation(
                                request,
                                context,
                                authorization.as_deref(),
                            );
                        }
                    }
                }
                Self::rejection_from_challenges(challenges)
            }
            Ok(SipPrincipalAuthEvaluation::RateLimited { retry_after }) => {
                #[cfg(feature = "sip-policy")]
                if let Some(outcome) = telemetry_outcome {
                    *outcome = Some(TelemetryAuthOutcome::RateLimited);
                }
                let seconds = bounded_auth_retry_after_secs(retry_after);
                SipRequestAuthorization::Rejected(
                    SipRequestRejection::new(StatusCode::ServiceUnavailable)
                        .with_header(TypedHeader::RetryAfter(
                            rvoip_sip_core::types::retry_after::RetryAfter::new(seconds),
                        ))
                        .with_reason("SIP listener authentication rate limited"),
                )
            }
            Err(error) => {
                #[cfg(feature = "sip-policy")]
                if let Some(outcome) = telemetry_outcome {
                    *outcome = Some(TelemetryAuthOutcome::Unavailable);
                }
                SipRequestAuthorization::Rejected(
                    SipRequestRejection::new(StatusCode::ServiceUnavailable)
                        .with_reason(format!("SIP listener authentication unavailable: {error}")),
                )
            }
        }
    }
}

fn rate_limit_peer(source: std::net::SocketAddr) -> String {
    source.ip().to_string()
}

fn validated_listener_tenant(tenant: String) -> crate::errors::Result<String> {
    validate_listener_tenant(&tenant)?;
    Ok(tenant)
}

fn validate_listener_tenant(tenant: &str) -> crate::errors::Result<()> {
    let character_count = tenant.chars().count();
    if !(1..=128).contains(&character_count)
        || tenant.trim() != tenant
        || tenant.chars().any(char::is_control)
    {
        return Err(crate::errors::SessionError::ConfigError(
            "SIP listener tenant must be 1-128 characters, already trimmed, and contain no control characters"
                .to_string(),
        ));
    }
    Ok(())
}

fn validate_static_principal(
    principal: &AuthenticatedPrincipal,
    mechanism: &str,
) -> crate::errors::Result<()> {
    if principal.subject.trim().is_empty() || principal.subject.chars().any(char::is_control) {
        return Err(crate::errors::SessionError::ConfigError(format!(
            "{mechanism} principal subject must be non-empty and contain no control characters"
        )));
    }
    if principal.is_expired() {
        return Err(crate::errors::SessionError::ConfigError(format!(
            "{mechanism} principal is already expired"
        )));
    }
    Ok(())
}

fn validate_static_principal_tenant(
    principal: &AuthenticatedPrincipal,
    tenant: &str,
    mechanism: &str,
) -> crate::errors::Result<()> {
    if principal.tenant.as_deref() != Some(tenant) {
        return Err(crate::errors::SessionError::ConfigError(format!(
            "{mechanism} principal tenant must exactly match the SIP listener tenant"
        )));
    }
    Ok(())
}

#[async_trait]
impl SipRequestIngressAuthorizer for SipListenerAuthPolicy {
    async fn authorize(
        &self,
        request: &rvoip_sip_core::Request,
        context: &SipRequestIngressContext,
    ) -> SipRequestAuthorization {
        #[cfg(feature = "sip-policy")]
        let mut telemetry_outcome = None;
        let decision = self
            .decide(
                request,
                context,
                #[cfg(feature = "sip-policy")]
                None,
                #[cfg(feature = "sip-policy")]
                self.telemetry.as_ref().map(|_| &mut telemetry_outcome),
            )
            .await;
        self.observe(
            request,
            context,
            &decision,
            #[cfg(feature = "sip-policy")]
            telemetry_outcome,
        );
        decision
    }

    #[cfg(feature = "sip-policy")]
    async fn authorize_with_rejection_commit(
        &self,
        request: &rvoip_sip_core::Request,
        context: &SipRequestIngressContext,
    ) -> (SipRequestAuthorization, Option<SipRequestRejectionCommit>) {
        let mut rejection_commit = None;
        let mut telemetry_outcome = None;
        let decision = self
            .decide(
                request,
                context,
                Some(&mut rejection_commit),
                self.telemetry.as_ref().map(|_| &mut telemetry_outcome),
            )
            .await;
        self.observe(request, context, &decision, telemetry_outcome);
        (decision, rejection_commit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{
        AuthAttemptAdmission, AuthAttemptReservation, AuthAuditOutcome, AuthRateLimitKey,
        AuthRateLimitVerdict, AuthRateLimiter, BearerAuthError, BearerValidator,
        CredentialAuthError, DigestAuth, DigestAuthenticator,
    };
    use rvoip_core_traits::identity::{CredentialKind, IdentityAssurance};
    use rvoip_core_traits::ids::IdentityId;
    use rvoip_sip_core::builder::SimpleRequestBuilder;
    use rvoip_sip_core::{Method, Request};
    use rvoip_sip_transport::transport::{
        TlsPeerIdentity, TransportConnectionMetadata, TransportType,
    };
    use std::str::FromStr;

    fn principal(subject: &str, method: AuthenticationMethod) -> AuthenticatedPrincipal {
        AuthenticatedPrincipal {
            subject: subject.to_string(),
            tenant: Some("tenant-a".to_string()),
            scopes: vec!["sip:call".to_string()],
            issuer: Some("listener-test".to_string()),
            expires_at: None,
            method,
            assurance: IdentityAssurance::Identified {
                credential_kind: CredentialKind::SipDigest,
            },
            trusted_network: None,
        }
    }

    fn invite(authorization: Option<&str>) -> Request {
        let mut request = SimpleRequestBuilder::new(Method::Invite, "sip:bob@example.test")
            .unwrap()
            .from("Alice", "sip:alice@example.test", Some("alice-tag"))
            .to("Bob", "sip:bob@example.test", None)
            .call_id("listener-policy-call")
            .cseq(1)
            .via("192.0.2.10:5060", "UDP", Some("z9hG4bK.listener-policy"))
            .max_forwards(70)
            .build();
        if let Some(authorization) = authorization {
            request.headers.push(TypedHeader::Other(
                HeaderName::Authorization,
                HeaderValue::Raw(authorization.as_bytes().to_vec()),
            ));
        }
        request
    }

    fn context(source: &str, transport_type: TransportType) -> SipRequestIngressContext {
        SipRequestIngressContext::new(
            source.parse().unwrap(),
            "192.0.2.20:5060".parse().unwrap(),
            transport_type,
        )
    }

    #[derive(Clone)]
    struct DenyingRateLimiter {
        retry_after: Option<Duration>,
    }

    #[async_trait]
    impl AuthRateLimiter for DenyingRateLimiter {
        async fn check_auth_attempt(
            &self,
            _key: &AuthRateLimitKey,
        ) -> std::result::Result<AuthRateLimitVerdict, CredentialAuthError> {
            Ok(AuthRateLimitVerdict::Denied {
                retry_after: self.retry_after,
            })
        }

        async fn record_auth_result(
            &self,
            _key: &AuthRateLimitKey,
            _outcome: &AuthAuditOutcome,
        ) -> std::result::Result<(), CredentialAuthError> {
            panic!("denied listener admission must not record an auth result")
        }

        async fn reserve_auth_attempt(
            &self,
            _key: &AuthRateLimitKey,
        ) -> std::result::Result<AuthAttemptAdmission, CredentialAuthError> {
            Ok(AuthAttemptAdmission::Denied {
                retry_after: self.retry_after,
            })
        }

        async fn complete_auth_attempt(
            &self,
            _reservation: &AuthAttemptReservation,
            _outcome: &AuthAuditOutcome,
        ) -> std::result::Result<(), CredentialAuthError> {
            panic!("denied listener admission must not complete a reservation")
        }
    }

    #[test]
    fn rate_limit_peer_ignores_attacker_controlled_source_ports() {
        let first: std::net::SocketAddr = "192.0.2.42:5060".parse().unwrap();
        let rotated: std::net::SocketAddr = "192.0.2.42:65000".parse().unwrap();
        assert_eq!(rate_limit_peer(first), "192.0.2.42");
        assert_eq!(rate_limit_peer(first), rate_limit_peer(rotated));
    }

    #[test]
    fn authentication_retry_after_is_rounded_and_bounded() {
        for (retry_after, expected) in [
            (None, 1),
            (Some(Duration::ZERO), 1),
            (Some(Duration::from_nanos(1)), 1),
            (Some(Duration::from_millis(1_500)), 2),
            (Some(Duration::from_secs(3_600)), 3_600),
            (Some(Duration::from_secs(3_601)), 3_600),
            (Some(Duration::from_secs(u64::MAX)), 3_600),
        ] {
            assert_eq!(bounded_auth_retry_after_secs(retry_after), expected);
        }
    }

    #[tokio::test]
    async fn rate_limited_listener_rejects_with_bounded_retry_after_without_challenge() {
        for (retry_after, expected) in [
            (None, 1),
            (Some(Duration::from_millis(1_500)), 2),
            (Some(Duration::from_secs(86_400)), 3_600),
        ] {
            let service = SipAuthService::digest("listener")
                .with_digest_user("alice", "secret")
                .with_rate_limiter(Arc::new(DenyingRateLimiter { retry_after }));
            let policy = SipListenerAuthPolicy::authenticated_for_tenant("tenant-a", service)
                .expect("tenant-bound policy");
            let decision = policy
                .authorize(
                    &invite(None),
                    &context("192.0.2.42:5060", TransportType::Udp),
                )
                .await;
            let SipRequestAuthorization::Rejected(rejection) = decision else {
                panic!("rate-limited request was unexpectedly authorized");
            };
            assert_eq!(rejection.status, StatusCode::ServiceUnavailable);
            assert!(!rejection.headers.iter().any(|header| {
                matches!(
                    header.name(),
                    HeaderName::WwwAuthenticate | HeaderName::ProxyAuthenticate
                )
            }));
            assert!(rejection.headers.iter().any(|header| {
                matches!(header, TypedHeader::RetryAfter(value) if value.delay == expected)
            }));
        }
    }

    #[test]
    fn disabled_policy_does_not_install_an_authorizer() {
        let policy = SipListenerAuthPolicy::disabled();
        policy
            .validate()
            .expect("disabled policy remains compatible");
        assert!(policy.into_authorizer().is_none());
    }

    #[test]
    fn enabled_legacy_policy_requires_explicit_tenant_migration() {
        let legacy = SipListenerAuthPolicy::authenticated(
            SipAuthService::digest("listener").with_digest_user("alice", "secret"),
        );
        let error = legacy
            .validate()
            .expect_err("tenantless enabled policy must fail closed");
        assert!(matches!(
            error,
            crate::errors::SessionError::ConfigError(ref detail)
                if detail.contains("explicit tenant")
        ));

        let migrated = legacy
            .with_tenant("tenant-a")
            .expect("valid migration tenant");
        migrated.validate().expect("migrated policy");
    }

    #[test]
    fn tenant_construction_rejects_ambiguous_or_malformed_values() {
        for tenant in ["", " tenant-a", "tenant-a ", "tenant\na", "tenant\u{0000}a"] {
            assert!(SipListenerAuthPolicy::enabled_for_tenant(tenant).is_err());
        }
        assert!(SipListenerAuthPolicy::enabled_for_tenant("x".repeat(129)).is_err());

        let max = "é".repeat(128);
        let policy = SipListenerAuthPolicy::enabled_for_tenant(max.clone())
            .expect("limit is measured in characters");
        assert_eq!(policy.tenant(), Some(max.as_str()));
    }

    #[tokio::test]
    async fn tenantless_enabled_policy_also_fails_closed_without_startup_validation() {
        let policy = SipListenerAuthPolicy::enabled().with_trusted_cidr(
            IpNet::from_str("192.0.2.0/24").unwrap(),
            principal("trusted-gateway", AuthenticationMethod::ApiKey),
        );
        let decision = policy
            .authorize(
                &invite(None),
                &context("192.0.2.42:5060", TransportType::Udp),
            )
            .await;
        assert!(matches!(
            decision,
            SipRequestAuthorization::Rejected(ref rejection)
                if rejection.status == StatusCode::ServerInternalError
        ));
    }

    #[test]
    fn listener_policy_debug_omits_mapped_principals_selectors_and_auth_config() {
        const PRINCIPAL_CANARY: &str = "mapped-principal-secret-canary";
        const FINGERPRINT_CANARY: &str = "fingerprint-secret-canary";
        let mut mapped = principal(PRINCIPAL_CANARY, AuthenticationMethod::ApiKey);
        let mapped_tenant = format!("tenant-{PRINCIPAL_CANARY}");
        mapped.tenant = Some(mapped_tenant.clone());
        mapped.issuer = Some(format!("issuer-{PRINCIPAL_CANARY}"));
        mapped.scopes = vec![format!("scope-{PRINCIPAL_CANARY}")];

        let policy = SipListenerAuthPolicy::authenticated_for_tenant(
            mapped_tenant,
            SipAuthService::digest(PRINCIPAL_CANARY),
        )
        .expect("tenant-bound policy")
        .with_trusted_cidr("192.0.2.0/24".parse().expect("CIDR"), mapped.clone())
        .with_verified_mtls_peer(FINGERPRINT_CANARY, mapped.clone());

        let rendered = format!("{policy:?}");
        assert_eq!(
            rendered,
            "SipListenerAuthPolicy { enabled: true, tenant_configured: true, auth_service_configured: true, trusted_source_count: 1, mtls_principal_count: 1, source_rate_limit: None, observer_configured: false }"
        );
        for canary in [PRINCIPAL_CANARY, FINGERPRINT_CANARY, "192.0.2.0/24"] {
            assert!(
                !rendered.contains(canary),
                "listener auth policy leaked mapped identity data: {rendered}"
            );
        }

        // Diagnostic hardening must not alter selector or principal behavior.
        assert_eq!(policy.trusted_sources[0].1.subject, PRINCIPAL_CANARY);
        assert_eq!(
            policy
                .mtls_principals
                .get(&FINGERPRINT_CANARY.to_ascii_lowercase())
                .expect("mapped mTLS principal")
                .subject,
            PRINCIPAL_CANARY
        );
    }

    #[tokio::test]
    async fn trusted_cidr_requires_match_and_uses_explicit_principal() {
        let expected = principal("trusted-gateway", AuthenticationMethod::ApiKey);
        let policy = SipListenerAuthPolicy::enabled_for_tenant("tenant-a")
            .expect("tenant-bound policy")
            .with_trusted_cidr(IpNet::from_str("192.0.2.0/24").unwrap(), expected.clone());

        let accepted = policy
            .authorize(
                &invite(None),
                &context("192.0.2.42:5060", TransportType::Udp),
            )
            .await;
        let SipRequestAuthorization::Authorized { principal } = accepted else {
            panic!("a source in the trusted range is admitted");
        };
        assert_eq!(principal.ownership_key(), expected.ownership_key());
        assert_eq!(principal.method, AuthenticationMethod::TrustedNetwork);
        assert_eq!(
            principal.trusted_network,
            Some(IpNet::from_str("192.0.2.0/24").unwrap())
        );
        assert_eq!(principal.assurance.kind(), expected.assurance.kind());

        let rejected = policy
            .authorize(
                &invite(None),
                &context("198.51.100.42:5060", TransportType::Udp),
            )
            .await;
        assert!(matches!(
            rejected,
            SipRequestAuthorization::Rejected(ref rejection)
                if rejection.status == StatusCode::Forbidden
        ));
    }

    #[tokio::test]
    async fn trusted_cidr_principal_must_exactly_match_listener_tenant() {
        for tenant in [None, Some("tenant-b".to_string())] {
            let mut mapped = principal("trusted-gateway", AuthenticationMethod::ApiKey);
            mapped.tenant = tenant;
            let policy = SipListenerAuthPolicy::enabled_for_tenant("tenant-a")
                .expect("tenant-bound policy")
                .with_trusted_cidr(IpNet::from_str("192.0.2.0/24").unwrap(), mapped);
            assert!(policy.validate().is_err());
            let decision = policy
                .authorize(
                    &invite(None),
                    &context("192.0.2.42:5060", TransportType::Udp),
                )
                .await;
            assert!(matches!(
                decision,
                SipRequestAuthorization::Rejected(ref rejection)
                    if rejection.status == StatusCode::Forbidden
            ));
        }
    }

    #[tokio::test]
    async fn mtls_mapping_only_accepts_transport_verified_fingerprint() {
        let fingerprint = "ab".repeat(32);
        let expected = principal("mtls-gateway", AuthenticationMethod::Bearer);
        let policy = SipListenerAuthPolicy::enabled_for_tenant("tenant-a")
            .expect("tenant-bound policy")
            .with_verified_mtls_peer(fingerprint.clone(), expected.clone());
        let metadata = TransportConnectionMetadata {
            tls_peer_identity: TlsPeerIdentity {
                leaf_certificate_sha256: fingerprint,
                presented_chain_len: 2,
            },
        };

        let accepted = policy
            .authorize(
                &invite(None),
                &context("192.0.2.42:5061", TransportType::Tls).with_connection_metadata(metadata),
            )
            .await;
        assert!(matches!(
            accepted,
            SipRequestAuthorization::Authorized { principal }
                if principal.ownership_key() == expected.ownership_key()
                    && principal.method == AuthenticationMethod::MutualTls
        ));

        let rejected = policy
            .authorize(
                &invite(None),
                &context("192.0.2.42:5061", TransportType::Tls),
            )
            .await;
        assert!(matches!(
            rejected,
            SipRequestAuthorization::Rejected(ref rejection)
                if rejection.status == StatusCode::Forbidden
        ));

        let forged_metadata = TransportConnectionMetadata {
            tls_peer_identity: TlsPeerIdentity {
                leaf_certificate_sha256: "ab".repeat(32),
                presented_chain_len: 2,
            },
        };
        let rejected = policy
            .authorize(
                &invite(None),
                &context("192.0.2.42:5060", TransportType::Udp)
                    .with_connection_metadata(forged_metadata),
            )
            .await;
        assert!(matches!(
            rejected,
            SipRequestAuthorization::Rejected(ref rejection)
                if rejection.status == StatusCode::Forbidden
        ));
    }

    #[tokio::test]
    async fn mtls_principal_must_exactly_match_listener_tenant() {
        let fingerprint = "cd".repeat(32);
        let mut mapped = principal("mtls-gateway", AuthenticationMethod::Bearer);
        mapped.tenant = Some("tenant-b".to_string());
        let policy = SipListenerAuthPolicy::enabled_for_tenant("tenant-a")
            .expect("tenant-bound policy")
            .with_verified_mtls_peer(fingerprint.clone(), mapped);
        assert!(policy.validate().is_err());

        let metadata = TransportConnectionMetadata {
            tls_peer_identity: TlsPeerIdentity {
                leaf_certificate_sha256: fingerprint,
                presented_chain_len: 1,
            },
        };
        let decision = policy
            .authorize(
                &invite(None),
                &context("192.0.2.42:5061", TransportType::Tls).with_connection_metadata(metadata),
            )
            .await;
        assert!(matches!(
            decision,
            SipRequestAuthorization::Rejected(ref rejection)
                if rejection.status == StatusCode::Forbidden
        ));
    }

    #[tokio::test]
    async fn digest_header_auth_produces_canonical_principal() {
        let service = SipAuthService::digest("listener")
            .with_digest_user("alice", "correct horse battery staple");
        let challenge = service
            .challenges_async(SipAuthSource::Origin)
            .await
            .unwrap()
            .into_iter()
            .find(|challenge| challenge.scheme == super::super::SipAuthScheme::Digest)
            .unwrap();
        let challenge = DigestAuthenticator::parse_challenge(&challenge.value).unwrap();
        let computed = DigestAuth::compute_response_with_state(
            "alice",
            "correct horse battery staple",
            &challenge,
            "INVITE",
            "sip:bob@example.test",
            1,
            None,
        )
        .unwrap();
        let authorization = DigestAuth::format_authorization_with_state(
            "alice",
            &challenge,
            "sip:bob@example.test",
            &computed,
        );
        let policy = SipListenerAuthPolicy::authenticated_for_tenant("tenant-a", service)
            .expect("tenant-bound policy");

        let decision = policy
            .authorize(
                &invite(Some(&authorization)),
                &context("192.0.2.42:5060", TransportType::Udp),
            )
            .await;
        assert!(matches!(
            decision,
            SipRequestAuthorization::Authorized { principal }
                if principal.subject == "alice"
                    && principal.tenant.as_deref() == Some("tenant-a")
                    && principal.method == AuthenticationMethod::SipDigest
                    && principal.issuer.as_deref() == Some("sip-digest:listener")
        ));
    }

    struct FullPrincipalBearerValidator {
        principal: AuthenticatedPrincipal,
    }

    impl fmt::Debug for FullPrincipalBearerValidator {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter
                .debug_struct("FullPrincipalBearerValidator")
                .field("method", &self.principal.method)
                .field("assurance", &self.principal.assurance.kind())
                .field("tenant_present", &self.principal.tenant.is_some())
                .field("issuer_present", &self.principal.issuer.is_some())
                .field("scope_count", &self.principal.scopes.len())
                .finish()
        }
    }

    #[async_trait]
    impl BearerValidator for FullPrincipalBearerValidator {
        async fn validate(
            &self,
            token: &str,
        ) -> std::result::Result<IdentityAssurance, BearerAuthError> {
            if token != "valid-token" {
                return Err(BearerAuthError::Invalid("bad token".to_string()));
            }
            Ok(self.principal.assurance.clone())
        }

        async fn validate_principal(
            &self,
            token: &str,
        ) -> std::result::Result<AuthenticatedPrincipal, BearerAuthError> {
            if token != "valid-token" {
                return Err(BearerAuthError::Invalid("bad token".to_string()));
            }
            Ok(self.principal.clone())
        }
    }

    #[tokio::test]
    async fn bearer_header_auth_retains_full_validator_principal() {
        let expected = AuthenticatedPrincipal {
            subject: "bearer-user".to_string(),
            tenant: Some("tenant-42".to_string()),
            scopes: vec!["sip:call".to_string(), "calls:transfer".to_string()],
            issuer: Some("https://issuer.example".to_string()),
            expires_at: None,
            method: AuthenticationMethod::Jwt,
            assurance: IdentityAssurance::UserAuthorized {
                identity: IdentityId::from_string("identity-42"),
                user_id: IdentityId::from_string("bearer-user"),
                scopes: vec!["sip:call".to_string(), "calls:transfer".to_string()],
            },
            trusted_network: None,
        };
        let service = SipAuthService::new().with_bearer_validator(
            "listener",
            Arc::new(FullPrincipalBearerValidator {
                principal: expected.clone(),
            }),
        );
        let policy = SipListenerAuthPolicy::authenticated_for_tenant("tenant-42", service)
            .expect("tenant-bound policy");

        let decision = policy
            .authorize(
                &invite(Some("Bearer valid-token")),
                &context("192.0.2.42:5061", TransportType::Tls),
            )
            .await;
        assert!(matches!(
            decision,
            SipRequestAuthorization::Authorized { principal }
                if principal.ownership_key() == expected.ownership_key()
                    && principal.scopes == expected.scopes
                    && principal.method == AuthenticationMethod::Jwt
        ));
    }

    #[tokio::test]
    async fn bearer_principal_requires_exact_listener_tenant() {
        for tenant in [None, Some("tenant-b".to_string())] {
            let mut candidate = principal("bearer-user", AuthenticationMethod::Jwt);
            candidate.tenant = tenant;
            let service = SipAuthService::new().with_bearer_validator(
                "listener",
                Arc::new(FullPrincipalBearerValidator {
                    principal: candidate,
                }),
            );
            let policy = SipListenerAuthPolicy::authenticated_for_tenant("tenant-a", service)
                .expect("tenant-bound policy");
            let decision = policy
                .authorize(
                    &invite(Some("Bearer valid-token")),
                    &context("192.0.2.42:5061", TransportType::Tls),
                )
                .await;
            assert!(matches!(
                decision,
                SipRequestAuthorization::Rejected(ref rejection)
                    if rejection.status == StatusCode::Forbidden
            ));
        }
    }

    #[tokio::test]
    async fn missing_header_is_challenged_and_never_authorized() {
        let policy = SipListenerAuthPolicy::authenticated_for_tenant(
            "tenant-a",
            SipAuthService::digest("listener").with_digest_user("alice", "secret"),
        )
        .expect("tenant-bound policy");
        let decision = policy
            .authorize(
                &invite(None),
                &context("192.0.2.42:5060", TransportType::Udp),
            )
            .await;
        assert!(matches!(
            decision,
            SipRequestAuthorization::Rejected(ref rejection)
                if rejection.status == StatusCode::Unauthorized
                    && rejection.headers.iter().any(|header| header.name() == HeaderName::WwwAuthenticate)
        ));
    }

    #[derive(Debug, Default)]
    struct CountingObserver {
        events: Mutex<Vec<SipIngressEvent>>,
    }

    impl SipIngressObserver for CountingObserver {
        fn observe(&self, event: &SipIngressEvent) {
            self.events.lock().unwrap().push(event.clone());
        }
    }

    fn trusted_policy() -> SipListenerAuthPolicy {
        SipListenerAuthPolicy::enabled_for_tenant("tenant-a")
            .expect("tenant policy")
            .with_trusted_cidr(
                IpNet::from_str("192.0.2.0/24").unwrap(),
                principal("trunk", AuthenticationMethod::SipDigest),
            )
    }

    /// A source over its budget is dropped, not answered, and a trusted
    /// trunk is budgeted like anyone else because a trusted address is the
    /// one a flood forges.
    #[tokio::test]
    async fn a_source_over_its_budget_is_dropped_without_a_response() {
        let observer = Arc::new(CountingObserver::default());
        let policy = trusted_policy()
            .with_source_rate_limit(SipSourceRateLimit {
                requests_per_second: 1.0,
                burst: 3,
                max_tracked_sources: 16,
            })
            .with_ingress_observer(observer.clone());
        policy.validate().expect("valid policy");
        let trusted = context("192.0.2.42:5060", TransportType::Udp);
        for _ in 0..3 {
            assert!(matches!(
                policy.authorize(&invite(None), &trusted).await,
                SipRequestAuthorization::Authorized { .. }
            ));
        }
        // The fourth request from the same address is over budget: dropped,
        // whatever port it arrives from.
        let same_host_other_port = context("192.0.2.42:40000", TransportType::Udp);
        assert!(matches!(
            policy.authorize(&invite(None), &same_host_other_port).await,
            SipRequestAuthorization::Dropped { .. }
        ));
        // Another address has its own budget.
        assert!(matches!(
            policy
                .authorize(
                    &invite(None),
                    &context("192.0.2.43:5060", TransportType::Udp)
                )
                .await,
            SipRequestAuthorization::Authorized { .. }
        ));
        // An untrusted source is refused with a response while within
        // budget, and dropped once over it.
        let stranger = context("198.51.100.7:5060", TransportType::Udp);
        for _ in 0..3 {
            assert!(matches!(
                policy.authorize(&invite(None), &stranger).await,
                SipRequestAuthorization::Rejected(_)
            ));
        }
        assert!(matches!(
            policy.authorize(&invite(None), &stranger).await,
            SipRequestAuthorization::Dropped { .. }
        ));
        let events = observer.events.lock().unwrap();
        let count = |wanted: fn(&SipIngressOutcome) -> bool| {
            events.iter().filter(|event| wanted(&event.outcome)).count()
        };
        assert_eq!(count(|outcome| *outcome == SipIngressOutcome::Admitted), 4);
        assert_eq!(
            count(|outcome| matches!(outcome, SipIngressOutcome::Rejected { .. })),
            3
        );
        assert_eq!(count(|outcome| *outcome == SipIngressOutcome::Dropped), 2);
        assert!(events.iter().all(|event| event.method == "INVITE"));
    }

    /// The budget refills at the sustained rate.
    #[test]
    fn a_budget_refills_at_the_sustained_rate() {
        let limit = SipSourceRateLimit {
            requests_per_second: 10.0,
            burst: 2,
            max_tracked_sources: 4,
        };
        let source: IpAddr = "192.0.2.1".parse().unwrap();
        let mut budgets = SourceBudgets::default();
        let start = Instant::now();
        assert!(budgets.admit(&limit, source, start));
        assert!(budgets.admit(&limit, source, start));
        assert!(!budgets.admit(&limit, source, start));
        assert!(budgets.admit(&limit, source, start + Duration::from_millis(100)));
        assert!(!budgets.admit(&limit, source, start + Duration::from_millis(100)));
        // A spray of addresses beyond the tracking bound forgets the stalest
        // rather than refusing to track.
        for index in 0..8u8 {
            let address: IpAddr = format!("203.0.113.{index}").parse().unwrap();
            assert!(budgets.admit(&limit, address, start + Duration::from_secs(1)));
        }
        assert!(budgets.buckets.len() <= limit.max_tracked_sources);
    }

    #[test]
    fn a_zero_budget_is_refused_at_validation() {
        let policy = trusted_policy().with_source_rate_limit(SipSourceRateLimit {
            requests_per_second: 0.0,
            burst: 1,
            max_tracked_sources: 1,
        });
        assert!(policy.validate().is_err());
    }
}
