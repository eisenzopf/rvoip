//! LDAP-backed password verifier for RVoIP auth providers.
//!
//! This crate implements `rvoip-auth-core::PasswordVerifier` for directories
//! that support LDAP simple bind. Use it for legacy Basic-over-TLS deployments
//! or other password verification paths where LDAP/AD owns the credential.

use async_trait::async_trait;
use ldap3::{LdapConnAsync, LdapConnSettings, Scope, SearchEntry};
use rustls::pki_types::pem::PemObject;
use rvoip_auth_core::{CredentialAuthError, PasswordVerifier};
use rvoip_core_traits::identity::IdentityAssurance;
use rvoip_core_traits::ids::IdentityId;
use std::fmt;
use std::sync::Arc;

/// LDAP verifier construction/configuration error.
pub enum LdapVerifierError {
    /// Required config was missing.
    Config(String),
}

impl fmt::Display for LdapVerifierError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("LDAP verifier failed (class=configuration)")
    }
}

impl fmt::Debug for LdapVerifierError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, formatter)
    }
}

impl std::error::Error for LdapVerifierError {}

/// Known LDAP directory filter presets.
///
/// LDAP remains a compatibility/password-verification provider. New
/// applications should prefer OIDC/SAML for login and SCIM for lifecycle
/// provisioning, with LDAP/AD/389DS/FreeIPA usually sitting behind the IdP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LdapDirectoryPreset {
    /// OpenLDAP-style users with `uid`.
    OpenLdap,
    /// 389 Directory Server-style users with `uid` and `mail`.
    Directory389,
    /// FreeIPA users with `uid`, `mail`, or Kerberos principal.
    FreeIpa,
    /// Active Directory-compatible lookup by UPN, sAMAccountName, or mail.
    ActiveDirectory,
}

impl LdapDirectoryPreset {
    pub fn user_filter_template(self) -> &'static str {
        match self {
            Self::OpenLdap => "(uid={username})",
            Self::Directory389 => "(|(uid={username})(mail={username}))",
            Self::FreeIpa => "(|(uid={username})(mail={username})(krbPrincipalName={username}))",
            Self::ActiveDirectory => {
                "(|(userPrincipalName={username})(sAMAccountName={username})(mail={username}))"
            }
        }
    }

    pub fn scope(self) -> &'static str {
        match self {
            Self::OpenLdap => "ldap.openldap",
            Self::Directory389 => "ldap.389ds",
            Self::FreeIpa => "ldap.freeipa",
            Self::ActiveDirectory => "ldap.ad",
        }
    }
}

/// TLS policy for LDAP connections.
///
/// The default policy is the behaviour of [`LdapPasswordVerifier::new`]:
/// `ldap://` URLs connect in plain text, `ldaps://` URLs use TLS verified
/// against the platform's native root certificates, and StartTLS is not used.
/// Apply a stricter policy with [`LdapPasswordVerifier::with_tls_policy`].
///
/// ```
/// use rvoip_ldap::{LdapPasswordVerifier, LdapPasswordVerifierConfig, LdapTlsPolicy};
///
/// let verifier = LdapPasswordVerifier::new(LdapPasswordVerifierConfig::new(
///     "ldap://directory.example.com",
///     "ou=users,dc=example,dc=com",
/// ))
/// .unwrap()
/// .with_tls_policy(LdapTlsPolicy::new().require_tls(true).starttls(true))
/// .unwrap();
/// assert!(verifier.tls_policy().starttls_enabled());
/// ```
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct LdapTlsPolicy {
    require_tls: bool,
    starttls: bool,
    extra_ca_pem: Vec<Vec<u8>>,
    client_config: Option<Arc<rustls::ClientConfig>>,
}

impl LdapTlsPolicy {
    /// The default policy (see the type documentation).
    pub fn new() -> Self {
        Self::default()
    }

    /// Refuse connections that would send credentials in plain text: an
    /// `ldap://` URL is rejected unless StartTLS is enabled, and `ldapi://`
    /// (Unix socket) URLs are rejected.
    pub fn require_tls(mut self, require: bool) -> Self {
        self.require_tls = require;
        self
    }

    /// Upgrade `ldap://` connections with the StartTLS extended operation
    /// before binding. Has no effect on `ldaps://` URLs, which already use TLS.
    pub fn starttls(mut self, enabled: bool) -> Self {
        self.starttls = enabled;
        self
    }

    /// Trust the CA certificates in `pem` in addition to the platform's
    /// native roots. May be called more than once. Cannot be combined with
    /// [`Self::with_client_config`].
    pub fn with_extra_ca_pem(mut self, pem: impl Into<Vec<u8>>) -> Self {
        self.extra_ca_pem.push(pem.into());
        self
    }

