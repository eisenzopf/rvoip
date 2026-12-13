//! Redis-backed SAML assertion replay store.
//!
//! [`RedisSamlReplayStore`] implements [`rvoip_saml::SamlReplayStore`] so that
//! several [`rvoip_saml::SamlServiceProvider`] instances share one record of
//! consumed assertions: an assertion accepted by one instance is refused by
//! every other.
//!
//! Each consume is a single `SET key 1 NX PXAT <not_on_or_after>`, so the
//! check-and-record is atomic in Redis and the record expires on its own once
//! the assertion can no longer be accepted. `PXAT` needs Redis 6.2 or later.
//! The expiry is an absolute Unix time judged by the Redis server's clock, so
//! the Redis server and the service-provider nodes need synchronised clocks
//! (NTP): a Redis clock that runs ahead drops records early and lets an
//! assertion be replayed before its `NotOnOrAfter`.
//! The key is a SHA-256 digest of the issuer and assertion ID under the
//! provider's namespace, so neither value appears in Redis key names.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use redis::aio::ConnectionLike;
use rvoip_saml::{SamlError, SamlReplayStore};
use sha2::{Digest as _, Sha256};

use crate::RedisAuthProvider;

const SAML_REPLAY_KEY_SCHEMA: &str = "v1";

/// Shared [`SamlReplayStore`] backed by a [`RedisAuthProvider`] connection.
///
/// The store reuses the provider's connection handling (single node or
/// cluster, TLS, timeouts and retries) and its key namespace.
///
/// ```no_run
/// # fn example(
/// #     provider: rvoip_saml::SamlServiceProvider,
/// # ) -> Result<(), Box<dyn std::error::Error>> {
/// use std::sync::Arc;
/// use rvoip_redis::{RedisAuthProvider, RedisSamlReplayStore};
///
/// let redis = RedisAuthProvider::new("redis://127.0.0.1:6379")?;
/// let provider = provider.with_replay_store(Arc::new(RedisSamlReplayStore::new(redis)));
/// # let _ = provider;
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug)]
pub struct RedisSamlReplayStore {
    provider: RedisAuthProvider,
}

impl RedisSamlReplayStore {
    /// Store replay records through `provider`'s Redis connection and
    /// namespace.
    pub fn new(provider: RedisAuthProvider) -> Self {
        Self { provider }
    }

    /// The Redis provider this store writes through.
    pub fn provider(&self) -> &RedisAuthProvider {
        &self.provider
    }

    fn key(&self, issuer: &str, assertion_id: &str) -> String {
        saml_replay_key(&self.provider.config().namespace, issuer, assertion_id)
    }
}

fn saml_replay_key(namespace: &str, issuer: &str, assertion_id: &str) -> String {
    // Length-prefix the issuer so ("ab", "c") and ("a", "bc") never collide.
    let mut hasher = Sha256::new();
    hasher.update((issuer.len() as u64).to_be_bytes());
    hasher.update(issuer.as_bytes());
    hasher.update(assertion_id.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    format!("{namespace}:saml:replay:{SAML_REPLAY_KEY_SCHEMA}:{hex}")
}

fn unavailable() -> SamlError {
    // Fail closed without echoing Redis error text, which can carry hosts.
    SamlError::Rejected("assertion replay store is unavailable".to_string())
}

#[async_trait]
impl SamlReplayStore for RedisSamlReplayStore {
    async fn consume_once(
        &self,
        assertion_id: &str,
        issuer: &str,
        not_on_or_after: DateTime<Utc>,
    ) -> rvoip_saml::Result<bool> {
        let key = self.key(issuer, assertion_id);
        // Redis rejects a non-positive PXAT; an instant at or before the epoch
        // is already expired, so keep the record for the shortest valid time.
        let expires_ms = not_on_or_after.timestamp_millis().max(1);
        let mut connection = self
            .provider
            .connection()
            .await
            .map_err(|_| unavailable())?;
        let reply = connection
            .req_packed_command(
                redis::cmd("SET")
                    .arg(&key)
                    .arg(1_u8)
                    .arg("NX")
                    .arg("PXAT")
                    .arg(expires_ms),
            )
            .await
            .map_err(|_| unavailable())?;
        match reply {
            redis::Value::Okay => Ok(true),
            redis::Value::Nil => Ok(false),
            redis::Value::SimpleString(status) if status == "OK" => Ok(true),
            _ => Err(unavailable()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_namespaced_hashed_and_unambiguous() {
        let key = saml_replay_key("rvoip:auth", "https://idp.example.test", "_abc");
        assert!(key.starts_with("rvoip:auth:saml:replay:v1:"));
        assert!(!key.contains("idp.example.test"));
        assert!(!key.contains("_abc"));
        assert_eq!(key.len(), "rvoip:auth:saml:replay:v1:".len() + 64);

        assert_ne!(
            saml_replay_key("ns", "ab", "c"),
            saml_replay_key("ns", "a", "bc")
        );
        assert_ne!(
            saml_replay_key("ns", "issuer", "id"),
            saml_replay_key("other", "issuer", "id")
        );
        assert_eq!(
            saml_replay_key("ns", "issuer", "id"),
            saml_replay_key("ns", "issuer", "id")
        );
    }
}
