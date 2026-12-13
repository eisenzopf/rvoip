//! # Auth-Core - Authentication and Authorization Primitives for RVoIP
//!
//! `rvoip-auth-core` provides cryptographic and token-validation primitives
//! used across the RVoIP workspace. It does not own SIP dialog state, SIP
//! request retry orchestration, or `WWW-Authenticate` / `Authorization` header
//! routing. The SIP application layer in `rvoip-sip` owns those protocol
//! workflows and calls into this crate for the underlying algorithms.
//!
//! ## SIP Digest Primitives
//!
//! [`DigestAuthenticator`] generates Digest challenges and validates Digest
//! responses. [`DigestClient`] computes UAC responses for challenges. They are
//! used by `rvoip-sip` for SIP Digest over `401 WWW-Authenticate` /
//! `Authorization` and `407 Proxy-Authenticate` / `Proxy-Authorization`.
//!
//! Supported Digest algorithms are MD5, MD5-sess, SHA-256, SHA-256-sess,
//! SHA-512-256, and SHA-512-256-sess. An omitted Digest `algorithm` defaults
//! to MD5 for legacy SIP/PBX compatibility; unknown algorithms fail instead of
//! silently downgrading.
//!
//! ## Bearer and Token Validators
//!
//! [`BearerValidator`] is the common async validation trait for Bearer tokens.
//! Its source-compatible [`BearerValidator::validate_credential`] method
//! returns [`ValidatedBearer`] when adapters also need a bounded token ID and
//! issue time for revocation, replay, or lease enforcement.
//! [`JwtValidator`], [`JwksJwtValidator`], [`OAuth2IntrospectionValidator`],
//! and [`AAuthValidator`] are concrete validator families that can be plugged
//! into `rvoip-sip`'s `SipAuthService` for UAS-side SIP Bearer validation.
//! JWT and JWKS validators can optionally call [`TokenRevocationChecker`] with
//! token `jti` context after signature, issuer, audience, and expiry checks.
//!
//! ## Provider Contracts
//!
//! Protocol crates and applications use provider traits to integrate with
//! users-core, Keycloak/OIDC, LDAP/AD, Redis, IMS infrastructure, or custom
//! services without coupling protocol code to a database. These contracts
//! include [`PasswordVerifier`], [`DigestSecretProvider`], [`ApiKeyVerifier`],
//! [`TokenRevocationChecker`], [`DigestReplayStore`], [`AuthAuditSink`], and
//! [`AuthRateLimiter`].
//!
//! ## Other Auth Building Blocks
//!
//! The crate also includes DPoP validation ([`DpopValidator`]) and HTTP
//! Message Signatures style envelope verification ([`Sig9421Verifier`]).
//! These are standalone primitives; protocol-specific negotiation and retry
//! behavior belongs in the crate that owns that protocol surface.

pub mod aauth;
pub mod bearer;
pub mod dpop;
pub mod error;
pub mod introspection;
pub mod jwks;
pub mod jwt;
pub mod providers;
pub mod sig9421;
pub mod sip_digest;
pub mod types;

pub use aauth::{AAuthValidator, ActorClaims, ActorTokenValidator};
pub use bearer::{
    bearer_stub, ensure_principal_active, ensure_principal_binding, parse_bearer_authorization,
    AuthenticatedPrincipal, AuthenticationMethod, BearerAuthError, BearerValidator,
    PrincipalOwnershipKey, ValidatedBearer, MAX_BEARER_AUTHORIZATION_BYTES,
    MAX_BEARER_ISSUER_BYTES, MAX_BEARER_SUBJECT_BYTES, MAX_BEARER_TENANT_BYTES,
    MAX_BEARER_TOKEN_ID_BYTES,
};
pub use dpop::{
    jwk_thumbprint, DpopError, DpopProof, DpopValidator, ValidatedDpop, DEFAULT_IAT_LEEWAY,
    DEFAULT_JTI_CACHE_CAPACITY,
};
pub use error::{AuthError, Result};
pub use introspection::OAuth2IntrospectionValidator;
pub use jwks::{JwksJwtValidator, DEFAULT_JWKS_CACHE_TTL};
pub use jwt::JwtValidator;
pub use providers::{
    ApiKeyVerifier, AuthAttemptAdmission, AuthAttemptReservation, AuthAuditEvent, AuthAuditOutcome,
    AuthAuditScheme, AuthAuditSink, AuthFailureReason, AuthRateLimitKey, AuthRateLimitKind,
    AuthRateLimitVerdict, AuthRateLimiter, CredentialAuthError, DigestNonceStatus,
    DigestReplayStore, DigestSecret, DigestSecretProvider, PasswordVerifier,
    TokenRevocationChecker, TokenRevocationContext, TokenRevocationStatus,
};
pub use sig9421::{
    EnvelopeSignature, InMemorySignatureReplayStore, KeyResolver, ReplayConsumeError,
    ResolvedVerificationKey, Sig9421Error, Sig9421Verifier, SignatureClock, SignatureReplayStore,
    SignatureVerificationContext, StaticKeyResolver, SystemSignatureClock,
    DEFAULT_MAX_SIGNED_ENVELOPE_BYTES, DEFAULT_REPLAY_CACHE_CAPACITY, DEFAULT_SIG_CLOCK_SKEW,
    DEFAULT_SIG_REPLAY_TTL,
};
pub use sip_digest::{
    DigestAlgorithm, DigestAuthenticator, DigestChallenge, DigestChallengeDetails, DigestClient,
    DigestComputed, DigestResponse,
};

/// Start a reqwest client builder whose TLS runs on the ring rustls provider.
///
/// reqwest is built with `rustls-no-provider`, so on its own it would read the
/// process-level rustls default. It is handed a ready `ClientConfig` instead:
/// the provider is named explicitly, and nothing is read from or installed as
/// the process default. Server certificates are checked by the platform
/// verifier, as reqwest's own rustls backend does; if that verifier cannot be
/// initialised, `ClientBuilder::build` returns the error.
pub(crate) fn ring_http_client_builder() -> reqwest::ClientBuilder {
    match ring_https_client_config() {
        Ok(config) => reqwest::Client::builder().tls_backend_preconfigured(config),
        // An unrecognised preconfigured backend makes `build()` fail, which
        // is where reqwest reports its own TLS initialisation errors.
        Err(_) => reqwest::Client::builder().tls_backend_preconfigured(()),
    }
}

/// The HTTPS client configuration behind [`ring_http_client_builder`].
fn ring_https_client_config() -> std::result::Result<rustls::ClientConfig, rustls::Error> {
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let verifier = rustls_platform_verifier::Verifier::new(provider.clone())?;
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(std::sync::Arc::new(verifier))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(config)
}