    /// Use this rustls client configuration as-is for `ldaps://` and
    /// StartTLS connections, instead of one built from the native roots.
    pub fn with_client_config(mut self, config: Arc<rustls::ClientConfig>) -> Self {
        self.client_config = Some(config);
        self
    }

    /// Whether plain-text connections are refused.
    pub fn tls_required(&self) -> bool {
        self.require_tls
    }

    /// Whether `ldap://` connections are upgraded with StartTLS.
    pub fn starttls_enabled(&self) -> bool {
        self.starttls
    }

    /// Number of extra CA PEM bundles configured.
    pub fn extra_ca_pem_count(&self) -> usize {
        self.extra_ca_pem.len()
    }

    /// Whether an explicit rustls client configuration is set.
    pub fn has_client_config(&self) -> bool {
        self.client_config.is_some()
    }

    fn is_default(&self) -> bool {
        !self.require_tls
            && !self.starttls
            && self.extra_ca_pem.is_empty()
            && self.client_config.is_none()
    }

    fn check_url(&self, url: &str) -> Result<(), LdapVerifierError> {
        if !self.require_tls {
            return Ok(());
        }
        match url_scheme(url).as_deref() {
            Some("ldaps") => Ok(()),
            Some("ldap") if self.starttls => Ok(()),
            Some("ldap") => Err(LdapVerifierError::Config(
                "LDAP TLS policy requires TLS: use ldaps:// or enable StartTLS".to_string(),
            )),
            Some("ldapi") => Err(LdapVerifierError::Config(
                "LDAP TLS policy requires TLS: ldapi:// connections are not encrypted".to_string(),
            )),
            _ => Err(LdapVerifierError::Config(
                "LDAP TLS policy requires an ldap:// or ldaps:// URL".to_string(),
            )),
        }
    }

    fn build_client_config(&self) -> Result<Arc<rustls::ClientConfig>, LdapVerifierError> {
        if let Some(config) = &self.client_config {
            if !self.extra_ca_pem.is_empty() {
                return Err(LdapVerifierError::Config(
                    "LDAP TLS policy cannot combine an explicit client config with extra CA PEM"
                        .to_string(),
                ));
            }
            return Ok(config.clone());
        }
        if self.extra_ca_pem.is_empty() {
            return Ok(native_roots_client_config());
        }
        let mut roots = native_root_store();
        for pem in &self.extra_ca_pem {
            let mut added = 0usize;
            for certificate in rustls::pki_types::CertificateDer::pem_slice_iter(pem) {
                let certificate = certificate.map_err(|_| {
                    LdapVerifierError::Config("LDAP extra CA PEM could not be parsed".to_string())
                })?;
                roots.add(certificate).map_err(|_| {
                    LdapVerifierError::Config(
                        "LDAP extra CA PEM contains an unusable certificate".to_string(),
                    )
                })?;
                added += 1;
            }
            if added == 0 {
                return Err(LdapVerifierError::Config(
                    "LDAP extra CA PEM contains no certificates".to_string(),
                ));
            }
        }
        Ok(client_config_with_roots(roots))
    }
}

impl fmt::Debug for LdapTlsPolicy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LdapTlsPolicy")
            .field("require_tls", &self.require_tls)
            .field("starttls", &self.starttls)
            .field("extra_ca_pem_count", &self.extra_ca_pem.len())
            .field("client_config_present", &self.client_config.is_some())
            .finish()
    }
}

fn url_scheme(url: &str) -> Option<String> {
    let (scheme, _) = url.trim().split_once("://")?;
    Some(scheme.to_ascii_lowercase())
}

/// LDAP password verifier configuration.
#[derive(Clone)]
pub struct LdapPasswordVerifierConfig {
    /// LDAP URL, for example `ldap://127.0.0.1:1389` or `ldaps://...`.
    pub url: String,
    /// Optional service bind DN used before searching for users.
    pub bind_dn: Option<String>,
    /// Optional service bind password.
    pub bind_password: Option<String>,
    /// Base DN for user searches.
    pub user_base_dn: String,
    /// LDAP search filter template. `{username}` and `{user}` are replaced
    /// with an RFC 4515-escaped username.
    pub user_filter_template: String,
    /// Scopes returned in `IdentityAssurance::UserAuthorized` on success.
    pub scopes: Vec<String>,
}

