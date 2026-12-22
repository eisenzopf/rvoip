//! Keycloak/OIDC helpers for RVoIP authentication.
//!
//! This crate is optional. Core protocol crates should depend on
//! `rvoip-auth-core` traits, while applications that use Keycloak can use this
//! extension to build validators and test clients from Keycloak realm settings.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rvoip_auth_core::{
    AuthenticatedPrincipal, BearerAuthError, BearerValidator, JwksJwtValidator,
    OAuth2IntrospectionValidator,
};
use rvoip_core_traits::identity::IdentityAssurance;
use serde::Deserialize;
use thiserror::Error;
use url::Url;

/// Keycloak realm/client configuration.
#[derive(Clone)]
pub struct KeycloakConfig {
    pub base_url: Url,
    pub realm: String,
    pub client_id: String,
    pub client_secret: Option<String>,
    pub audience: Option<String>,
    pub jwks_cache_ttl: Option<Duration>,
}

impl fmt::Debug for KeycloakConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("KeycloakConfig")
            .field("base_url", &self.base_url)
            .field("realm", &self.realm)
            .field("client_id", &self.client_id)
            .field("client_secret_present", &self.client_secret.is_some())
            .field("audience", &self.audience)
            .field("jwks_cache_ttl", &self.jwks_cache_ttl)
            .finish()
    }
}

impl KeycloakConfig {
    /// Build a Keycloak config from the base server URL and realm.
    pub fn new(base_url: Url, realm: impl Into<String>, client_id: impl Into<String>) -> Self {
        Self {
            base_url,
            realm: realm.into(),
            client_id: client_id.into(),
            client_secret: None,
            audience: None,
            jwks_cache_ttl: None,
        }
    }

    pub fn with_client_secret(mut self, secret: impl Into<String>) -> Self {
        self.client_secret = Some(secret.into());
        self
    }

    pub fn with_audience(mut self, audience: impl Into<String>) -> Self {
        self.audience = Some(audience.into());
        self
    }

    /// Override JWKS cache TTL for validators created from this config.
    pub fn with_jwks_cache_ttl(mut self, ttl: Duration) -> Self {
        self.jwks_cache_ttl = Some(ttl);
        self
    }

    pub fn token_url(&self) -> Result<Url, KeycloakError> {
        self.realm_url("protocol/openid-connect/token")
    }

    pub fn jwks_url(&self) -> Result<Url, KeycloakError> {
        self.realm_url("protocol/openid-connect/certs")
    }

    pub fn discovery_url(&self) -> Result<Url, KeycloakError> {
        self.realm_url(".well-known/openid-configuration")
    }

    pub fn issuer_url(&self) -> Result<Url, KeycloakError> {
        self.realm_url("")
    }

    pub async fn discover(&self) -> Result<KeycloakOidcProvider, KeycloakError> {
        KeycloakOidcProvider::discover(self.clone()).await
    }

    fn realm_url(&self, suffix: &str) -> Result<Url, KeycloakError> {
        let mut url = self.base_url.clone();
        let base_path = url.path().trim_end_matches('/');
        let suffix = suffix.trim_start_matches('/');
        let path = if suffix.is_empty() {
            format!("{base_path}/realms/{}", self.realm)
        } else {
            format!("{base_path}/realms/{}/{suffix}", self.realm)
        };
        url.set_path(&path);
        require_secure_endpoint(&url, "Keycloak realm")?;
        Ok(url)
    }
}

fn require_secure_endpoint(url: &Url, purpose: &str) -> Result<(), KeycloakError> {
    if url.scheme() == "https" {
        return Ok(());
    }

    let is_loopback_http = url.scheme() == "http"
        && match url.host() {
            Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
            Some(url::Host::Ipv4(address)) => address.is_loopback(),
            Some(url::Host::Ipv6(address)) => address.is_loopback(),
            None => false,
        };
    if is_loopback_http {
        return Ok(());
    }

    Err(KeycloakError::Config(format!(
        "{purpose} endpoint must use HTTPS; plain HTTP is allowed only for loopback development endpoints"
    )))
}

fn validate_provider_metadata(metadata: &OidcProviderMetadata) -> Result<(), KeycloakError> {
    let issuer = Url::parse(&metadata.issuer)?;
    require_secure_endpoint(&issuer, "OIDC issuer")?;
    require_secure_endpoint(&metadata.jwks_uri, "OIDC JWKS")?;
    require_secure_endpoint(&metadata.token_endpoint, "OIDC token")?;
    if let Some(endpoint) = metadata.authorization_endpoint.as_ref() {
        require_secure_endpoint(endpoint, "OIDC authorization")?;
    }
    if let Some(endpoint) = metadata.introspection_endpoint.as_ref() {
        require_secure_endpoint(endpoint, "OIDC introspection")?;
    }
    if let Some(endpoint) = metadata.revocation_endpoint.as_ref() {
        require_secure_endpoint(endpoint, "OIDC revocation")?;
    }
    Ok(())
}

