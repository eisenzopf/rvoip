# rvoip-ldap

LDAP-backed `PasswordVerifier` implementation for legacy Basic-over-TLS
deployments.

This crate verifies a username/password by searching for one LDAP user entry
and then attempting an LDAP simple bind as that user. It is intended for
compatibility with OpenLDAP, 389 Directory Server, FreeIPA, Active
Directory-compatible LDAP services, and custom LDAP directories. SIP protocol
crates continue to depend only on `rvoip-auth-core::PasswordVerifier`.

Use the built-in presets instead of hand-writing common filters:

```rust,no_run
use rvoip_ldap::LdapPasswordVerifierConfig;

let openldap = LdapPasswordVerifierConfig::openldap(
    "ldap://127.0.0.1:1389",
    "ou=users,dc=rvoip,dc=local",
);
let directory_389 = LdapPasswordVerifierConfig::directory_389(
    "ldap://127.0.0.1:3389",
    "ou=people,dc=rvoip,dc=local",
);
let freeipa = LdapPasswordVerifierConfig::freeipa(
    "ldap://127.0.0.1:7389",
    "cn=users,cn=accounts,dc=rvoip,dc=local",
);
let ad = LdapPasswordVerifierConfig::active_directory(
    "ldaps://ad.example.com",
    "CN=Users,DC=example,DC=com",
);
```

## TLS policy

By default `ldap://` URLs connect in plain text and `ldaps://` URLs verify the
server against the platform's native roots. `LdapTlsPolicy` makes this
explicit:

```rust
use rvoip_ldap::{LdapPasswordVerifier, LdapPasswordVerifierConfig, LdapTlsPolicy};

let verifier = LdapPasswordVerifier::new(LdapPasswordVerifierConfig::openldap(
    "ldap://directory.example.com",
    "ou=users,dc=example,dc=com",
))?
.with_tls_policy(
    LdapTlsPolicy::new()
        .require_tls(true) // refuse plain ldap:// and ldapi://
        .starttls(true) // upgrade ldap:// with StartTLS before binding
        .with_extra_ca_pem(std::fs::read("/etc/ssl/corp-ca.pem")?),
)?;
```

`with_client_config` supplies a complete `rustls::ClientConfig` instead (for
client certificates or a custom verifier).

Live tests skip unless LDAP environment variables are set, including the
fixture user's password (`RVOIP_LDAP_TEST_PASSWORD`, `RVOIP_389DS_TEST_PASSWORD`,
`RVOIP_FREEIPA_TEST_PASSWORD` or `RVOIP_AD_TEST_PASSWORD`). With the local
fixture:

```sh
cd ~/Developer/openldap
docker compose up -d

cd ~/Developer/rvoip
RVOIP_LDAP_URL=ldap://127.0.0.1:1389 \
RVOIP_LDAP_BIND_DN='cn=admin,dc=rvoip,dc=local' \
RVOIP_LDAP_BIND_PASSWORD=adminpassword \
RVOIP_LDAP_USER_BASE_DN='ou=users,dc=rvoip,dc=local' \
RVOIP_LDAP_TEST_PASSWORD=<alice's fixture password> \
cargo test -p rvoip-ldap
```

Additional live-skipping fixture variables:

```sh
RVOIP_389DS_LDAP_URL=ldap://127.0.0.1:3389 \
RVOIP_389DS_USER_BASE_DN='ou=people,dc=rvoip,dc=local' \
RVOIP_389DS_TEST_PASSWORD=<fixture user password> \
cargo test -p rvoip-ldap

RVOIP_FREEIPA_LDAP_URL=ldap://127.0.0.1:7389 \
RVOIP_FREEIPA_USER_BASE_DN='cn=users,cn=accounts,dc=rvoip,dc=local' \
RVOIP_FREEIPA_TEST_PASSWORD=<fixture user password> \
cargo test -p rvoip-ldap

RVOIP_AD_LDAP_URL=ldaps://ad.example.com \
RVOIP_AD_USER_BASE_DN='CN=Users,DC=example,DC=com' \
RVOIP_AD_TEST_PASSWORD=<test user password> \
cargo test -p rvoip-ldap

# StartTLS against a server whose certificate is signed by ca.pem
RVOIP_LDAP_STARTTLS_URL=ldap://ldap.example.test:389 \
RVOIP_LDAP_CA_PEM_FILE=ca.pem \
RVOIP_LDAP_TEST_PASSWORD=<alice's password> \
cargo test -p rvoip-ldap live_starttls
```

For new CPaaS or enterprise applications, prefer OIDC/SAML for login and SCIM
for lifecycle provisioning. Use LDAP as a directory/password-verification
compatibility layer when an enterprise directory remains the source of truth.