impl fmt::Debug for LdapPasswordVerifierConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LdapPasswordVerifierConfig")
            .field("url_present", &!self.url.is_empty())
            .field("bind_dn_present", &self.bind_dn.is_some())
            .field("bind_dn_len", &self.bind_dn.as_deref().map(str::len))
            .field("bind_password_present", &self.bind_password.is_some())
            .field(
                "bind_password_len",
                &self.bind_password.as_deref().map(str::len),
            )
            .field("user_base_dn_present", &!self.user_base_dn.is_empty())
            .field("user_filter_template_len", &self.user_filter_template.len())
            .field("scope_count", &self.scopes.len())
            .finish()
    }
}

impl LdapPasswordVerifierConfig {
    /// Create a config with the common OpenLDAP `uid` user filter.
    pub fn new(url: impl Into<String>, user_base_dn: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            bind_dn: None,
            bind_password: None,
            user_base_dn: user_base_dn.into(),
            user_filter_template: "(uid={username})".to_string(),
            scopes: vec!["sip.basic".to_string()],
        }
    }

    /// Create config for a known directory preset.
    pub fn for_preset(
        url: impl Into<String>,
        user_base_dn: impl Into<String>,
        preset: LdapDirectoryPreset,
    ) -> Self {
        Self::new(url, user_base_dn).with_preset(preset)
    }

    /// Create OpenLDAP config with `uid={username}` lookup.
    pub fn openldap(url: impl Into<String>, user_base_dn: impl Into<String>) -> Self {
        Self::for_preset(url, user_base_dn, LdapDirectoryPreset::OpenLdap)
    }

    /// Create 389 Directory Server config with `uid`/`mail` lookup.
    pub fn directory_389(url: impl Into<String>, user_base_dn: impl Into<String>) -> Self {
        Self::for_preset(url, user_base_dn, LdapDirectoryPreset::Directory389)
    }

    /// Create FreeIPA config with `uid`/`mail`/`krbPrincipalName` lookup.
    pub fn freeipa(url: impl Into<String>, user_base_dn: impl Into<String>) -> Self {
        Self::for_preset(url, user_base_dn, LdapDirectoryPreset::FreeIpa)
    }

    /// Create Active Directory-compatible config with UPN/sAM/mail lookup.
    pub fn active_directory(url: impl Into<String>, user_base_dn: impl Into<String>) -> Self {
        Self::for_preset(url, user_base_dn, LdapDirectoryPreset::ActiveDirectory)
    }

    /// Configure service bind credentials used for user search.
    pub fn with_bind_credentials(
        mut self,
        bind_dn: impl Into<String>,
        bind_password: impl Into<String>,
    ) -> Self {
        self.bind_dn = Some(bind_dn.into());
        self.bind_password = Some(bind_password.into());
        self
    }

    /// Configure an LDAP user search filter template.
    pub fn with_user_filter_template(mut self, template: impl Into<String>) -> Self {
        self.user_filter_template = template.into();
        self
    }

    /// Apply a known directory filter preset and add the preset scope.
    pub fn with_preset(mut self, preset: LdapDirectoryPreset) -> Self {
        self.user_filter_template = preset.user_filter_template().to_string();
        if !self.scopes.iter().any(|scope| scope == preset.scope()) {
            self.scopes.push(preset.scope().to_string());
        }
        self
    }

    /// Configure scopes returned on successful verification.
    pub fn with_scopes(mut self, scopes: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.scopes = scopes.into_iter().map(Into::into).collect();
        self
    }
}

/// LDAP-backed password verifier.
#[derive(Clone)]
pub struct LdapPasswordVerifier {
    config: LdapPasswordVerifierConfig,
    tls_policy: LdapTlsPolicy,
    tls_client_config: Option<Arc<rustls::ClientConfig>>,
}

impl fmt::Debug for LdapPasswordVerifier {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LdapPasswordVerifier")
            .field("config", &self.config)
            .field("tls_policy", &self.tls_policy)
            .finish()
    }
}

impl LdapPasswordVerifier {
    /// Create an LDAP password verifier.
    pub fn new(config: LdapPasswordVerifierConfig) -> Result<Self, LdapVerifierError> {
        if config.url.trim().is_empty() {
            return Err(LdapVerifierError::Config(
                "LDAP URL is required".to_string(),
            ));
        }
        if config.user_base_dn.trim().is_empty() {
            return Err(LdapVerifierError::Config(
                "LDAP user_base_dn is required".to_string(),
            ));
        }
        if config.bind_dn.is_some() != config.bind_password.is_some() {
            return Err(LdapVerifierError::Config(
                "LDAP bind_dn and bind_password must be configured together".to_string(),
            ));
        }
        Ok(Self {
            config,
            tls_policy: LdapTlsPolicy::default(),
            tls_client_config: None,
        })
    }