/// OIDC discovery metadata used by RVoIP validators.
#[derive(Debug, Clone, Deserialize)]
pub struct OidcProviderMetadata {
    pub issuer: String,
    pub jwks_uri: Url,
    pub token_endpoint: Url,
    #[serde(default)]
    pub authorization_endpoint: Option<Url>,
    #[serde(default)]
    pub introspection_endpoint: Option<Url>,
    #[serde(default)]
    pub revocation_endpoint: Option<Url>,
}

/// Discovered Keycloak/OIDC provider configuration.
#[derive(Debug, Clone)]
pub struct KeycloakOidcProvider {
    config: KeycloakConfig,
    metadata: OidcProviderMetadata,
    client: reqwest::Client,
}

impl KeycloakOidcProvider {
    /// Fetch `.well-known/openid-configuration` for a Keycloak realm.
    pub async fn discover(config: KeycloakConfig) -> Result<Self, KeycloakError> {
        let client = crate::ring_http_client();
        let metadata = client
            .get(config.discovery_url()?)
            .send()
            .await?
            .error_for_status()?
            .json::<OidcProviderMetadata>()
            .await?;
        validate_provider_metadata(&metadata)?;

        Ok(Self {
            config,
            metadata,
            client,
        })
    }

    /// Return the discovered provider metadata.
    pub fn metadata(&self) -> &OidcProviderMetadata {
        &self.metadata
    }

    /// Build a Bearer validator from discovered issuer and JWKS metadata.
    pub fn bearer_validator(&self) -> Result<KeycloakBearerValidator, KeycloakError> {
        KeycloakBearerValidator::from_metadata(&self.config, &self.metadata)
    }

    /// Build an OAuth2 introspection Bearer validator from discovered metadata.
    ///
    /// Keycloak advertises `introspection_endpoint` for confidential clients.
    /// When a client secret is configured, HTTP Basic client authentication is
    /// applied. The validator enforces the discovered issuer and configured
    /// audience when present.
    pub fn introspection_validator(&self) -> Result<OAuth2IntrospectionValidator, KeycloakError> {
        let endpoint = self
            .metadata
            .introspection_endpoint
            .clone()
            .ok_or_else(|| {
                KeycloakError::Config(
                    "OIDC provider metadata does not include introspection_endpoint".to_string(),
                )
            })?;
        require_secure_endpoint(&endpoint, "OIDC introspection")?;
        let mut validator = OAuth2IntrospectionValidator::new(endpoint)
            .with_issuer([self.metadata.issuer.as_str()]);
        if let Some(audience) = self.config.audience.as_ref() {
            validator = validator.with_audience([audience.as_str()]);
        }
        if let Some(secret) = self.config.client_secret.as_ref() {
            validator =
                validator.with_basic_client_auth(self.config.client_id.clone(), secret.clone());
        }
        Ok(validator)
    }

    /// Check that the discovered JWKS endpoint is reachable.
    pub async fn health_check(&self) -> Result<KeycloakHealth, KeycloakError> {
        self.client
            .get(self.metadata.jwks_uri.clone())
            .send()
            .await?
            .error_for_status()?;
        Ok(KeycloakHealth {
            issuer: self.metadata.issuer.clone(),
            jwks_uri: self.metadata.jwks_uri.clone(),
            jwks_reachable: true,
            introspection_endpoint: self.metadata.introspection_endpoint.clone(),
            revocation_endpoint: self.metadata.revocation_endpoint.clone(),
            audience: self.config.audience.clone(),
        })
    }
}

/// Result from a lightweight Keycloak provider health check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeycloakHealth {
    pub issuer: String,
    pub jwks_uri: Url,
    pub jwks_reachable: bool,
    pub introspection_endpoint: Option<Url>,
    pub revocation_endpoint: Option<Url>,
    pub audience: Option<String>,
}

/// Keycloak-backed Bearer validator using the realm JWKS endpoint.
pub struct KeycloakBearerValidator {
    inner: Arc<dyn BearerValidator>,
}

impl KeycloakBearerValidator {
    pub fn new(config: &KeycloakConfig) -> Result<Self, KeycloakError> {
        let issuer = config.issuer_url()?.to_string();
        let mut validator = JwksJwtValidator::new(config.jwks_url()?).with_issuer([issuer]);
        if let Some(ttl) = config.jwks_cache_ttl {
            validator = validator.with_cache_ttl(ttl);
        }
        if let Some(audience) = config.audience.as_ref() {
            validator = validator.with_audience([audience.as_str()]);
        }
        Ok(Self {
            inner: Arc::new(validator),
        })
    }

    pub fn from_metadata(
        config: &KeycloakConfig,
        metadata: &OidcProviderMetadata,
    ) -> Result<Self, KeycloakError> {
        validate_provider_metadata(metadata)?;
        let mut validator = JwksJwtValidator::new(metadata.jwks_uri.clone())
            .with_issuer([metadata.issuer.as_str()]);
        if let Some(ttl) = config.jwks_cache_ttl {
            validator = validator.with_cache_ttl(ttl);
        }
        if let Some(audience) = config.audience.as_ref() {
            validator = validator.with_audience([audience.as_str()]);
        }
        Ok(Self {
            inner: Arc::new(validator),
        })
    }

    pub fn into_arc(self) -> Arc<dyn BearerValidator> {
        Arc::new(self)
    }
}

#[async_trait]
impl BearerValidator for KeycloakBearerValidator {
    async fn validate(&self, token: &str) -> Result<IdentityAssurance, BearerAuthError> {
        self.inner.validate(token).await
    }

    async fn validate_principal(
        &self,
        token: &str,
    ) -> Result<AuthenticatedPrincipal, BearerAuthError> {
        self.inner.validate_principal(token).await
    }
}

/// Small password-grant client for local integration fixtures.
///
/// This is meant for tests and demos. Production applications should use their
/// normal OAuth/OIDC login flow rather than collecting user passwords in SIP
/// services.
#[derive(Clone)]
pub struct KeycloakPasswordGrantClient {
    config: KeycloakConfig,
    client: reqwest::Client,
}

impl KeycloakPasswordGrantClient {
    pub fn new(config: KeycloakConfig) -> Self {
        Self {
            config,
            client: crate::ring_http_client(),
        }
    }

    pub async fn access_token(
        &self,
        username: &str,
        password: &str,
    ) -> Result<String, KeycloakError> {
        let mut form = vec![
            ("grant_type", "password".to_string()),
            ("client_id", self.config.client_id.clone()),
            ("username", username.to_string()),
            ("password", password.to_string()),
        ];
        if let Some(secret) = self.config.client_secret.as_ref() {
            form.push(("client_secret", secret.clone()));
        }
        let token = self
            .client
            .post(self.config.token_url()?)
            .form(&form)
            .send()
            .await?
            .error_for_status()?
            .json::<TokenResponse>()
            .await?;
        Ok(token.access_token)
    }

    pub async fn access_token_with_retry(
        &self,
        username: &str,
        password: &str,
        attempts: usize,
        delay: Duration,
    ) -> Result<String, KeycloakError> {
        let mut last_error = None;
        for _ in 0..attempts {
            match self.access_token(username, password).await {
                Ok(token) => return Ok(token),
                Err(err) => last_error = Some(err),
            }
            tokio_sleep(delay).await;
        }
        Err(last_error.unwrap_or(KeycloakError::Unavailable(
            "no token attempts were made".to_string(),
        )))
    }
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
}