    /// Apply a TLS policy to every connection this verifier opens.
    ///
    /// Fails when the configured URL does not satisfy the policy (for
    /// example an `ldap://` URL under [`LdapTlsPolicy::require_tls`] without
    /// StartTLS), or when the extra CA PEM cannot be used.
    pub fn with_tls_policy(mut self, policy: LdapTlsPolicy) -> Result<Self, LdapVerifierError> {
        policy.check_url(&self.config.url)?;
        self.tls_client_config = if policy.is_default() {
            None
        } else {
            Some(policy.build_client_config()?)
        };
        self.tls_policy = policy;
        Ok(self)
    }

    /// Return verifier configuration.
    pub fn config(&self) -> &LdapPasswordVerifierConfig {
        &self.config
    }

    /// Return the TLS policy in effect.
    pub fn tls_policy(&self) -> &LdapTlsPolicy {
        &self.tls_policy
    }

    fn conn_settings(&self) -> LdapConnSettings {
        match &self.tls_client_config {
            None => ldap_conn_settings(),
            Some(config) => LdapConnSettings::new()
                .set_config(config.clone())
                .set_starttls(self.tls_policy.starttls),
        }
    }

    async fn find_user_dn(&self, username: &str) -> Result<String, CredentialAuthError> {
        let (conn, mut ldap) = LdapConnAsync::with_settings(self.conn_settings(), &self.config.url)
            .await
            .map_ldap_unavailable()?;
        ldap3::drive!(conn);

        if let (Some(bind_dn), Some(bind_password)) = (
            self.config.bind_dn.as_ref(),
            self.config.bind_password.as_ref(),
        ) {
            ldap.simple_bind(bind_dn, bind_password)
                .await
                .map_ldap_unavailable()?
                .success()
                .map_ldap_unavailable()?;
        }

        let filter = render_user_filter(&self.config.user_filter_template, username);
        let (entries, _result) = ldap
            .search(
                &self.config.user_base_dn,
                Scope::Subtree,
                &filter,
                vec!["dn"],
            )
            .await
            .map_ldap_unavailable()?
            .success()
            .map_ldap_unavailable()?;
        let mut dns = entries
            .into_iter()
            .map(SearchEntry::construct)
            .map(|entry| entry.dn)
            .collect::<Vec<_>>();

        let _ = ldap.unbind().await;

        match dns.len() {
            1 => Ok(dns.remove(0)),
            0 => Err(CredentialAuthError::Invalid),
            _ => Err(CredentialAuthError::PolicyRejected(
                "LDAP user search returned multiple entries".to_string(),
            )),
        }
    }
}

/// Connection settings carrying an explicit rustls client configuration.
///
/// Left to itself, ldap3 builds its `ldaps`/StartTLS configuration on the
/// process-level rustls default, which rustls cannot infer when a dependency
/// graph compiles both its `ring` and `aws-lc-rs` providers. This builds the
/// same configuration ldap3 would (the platform's native roots) on the ring
/// provider, named explicitly; nothing reads or installs the process default.
fn ldap_conn_settings() -> LdapConnSettings {
    LdapConnSettings::new().set_config(native_roots_client_config())
}

fn native_roots_client_config() -> Arc<rustls::ClientConfig> {
    static CONFIG: std::sync::OnceLock<Arc<rustls::ClientConfig>> = std::sync::OnceLock::new();
    CONFIG
        .get_or_init(|| client_config_with_roots(native_root_store()))
        .clone()
}

fn native_root_store() -> rustls::RootCertStore {
    let mut roots = rustls::RootCertStore::empty();
    for certificate in rustls_native_certs::load_native_certs().certs {
        let _ = roots.add(certificate);
    }
    roots
}