#[derive(Debug, Error)]
pub enum KeycloakError {
    #[error("invalid Keycloak URL: {0}")]
    Url(#[from] url::ParseError),

    #[error("Keycloak HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("Keycloak configuration error: {0}")]
    Config(String),

    #[error("Keycloak unavailable: {0}")]
    Unavailable(String),
}

async fn tokio_sleep(delay: Duration) {
    tokio::time::sleep(delay).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RichValidator;

    #[async_trait]
    impl BearerValidator for RichValidator {
        async fn validate(&self, _token: &str) -> Result<IdentityAssurance, BearerAuthError> {
            Ok(self.validate_principal("token").await?.assurance)
        }

        async fn validate_principal(
            &self,
            _token: &str,
        ) -> Result<AuthenticatedPrincipal, BearerAuthError> {
            let identity = rvoip_core_traits::ids::IdentityId::from_string("subject-a");
            Ok(AuthenticatedPrincipal {
                subject: "subject-a".into(),
                tenant: Some("tenant-a".into()),
                scopes: vec!["calls:read".into()],
                issuer: Some("https://issuer.example".into()),
                expires_at: None,
                method: rvoip_auth_core::AuthenticationMethod::Oidc,
                assurance: IdentityAssurance::UserAuthorized {
                    identity: identity.clone(),
                    user_id: identity,
                    scopes: vec!["calls:read".into()],
                },
                trusted_network: None,
            })
        }
    }

    #[test]
    fn keycloak_config_builds_realm_urls() {
        let config = KeycloakConfig::new(
            Url::parse("http://127.0.0.1:18080").unwrap(),
            "rvoip",
            "rvoip-sip",
        )
        .with_client_secret("secret")
        .with_audience("rvoip-sip")
        .with_jwks_cache_ttl(Duration::from_secs(30));

        assert_eq!(config.jwks_cache_ttl, Some(Duration::from_secs(30)));

        assert_eq!(
            config.token_url().unwrap().as_str(),
            "http://127.0.0.1:18080/realms/rvoip/protocol/openid-connect/token"
        );
        assert_eq!(
            config.jwks_url().unwrap().as_str(),
            "http://127.0.0.1:18080/realms/rvoip/protocol/openid-connect/certs"
        );
        assert_eq!(
            config.discovery_url().unwrap().as_str(),
            "http://127.0.0.1:18080/realms/rvoip/.well-known/openid-configuration"
        );
        assert_eq!(
            config.issuer_url().unwrap().as_str(),
            "http://127.0.0.1:18080/realms/rvoip"
        );
    }

    #[test]
    fn keycloak_config_debug_redacts_client_secret() {
        let config = KeycloakConfig::new(
            Url::parse("https://identity.example.com").unwrap(),
            "rvoip",
            "rvoip-sip",
        )
        .with_client_secret("never-print-this-value");

        let rendered = format!("{config:?}");
        assert!(!rendered.contains("never-print-this-value"));
        assert!(rendered.contains("client_secret_present: true"));
    }

    #[test]
    fn keycloak_rejects_plain_http_non_loopback_endpoints() {
        let config = KeycloakConfig::new(
            Url::parse("http://identity.example.com").unwrap(),
            "rvoip",
            "rvoip-sip",
        );

        let error = config
            .token_url()
            .expect_err("credentials must not be sent over remote plain HTTP");
        assert!(matches!(error, KeycloakError::Config(message) if message.contains("HTTPS")));
    }

    fn test_provider(introspection: Option<Url>) -> KeycloakOidcProvider {
        KeycloakOidcProvider {
            config: KeycloakConfig::new(
                Url::parse("http://127.0.0.1:18080").unwrap(),
                "rvoip",
                "rvoip-sip",
            )
            .with_client_secret("secret")
            .with_audience("rvoip-sip"),
            metadata: OidcProviderMetadata {
                issuer: "http://127.0.0.1:18080/realms/rvoip".to_string(),
                jwks_uri: Url::parse(
                    "http://127.0.0.1:18080/realms/rvoip/protocol/openid-connect/certs",
                )
                .unwrap(),
                token_endpoint: Url::parse(
                    "http://127.0.0.1:18080/realms/rvoip/protocol/openid-connect/token",
                )
                .unwrap(),
                authorization_endpoint: None,
                introspection_endpoint: introspection,
                revocation_endpoint: Some(
                    Url::parse(
                        "http://127.0.0.1:18080/realms/rvoip/protocol/openid-connect/revoke",
                    )
                    .unwrap(),
                ),
            },
            client: crate::ring_http_client(),
        }
    }

    #[test]
    fn introspection_validator_uses_discovered_endpoint() {
        let provider = test_provider(Some(
            Url::parse(
                "http://127.0.0.1:18080/realms/rvoip/protocol/openid-connect/token/introspect",
            )
            .unwrap(),
        ));

        provider
            .introspection_validator()
            .expect("introspection validator should be constructible");
    }

    #[test]
    fn introspection_validator_requires_discovered_endpoint() {
        let provider = test_provider(None);
        let err = match provider.introspection_validator() {
            Ok(_) => panic!("missing endpoint should fail clearly"),
            Err(err) => err,
        };

        assert!(
            matches!(err, KeycloakError::Config(message) if message.contains("introspection_endpoint"))
        );
    }

    #[tokio::test]
    async fn wrapper_preserves_rich_principal() {
        let wrapper = KeycloakBearerValidator {
            inner: Arc::new(RichValidator),
        };
        let principal = wrapper.validate_principal("token").await.unwrap();
        assert_eq!(principal.subject, "subject-a");
        assert_eq!(principal.tenant.as_deref(), Some("tenant-a"));
        assert_eq!(principal.issuer.as_deref(), Some("https://issuer.example"));
        assert_eq!(
            principal.method,
            rvoip_auth_core::AuthenticationMethod::Oidc
        );
    }
}

/// Build a reqwest client whose TLS runs on the ring rustls provider
/// (see [`ring_http_client_builder`]).
pub(crate) fn ring_http_client() -> reqwest::Client {
    ring_http_client_builder()
        .build()
        .expect("reqwest client builds with the ring rustls provider")
}

/// Start a reqwest client builder whose TLS runs on the ring rustls provider.
///
/// reqwest is built with `rustls-no-provider`, so on its own it would read the
/// process-level rustls default. It is handed a ready `ClientConfig` instead:
/// the provider is named explicitly, and nothing is read from or installed as
/// the process default. Server certificates are checked by the platform
/// verifier, as reqwest's own rustls backend does; if that verifier cannot be
/// initialised, `ClientBuilder::build` returns the error.
fn ring_http_client_builder() -> reqwest::ClientBuilder {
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
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}