fn client_config_with_roots(roots: rustls::RootCertStore) -> Arc<rustls::ClientConfig> {
    Arc::new(
        rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("the ring provider supports rustls's default protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth(),
    )
}

#[async_trait]
impl PasswordVerifier for LdapPasswordVerifier {
    async fn verify_password(
        &self,
        username: &str,
        password: &str,
    ) -> Result<IdentityAssurance, CredentialAuthError> {
        if username.trim().is_empty() || password.is_empty() {
            return Err(CredentialAuthError::Invalid);
        }

        let user_dn = self.find_user_dn(username).await?;
        let (conn, mut ldap) = LdapConnAsync::with_settings(self.conn_settings(), &self.config.url)
            .await
            .map_ldap_unavailable()?;
        ldap3::drive!(conn);
        ldap.simple_bind(&user_dn, password)
            .await
            .map_ldap_unavailable()?
            .success()
            .map_ldap_invalid()?;
        let _ = ldap.unbind().await;

        let identity = IdentityId::from_string(format!("ldap:{username}"));
        Ok(IdentityAssurance::UserAuthorized {
            identity: identity.clone(),
            user_id: identity,
            scopes: self.config.scopes.clone(),
        })
    }
}

trait LdapResultExt<T> {
    fn map_ldap_unavailable(self) -> Result<T, CredentialAuthError>;
    fn map_ldap_invalid(self) -> Result<T, CredentialAuthError>;
}

impl<T, E> LdapResultExt<T> for Result<T, E>
where
    E: std::fmt::Display,
{
    fn map_ldap_unavailable(self) -> Result<T, CredentialAuthError> {
        self.map_err(|err| CredentialAuthError::Unavailable(err.to_string()))
    }

    fn map_ldap_invalid(self) -> Result<T, CredentialAuthError> {
        self.map_err(|_| CredentialAuthError::Invalid)
    }
}

fn render_user_filter(template: &str, username: &str) -> String {
    let escaped = escape_filter_value(username);
    template
        .replace("{username}", &escaped)
        .replace("{user}", &escaped)
}

fn escape_filter_value(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '*' => escaped.push_str(r"\2a"),
            '(' => escaped.push_str(r"\28"),
            ')' => escaped.push_str(r"\29"),
            '\\' => escaped.push_str(r"\5c"),
            '\0' => escaped.push_str(r"\00"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ldap_filter_values_are_escaped() {
        assert_eq!(
            render_user_filter("(|(uid={username})(mail={user}))", r"a*b(c)d\e\0"),
            r"(|(uid=a\2ab\28c\29d\5ce\5c0)(mail=a\2ab\28c\29d\5ce\5c0))"
        );
    }

    #[test]
    fn config_rejects_partial_bind_credentials() {
        let error = LdapPasswordVerifier::new(LdapPasswordVerifierConfig {
            bind_dn: Some("cn=admin,dc=example,dc=test".to_string()),
            bind_password: None,
            ..LdapPasswordVerifierConfig::new(
                "ldap://127.0.0.1:1389",
                "ou=users,dc=example,dc=test",
            )
        })
        .expect_err("partial bind credentials should fail");
        assert_eq!(
            error.to_string(),
            "LDAP verifier failed (class=configuration)"
        );
        match error {
            LdapVerifierError::Config(detail) => assert!(detail.contains("configured together")),
        }
    }

    #[test]
    fn directory_presets_configure_expected_filters_and_scopes() {
        let configs = [
            (
                LdapDirectoryPreset::OpenLdap,
                "(uid={username})",
                "ldap.openldap",
            ),
            (
                LdapDirectoryPreset::Directory389,
                "(|(uid={username})(mail={username}))",
                "ldap.389ds",
            ),
            (
                LdapDirectoryPreset::FreeIpa,
                "(|(uid={username})(mail={username})(krbPrincipalName={username}))",
                "ldap.freeipa",
            ),
            (
                LdapDirectoryPreset::ActiveDirectory,
                "(|(userPrincipalName={username})(sAMAccountName={username})(mail={username}))",
                "ldap.ad",
            ),
        ];

        for (preset, filter, scope) in configs {
            let config = LdapPasswordVerifierConfig::for_preset(
                "ldap://127.0.0.1:1389",
                "dc=example,dc=test",
                preset,
            );
            assert_eq!(config.user_filter_template, filter);
            assert!(config.scopes.iter().any(|configured| configured == scope));
        }
    }

    #[test]
    fn bind_config_verifier_and_errors_redact_credentials() {
        const CANARY: &str = "ldap-bind-credential-canary\r\nAuthorization: exposed";
        let config = LdapPasswordVerifierConfig::new(CANARY, CANARY)
            .with_bind_credentials(CANARY, CANARY)
            .with_user_filter_template(CANARY)
            .with_scopes([CANARY]);
        let verifier = LdapPasswordVerifier::new(config.clone()).unwrap();
        let error = LdapVerifierError::Config(CANARY.into());

        for rendered in [
            format!("{config:?}"),
            format!("{verifier:?}"),
            format!("{error} {error:?}"),
        ] {
            assert!(!rendered.contains(CANARY), "credential leaked: {rendered}");
        }
        assert_eq!(config.bind_password.as_deref(), Some(CANARY));
        match error {
            LdapVerifierError::Config(value) => assert_eq!(value, CANARY),
        }
    }

    fn verifier_for(url: &str) -> LdapPasswordVerifier {
        LdapPasswordVerifier::new(LdapPasswordVerifierConfig::new(
            url,
            "ou=users,dc=example,dc=test",
        ))
        .unwrap()
    }

    fn config_detail(error: LdapVerifierError) -> String {
        match error {
            LdapVerifierError::Config(detail) => detail,
        }
    }

    fn test_ca_pem() -> String {
        rcgen::generate_simple_self_signed(vec!["ldap.example.test".to_string()])
            .unwrap()
            .cert
            .pem()
    }

    #[test]
    fn default_policy_keeps_existing_behaviour() {
        for url in [
            "ldap://127.0.0.1:1389",
            "ldaps://ad.example.com",
            "ldapi://%2Fvar%2Frun%2Fslapd.sock",
        ] {
            let verifier = verifier_for(url);
            assert!(verifier.tls_policy().is_default());
            assert!(verifier.tls_client_config.is_none());
            assert!(!verifier.conn_settings().starttls());

            let verifier = verifier.with_tls_policy(LdapTlsPolicy::new()).unwrap();
            assert!(verifier.tls_client_config.is_none());
            assert!(!verifier.conn_settings().starttls());
        }
    }

    #[test]
    fn require_tls_rejects_plain_urls() {
        let policy = LdapTlsPolicy::new().require_tls(true);
        for url in [
            "ldap://127.0.0.1:1389",
            "LDAP://directory.example.test",
            "ldapi://%2Fvar%2Frun%2Fslapd.sock",
            "directory.example.test:389",
        ] {
            let error = verifier_for(url)
                .with_tls_policy(policy.clone())
                .expect_err("plain URL must be rejected");
            assert!(config_detail(error).contains("requires"), "{url}");
        }
        for url in ["ldaps://ad.example.com", "LDAPS://ad.example.com:636"] {
            let verifier = verifier_for(url).with_tls_policy(policy.clone()).unwrap();
            assert!(verifier.tls_policy().tls_required());
            assert!(verifier.tls_client_config.is_some());
        }
    }

    #[test]
    fn require_tls_accepts_ldap_with_starttls() {
        let verifier = verifier_for("ldap://127.0.0.1:1389")
            .with_tls_policy(LdapTlsPolicy::new().require_tls(true).starttls(true))
            .unwrap();
        assert!(verifier.conn_settings().starttls());
    }

    #[test]
    fn starttls_without_require_tls_upgrades_ldap() {
        let verifier = verifier_for("ldap://127.0.0.1:1389")
            .with_tls_policy(LdapTlsPolicy::new().starttls(true))
            .unwrap();
        assert!(verifier.conn_settings().starttls());
        assert!(!verifier.tls_policy().tls_required());
    }

    #[test]
    fn extra_ca_pem_is_added_to_the_trust_store() {
        let policy = LdapTlsPolicy::new()
            .require_tls(true)
            .with_extra_ca_pem(test_ca_pem())
            .with_extra_ca_pem(test_ca_pem().into_bytes());
        assert_eq!(policy.extra_ca_pem_count(), 2);
        let verifier = verifier_for("ldaps://ad.example.com")
            .with_tls_policy(policy)
            .unwrap();
        let config = verifier.tls_client_config.clone().unwrap();
        assert!(!Arc::ptr_eq(&config, &native_roots_client_config()));
    }

    #[test]
    fn unusable_extra_ca_pem_is_rejected() {
        for pem in [
            String::new(),
            "not a certificate".to_string(),
            "-----BEGIN CERTIFICATE-----\n!!!!\n-----END CERTIFICATE-----\n".to_string(),
        ] {
            let error = verifier_for("ldaps://ad.example.com")
                .with_tls_policy(LdapTlsPolicy::new().with_extra_ca_pem(pem))
                .expect_err("unusable PEM must be rejected");
            assert!(config_detail(error).contains("CA PEM"));
        }
    }

    #[test]
    fn explicit_client_config_is_used_as_is() {
        let explicit = client_config_with_roots(rustls::RootCertStore::empty());
        let verifier = verifier_for("ldaps://ad.example.com")
            .with_tls_policy(LdapTlsPolicy::new().with_client_config(explicit.clone()))
            .unwrap();
        assert!(verifier.tls_policy().has_client_config());
        assert!(Arc::ptr_eq(
            verifier.tls_client_config.as_ref().unwrap(),
            &explicit
        ));

        let error = verifier_for("ldaps://ad.example.com")
            .with_tls_policy(
                LdapTlsPolicy::new()
                    .with_client_config(explicit)
                    .with_extra_ca_pem(test_ca_pem()),
            )
            .expect_err("explicit config plus extra CA must be rejected");
        assert!(config_detail(error).contains("cannot combine"));
    }

    #[test]
    fn tls_policy_debug_omits_certificate_material() {
        let pem = test_ca_pem();
        let rendered = format!(
            "{:?}",
            verifier_for("ldaps://ad.example.com")
                .with_tls_policy(LdapTlsPolicy::new().with_extra_ca_pem(pem.clone()))
                .unwrap()
        );
        assert!(rendered.contains("extra_ca_pem_count: 1"));
        assert!(!rendered.contains("BEGIN CERTIFICATE"));
    }

    /// Password for a live fixture user, read from `var`. Live tests skip
    /// when it is unset so no fixture password is compiled into the tests.
    fn live_test_password(var: &str) -> Option<String> {
        std::env::var(var).ok().filter(|value| !value.is_empty())
    }

    /// A password that differs per process, for the rejected-password case.
    fn random_wrong_password() -> String {
        use std::hash::{BuildHasher, Hasher};
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u32(std::process::id());
        format!("wrong-{:016x}", hasher.finish())
    }

    /// Live StartTLS check. Skips unless `RVOIP_LDAP_STARTTLS_URL` (an
    /// `ldap://` URL to a server offering StartTLS) and
    /// `RVOIP_LDAP_TEST_PASSWORD` (the password of the `alice` fixture user)
    /// are set; `RVOIP_LDAP_CA_PEM_FILE` names the CA that signed the server
    /// certificate when it is not in the platform roots.
    #[tokio::test]
    async fn live_starttls_verifies_password_when_configured() {
        let Some(url) = std::env::var("RVOIP_LDAP_STARTTLS_URL").ok() else {
            return;
        };
        let Some(password) = live_test_password("RVOIP_LDAP_TEST_PASSWORD") else {
            return;
        };
        let user_base_dn = std::env::var("RVOIP_LDAP_USER_BASE_DN")
            .unwrap_or_else(|_| "ou=users,dc=rvoip,dc=local".to_string());
        let mut config = LdapPasswordVerifierConfig::new(url, user_base_dn);
        if let (Ok(bind_dn), Ok(bind_password)) = (
            std::env::var("RVOIP_LDAP_BIND_DN"),
            std::env::var("RVOIP_LDAP_BIND_PASSWORD"),
        ) {
            config = config.with_bind_credentials(bind_dn, bind_password);
        }
        let mut policy = LdapTlsPolicy::new().require_tls(true).starttls(true);
        if let Ok(path) = std::env::var("RVOIP_LDAP_CA_PEM_FILE") {
            policy = policy.with_extra_ca_pem(std::fs::read(path).unwrap());
        }
        let verifier = LdapPasswordVerifier::new(config)
            .unwrap()
            .with_tls_policy(policy)
            .unwrap();
        assert!(matches!(
            verifier.verify_password("alice", &password).await,
            Ok(IdentityAssurance::UserAuthorized { .. })
        ));
        assert!(matches!(
            verifier
                .verify_password("alice", &random_wrong_password())
                .await,
            Err(CredentialAuthError::Invalid)
        ));
    }

    /// Live OpenLDAP check. Skips unless `RVOIP_LDAP_URL` and
    /// `RVOIP_LDAP_TEST_PASSWORD` (the password of the `alice` fixture user)
    /// are set.
    #[tokio::test]
    async fn live_openldap_verifies_password_when_configured() {
        let Some(url) = std::env::var("RVOIP_LDAP_URL").ok() else {
            return;
        };
        let Some(password) = live_test_password("RVOIP_LDAP_TEST_PASSWORD") else {
            return;
        };
        let user_base_dn = std::env::var("RVOIP_LDAP_USER_BASE_DN")
            .unwrap_or_else(|_| "ou=users,dc=rvoip,dc=local".to_string());
        let mut config = LdapPasswordVerifierConfig::new(url, user_base_dn);
        if let (Ok(bind_dn), Ok(bind_password)) = (
            std::env::var("RVOIP_LDAP_BIND_DN"),
            std::env::var("RVOIP_LDAP_BIND_PASSWORD"),
        ) {
            config = config.with_bind_credentials(bind_dn, bind_password);
        }
        let verifier = LdapPasswordVerifier::new(config).unwrap();

        let assurance = verifier
            .verify_password("alice", &password)
            .await
            .expect("alice should authenticate against live LDAP fixture");
        assert!(matches!(
            assurance,
            IdentityAssurance::UserAuthorized { .. }
        ));
        assert!(matches!(
            verifier
                .verify_password("alice", &random_wrong_password())
                .await,
            Err(CredentialAuthError::Invalid)
        ));
    }

    #[tokio::test]
    async fn live_active_directory_verifies_password_when_configured() {
        let Some(url) = std::env::var("RVOIP_AD_LDAP_URL").ok() else {
            return;
        };
        let user_base_dn = std::env::var("RVOIP_AD_USER_BASE_DN")
            .unwrap_or_else(|_| "CN=Users,DC=rvoip,DC=local".to_string());
        let username =
            std::env::var("RVOIP_AD_TEST_USERNAME").unwrap_or_else(|_| "alice@rvoip.local".into());
        let Some(password) = live_test_password("RVOIP_AD_TEST_PASSWORD") else {
            return;
        };
        let filter = std::env::var("RVOIP_AD_USER_FILTER").unwrap_or_else(|_| {
            "(|(userPrincipalName={username})(sAMAccountName={username}))".into()
        });
        let mut config = LdapPasswordVerifierConfig::new(url, user_base_dn)
            .with_user_filter_template(filter)
            .with_scopes(["sip.basic", "ad.user"]);
        if let (Ok(bind_dn), Ok(bind_password)) = (
            std::env::var("RVOIP_AD_BIND_DN"),
            std::env::var("RVOIP_AD_BIND_PASSWORD"),
        ) {
            config = config.with_bind_credentials(bind_dn, bind_password);
        }
        let verifier = LdapPasswordVerifier::new(config).unwrap();

        let assurance = verifier
            .verify_password(&username, &password)
            .await
            .expect("configured AD-compatible LDAP user should authenticate");
        assert!(matches!(
            assurance,
            IdentityAssurance::UserAuthorized { .. }
        ));
        assert!(matches!(
            verifier
                .verify_password(&username, &random_wrong_password())
                .await,
            Err(CredentialAuthError::Invalid)
        ));
    }

    #[tokio::test]
    async fn live_389ds_verifies_password_when_configured() {
        let Some(url) = std::env::var("RVOIP_389DS_LDAP_URL").ok() else {
            return;
        };
        let user_base_dn = std::env::var("RVOIP_389DS_USER_BASE_DN")
            .unwrap_or_else(|_| "ou=people,dc=rvoip,dc=local".to_string());
        let username =
            std::env::var("RVOIP_389DS_TEST_USERNAME").unwrap_or_else(|_| "alice".into());
        let Some(password) = live_test_password("RVOIP_389DS_TEST_PASSWORD") else {
            return;
        };
        let mut config = LdapPasswordVerifierConfig::directory_389(url, user_base_dn);
        if let (Ok(bind_dn), Ok(bind_password)) = (
            std::env::var("RVOIP_389DS_BIND_DN"),
            std::env::var("RVOIP_389DS_BIND_PASSWORD"),
        ) {
            config = config.with_bind_credentials(bind_dn, bind_password);
        }
        let verifier = LdapPasswordVerifier::new(config).unwrap();

        let assurance = verifier
            .verify_password(&username, &password)
            .await
            .expect("configured 389DS LDAP user should authenticate");
        assert!(matches!(
            assurance,
            IdentityAssurance::UserAuthorized { .. }
        ));
    }

    #[tokio::test]
    async fn live_freeipa_verifies_password_when_configured() {
        let Some(url) = std::env::var("RVOIP_FREEIPA_LDAP_URL").ok() else {
            return;
        };
        let user_base_dn = std::env::var("RVOIP_FREEIPA_USER_BASE_DN")
            .unwrap_or_else(|_| "cn=users,cn=accounts,dc=rvoip,dc=local".to_string());
        let username =
            std::env::var("RVOIP_FREEIPA_TEST_USERNAME").unwrap_or_else(|_| "alice".into());
        let Some(password) = live_test_password("RVOIP_FREEIPA_TEST_PASSWORD") else {
            return;
        };
        let mut config = LdapPasswordVerifierConfig::freeipa(url, user_base_dn);
        if let (Ok(bind_dn), Ok(bind_password)) = (
            std::env::var("RVOIP_FREEIPA_BIND_DN"),
            std::env::var("RVOIP_FREEIPA_BIND_PASSWORD"),
        ) {
            config = config.with_bind_credentials(bind_dn, bind_password);
        }
        let verifier = LdapPasswordVerifier::new(config).unwrap();

        let assurance = verifier
            .verify_password(&username, &password)
            .await
            .expect("configured FreeIPA LDAP user should authenticate");
        assert!(matches!(
            assurance,
            IdentityAssurance::UserAuthorized { .. }
        ));
    }
}
