//! Redis-backed, replica-safe MOQT publication authority.
//!
//! [`RedisMoqPublicationAuthority`] lets several relay or publisher replicas
//! agree on one writer for each exact publication, identified by the
//! publisher certificate's SHA-256 fingerprint and the MOQT namespace.
//!
//! - [`claim`](RedisMoqPublicationAuthority::claim) takes a time-limited lease
//!   when no live lease exists. Every successful claim draws a new generation
//!   from a Redis `INCR` counter, so fences only ever move forward and a
//!   publication that is released and claimed again gets a different fence.
//! - [`renew`](RedisMoqPublicationAuthority::renew) extends the lease, and
//!   [`release`](RedisMoqPublicationAuthority::release) ends it; both succeed
//!   only for the caller holding the current fence.
//! - [`active_publication`](MoqPublisherPublicationAuthority::active_publication)
//!   is the read-only lookup `RvoipMoqPublisherAdmission` uses to admit and
//!   revalidate publisher sessions. A lease that has lapsed is reported as
//!   absent, so a replica that lost its lease is fenced out on its next
//!   revalidation.
//!
//! Each fence also carries a random per-claim nonce, so fences stay unique
//! even if the generation counter is lost with Redis data. All keys for one
//! publication share a hash tag, so the Lua operations are valid on a
//! cluster-aware Redis client.

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use rvoip_moq::{
    MoqNamespace, MoqPublisherPublicationAuthority, MoqPublisherPublicationAuthorityError,
    MoqPublisherPublicationGrant, MoqPublisherPublicationRequest,
};

use crate::moq::hex_bytes;

const DEFAULT_NAMESPACE: &str = "rvoip:moq";
const MAX_NAMESPACE_BYTES: usize = 128;
const MAX_HOLDER_BYTES: usize = 128;

const RESULT_OK: i64 = 0;
const RESULT_HELD: i64 = 1;
const RESULT_STALE_FENCE: i64 = 2;
const RESULT_EXPIRED: i64 = 3;

/// KEYS[1] = lease hash, KEYS[2] = generation counter.
/// ARGV: now_ms, expires_ms, holder, nonce.
const CLAIM_SCRIPT: &str = r#"
local now_ms = tonumber(ARGV[1])
local expires_ms = tonumber(ARGV[2])
if expires_ms <= now_ms then
    return {3, 0, ""}
end
if redis.call("EXISTS", KEYS[1]) == 1 then
    local current_expiry = tonumber(redis.call("HGET", KEYS[1], "expires_ms"))
    if current_expiry and current_expiry > now_ms then
        return {1, 0, ""}
    end
end
local generation = redis.call("INCR", KEYS[2])
local fence = "g" .. generation .. "-" .. ARGV[4]
redis.call("DEL", KEYS[1])
redis.call("HSET", KEYS[1],
    "fence", fence,
    "holder", ARGV[3],
    "generation", generation,
    "expires_ms", ARGV[2])
redis.call("PEXPIREAT", KEYS[1], expires_ms)
return {0, generation, fence}
"#;

/// KEYS[1] = lease hash. ARGV: now_ms, expires_ms, fence, holder.
const RENEW_SCRIPT: &str = r#"
local now_ms = tonumber(ARGV[1])
local expires_ms = tonumber(ARGV[2])
local fence = redis.call("HGET", KEYS[1], "fence")
if not fence then
    return 3
end
if fence ~= ARGV[3] or redis.call("HGET", KEYS[1], "holder") ~= ARGV[4] then
    return 2
end
local current_expiry = tonumber(redis.call("HGET", KEYS[1], "expires_ms"))
if not current_expiry or current_expiry <= now_ms or expires_ms <= now_ms then
    return 3
end
redis.call("HSET", KEYS[1], "expires_ms", ARGV[2])
redis.call("PEXPIREAT", KEYS[1], expires_ms)
return 0
"#;

/// KEYS[1] = lease hash. ARGV: fence, holder.
const RELEASE_SCRIPT: &str = r#"
local fence = redis.call("HGET", KEYS[1], "fence")
if not fence then
    return 0
end
if fence ~= ARGV[1] or redis.call("HGET", KEYS[1], "holder") ~= ARGV[2] then
    return 2
end
redis.call("DEL", KEYS[1])
return 0
"#;

/// Errors from [`RedisMoqPublicationAuthority`].
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum RedisMoqPublicationError {
    /// The authority or a call was configured with invalid values.
    #[error("invalid Redis MOQT publication authority input: {0}")]
    InvalidInput(&'static str),
    /// Another holder has a live lease on this publication.
    #[error("MOQT publication is already claimed by another holder")]
    AlreadyClaimed,
    /// The lease's fence is no longer current: another holder took over.
    #[error("MOQT publication lease fence is stale")]
    StaleFence,
    /// The lease lapsed before it was renewed; claim the publication again.
    #[error("MOQT publication lease has expired")]
    Expired,
    /// Redis could not be reached or returned an unexpected reply.
    #[error("Redis MOQT publication authority operation failed")]
    BackendUnavailable,
}

/// Configuration for [`RedisMoqPublicationAuthority`].
#[derive(Clone, Eq, PartialEq)]
#[non_exhaustive]
pub struct RedisMoqPublicationAuthorityConfig {
    redis_url: String,
    namespace: String,
}

impl RedisMoqPublicationAuthorityConfig {
    /// Configuration for `redis_url` with the default key namespace.
    pub fn new(redis_url: impl Into<String>) -> Self {
        Self {
            redis_url: redis_url.into(),
            namespace: DEFAULT_NAMESPACE.to_owned(),
        }
    }

    /// Logical key namespace shared by all replicas of one deployment.
    pub fn with_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.namespace = namespace.into();
        self
    }

    /// The configured key namespace.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }
}

impl std::fmt::Debug for RedisMoqPublicationAuthorityConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RedisMoqPublicationAuthorityConfig")
            .field("redis_url", &"<redacted>")
            .field("namespace", &self.namespace)
            .finish()
    }
}

/// A fenced, time-limited claim on one publication, returned by
/// [`RedisMoqPublicationAuthority::claim`] and
/// [`RedisMoqPublicationAuthority::renew`].
#[derive(Clone, Eq, PartialEq)]
pub struct RedisMoqPublicationLease {
    certificate_sha256: String,
    namespace: MoqNamespace,
    holder: String,
    generation: u64,
    fence: String,
    expires_at: DateTime<Utc>,
}

impl RedisMoqPublicationLease {
    /// Lower-case hex SHA-256 fingerprint of the publisher certificate.
    pub fn certificate_sha256_hex(&self) -> &str {
        &self.certificate_sha256
    }

    /// The publication's MOQT namespace.
    pub fn namespace(&self) -> &MoqNamespace {
        &self.namespace
    }

    /// The replica that holds this lease.
    pub fn holder(&self) -> &str {
        &self.holder
    }

    /// Monotonic generation drawn when this lease was claimed.
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Opaque fence; it changes on every claim and stays the same on renew.
    pub fn fence(&self) -> &str {
        &self.fence
    }

    /// When the lease lapses unless renewed.
    pub const fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }

    /// The grant `active_publication` reports while this lease is current.
    pub fn grant(&self) -> MoqPublisherPublicationGrant {
        MoqPublisherPublicationGrant::new(self.fence.clone(), self.expires_at)
            .expect("Redis publication fences use the grant fence alphabet")
    }
}

impl std::fmt::Debug for RedisMoqPublicationLease {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RedisMoqPublicationLease")
            .field("namespace", &self.namespace)
            .field("holder", &self.holder)
            .field("generation", &self.generation)
            .field("fence", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// Redis-backed [`MoqPublisherPublicationAuthority`] that allows one writer
/// per publication at a time, fenced by a monotonic generation.
#[derive(Clone)]
pub struct RedisMoqPublicationAuthority {
    client: redis::Client,
    config: RedisMoqPublicationAuthorityConfig,
    namespace_hex: String,
}

impl std::fmt::Debug for RedisMoqPublicationAuthority {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RedisMoqPublicationAuthority")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl RedisMoqPublicationAuthority {
    /// Authority for `redis_url` with the default key namespace.
    pub fn new(redis_url: impl Into<String>) -> Result<Self, RedisMoqPublicationError> {
        Self::from_config(RedisMoqPublicationAuthorityConfig::new(redis_url))
    }

    /// Authority from an explicit configuration.
    pub fn from_config(
        config: RedisMoqPublicationAuthorityConfig,
    ) -> Result<Self, RedisMoqPublicationError> {
        if config.namespace.is_empty()
            || config.namespace.len() > MAX_NAMESPACE_BYTES
            || config.namespace.chars().any(char::is_control)
        {
            return Err(RedisMoqPublicationError::InvalidInput(
                "Redis namespace must contain 1 to 128 non-control bytes",
            ));
        }
        let client = redis::Client::open(config.redis_url.as_str())
            .map_err(|_| RedisMoqPublicationError::InvalidInput("Redis URL is invalid"))?;
        let namespace_hex = hex_bytes(config.namespace.as_bytes());
        Ok(Self {
            client,
            config,
            namespace_hex,
        })
    }

    /// The authority's configuration.
    pub const fn config(&self) -> &RedisMoqPublicationAuthorityConfig {
        &self.config
    }

    /// Claims the publication for `holder` until `now + ttl`.
    ///
    /// Fails with [`RedisMoqPublicationError::AlreadyClaimed`] while any
    /// holder, including `holder` itself, has a live lease. Once that lease
    /// lapses or is released, the next claim draws a new, higher generation.
    pub async fn claim(
        &self,
        request: &MoqPublisherPublicationRequest,
        holder: &str,
        ttl: std::time::Duration,
        now: DateTime<Utc>,
    ) -> Result<RedisMoqPublicationLease, RedisMoqPublicationError> {
        validate_holder(holder)?;
        let expires_at = lease_expiry(now, ttl)?;
        let certificate_sha256 = request.certificate_sha256_hex();
        let keys = self.keys(&certificate_sha256, request.namespace());
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let mut connection = self.connection().await?;
        let (code, generation, fence): (i64, i64, String) = redis::Script::new(CLAIM_SCRIPT)
            .key(&keys.lease)
            .key(&keys.generation)
            .arg(now.timestamp_millis())
            .arg(expires_at.timestamp_millis())
            .arg(holder)
            .arg(&nonce)
            .invoke_async(&mut connection)
            .await
            .map_err(backend_error)?;
        match_result(code)?;
        let generation =
            u64::try_from(generation).map_err(|_| RedisMoqPublicationError::BackendUnavailable)?;
        if generation == 0 || MoqPublisherPublicationGrant::new(fence.clone(), expires_at).is_err()
        {
            return Err(RedisMoqPublicationError::BackendUnavailable);
        }
        Ok(RedisMoqPublicationLease {
            certificate_sha256,
            namespace: request.namespace().clone(),
            holder: holder.to_owned(),
            generation,
            fence,
            expires_at,
        })
    }

    /// Extends `lease` until `now + ttl`, keeping its fence.
    ///
    /// Fails with [`RedisMoqPublicationError::StaleFence`] once another holder
    /// has claimed the publication, and with
    /// [`RedisMoqPublicationError::Expired`] when the lease lapsed first.
    pub async fn renew(
        &self,
        lease: &RedisMoqPublicationLease,
        ttl: std::time::Duration,
        now: DateTime<Utc>,
    ) -> Result<RedisMoqPublicationLease, RedisMoqPublicationError> {
        let expires_at = lease_expiry(now, ttl)?;
        let keys = self.keys(&lease.certificate_sha256, &lease.namespace);
        let mut connection = self.connection().await?;
        let code: i64 = redis::Script::new(RENEW_SCRIPT)
            .key(&keys.lease)
            .arg(now.timestamp_millis())
            .arg(expires_at.timestamp_millis())
            .arg(&lease.fence)
            .arg(&lease.holder)
            .invoke_async(&mut connection)
            .await
            .map_err(backend_error)?;
        match_result(code)?;
        Ok(RedisMoqPublicationLease {
            expires_at,
            ..lease.clone()
        })
    }

    /// Ends `lease`. Releasing a lease that already lapsed succeeds; a lease
    /// whose fence was superseded fails with
    /// [`RedisMoqPublicationError::StaleFence`] and leaves the current
    /// holder's lease in place.
    pub async fn release(
        &self,
        lease: &RedisMoqPublicationLease,
    ) -> Result<(), RedisMoqPublicationError> {
        let keys = self.keys(&lease.certificate_sha256, &lease.namespace);
        let mut connection = self.connection().await?;
        let code: i64 = redis::Script::new(RELEASE_SCRIPT)
            .key(&keys.lease)
            .arg(&lease.fence)
            .arg(&lease.holder)
            .invoke_async(&mut connection)
            .await
            .map_err(backend_error)?;
        match_result(code)
    }

    async fn connection(
        &self,
    ) -> Result<redis::aio::MultiplexedConnection, RedisMoqPublicationError> {
        self.client
            .get_multiplexed_async_connection()
            .await
            .map_err(backend_error)
    }

    fn keys(&self, certificate_sha256_hex: &str, namespace: &MoqNamespace) -> PublicationKeys {
        let namespace_hex = hex_bytes(namespace.as_str().as_bytes());
        let prefix = format!(
            "{{rvoip-moq-pub:{certificate_sha256_hex}:{namespace_hex}}}:{}:publication",
            self.namespace_hex
        );
        PublicationKeys {
            lease: format!("{prefix}:lease"),
            generation: format!("{prefix}:generation"),
        }
    }
}

#[async_trait]
impl MoqPublisherPublicationAuthority for RedisMoqPublicationAuthority {
    async fn active_publication(
        &self,
        request: &MoqPublisherPublicationRequest,
        now: DateTime<Utc>,
    ) -> Result<Option<MoqPublisherPublicationGrant>, MoqPublisherPublicationAuthorityError> {
        let keys = self.keys(&request.certificate_sha256_hex(), request.namespace());
        let mut connection = self
            .connection()
            .await
            .map_err(|_| MoqPublisherPublicationAuthorityError::Unavailable)?;
        let (fence, expires_ms): (Option<String>, Option<i64>) = redis::cmd("HMGET")
            .arg(&keys.lease)
            .arg("fence")
            .arg("expires_ms")
            .query_async(&mut connection)
            .await
            .map_err(|_| MoqPublisherPublicationAuthorityError::Unavailable)?;
        let (Some(fence), Some(expires_ms)) = (fence, expires_ms) else {
            return Ok(None);
        };
        let expires_at = DateTime::from_timestamp_millis(expires_ms)
            .ok_or(MoqPublisherPublicationAuthorityError::Unavailable)?;
        if expires_at <= now {
            return Ok(None);
        }
        MoqPublisherPublicationGrant::new(fence, expires_at)
            .map(Some)
            .map_err(|_| MoqPublisherPublicationAuthorityError::Unavailable)
    }
}

struct PublicationKeys {
    lease: String,
    generation: String,
}

fn validate_holder(holder: &str) -> Result<(), RedisMoqPublicationError> {
    if holder.is_empty() || holder.len() > MAX_HOLDER_BYTES || holder.chars().any(char::is_control)
    {
        return Err(RedisMoqPublicationError::InvalidInput(
            "publication holder must contain 1 to 128 non-control bytes",
        ));
    }
    Ok(())
}

fn lease_expiry(
    now: DateTime<Utc>,
    ttl: std::time::Duration,
) -> Result<DateTime<Utc>, RedisMoqPublicationError> {
    let invalid = RedisMoqPublicationError::InvalidInput("publication lease TTL is invalid");
    if ttl.as_millis() == 0 {
        return Err(invalid);
    }
    let ttl = Duration::from_std(ttl).map_err(|_| invalid.clone())?;
    // Redis stores millisecond expiries; truncate so the lease and the grant
    // `active_publication` reports carry the same instant.
    now.checked_add_signed(ttl)
        .and_then(|expiry| DateTime::from_timestamp_millis(expiry.timestamp_millis()))
        .ok_or(invalid)
}

fn match_result(code: i64) -> Result<(), RedisMoqPublicationError> {
    match code {
        RESULT_OK => Ok(()),
        RESULT_HELD => Err(RedisMoqPublicationError::AlreadyClaimed),
        RESULT_STALE_FENCE => Err(RedisMoqPublicationError::StaleFence),
        RESULT_EXPIRED => Err(RedisMoqPublicationError::Expired),
        _ => Err(RedisMoqPublicationError::BackendUnavailable),
    }
}

fn backend_error(_: redis::RedisError) -> RedisMoqPublicationError {
    // Do not leak endpoints, credentials, keys or script arguments.
    RedisMoqPublicationError::BackendUnavailable
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_and_keys_do_not_expose_credentials_and_share_one_hash_tag() {
        let authority = RedisMoqPublicationAuthority::from_config(
            RedisMoqPublicationAuthorityConfig::new(
                "redis://username:raw-password@example.invalid:6379",
            )
            .with_namespace("deployment{unsafe}"),
        )
        .expect("valid authority");
        let debug = format!("{authority:?}");
        assert!(!debug.contains("raw-password"));
        assert!(!debug.contains("username"));

        let namespace = MoqNamespace::new("tenant-a", "broadcast-a").unwrap();
        let keys = authority.keys(&"ab".repeat(32), &namespace);
        let tags = [&keys.lease, &keys.generation].map(|key| {
            assert_eq!(key.find('{'), Some(0));
            assert_eq!(key.matches('{').count(), 1);
            assert_eq!(key.matches('}').count(), 1);
            assert!(!key.contains("tenant-a"));
            key.split_once('}').map(|(tag, _)| tag.to_owned())
        });
        assert_eq!(tags[0], tags[1]);
    }

    #[test]
    fn rejects_invalid_namespace_holder_and_ttl() {
        assert_eq!(
            RedisMoqPublicationAuthority::from_config(
                RedisMoqPublicationAuthorityConfig::new("redis://127.0.0.1").with_namespace(""),
            )
            .err(),
            Some(RedisMoqPublicationError::InvalidInput(
                "Redis namespace must contain 1 to 128 non-control bytes"
            ))
        );
        assert!(validate_holder("").is_err());
        assert!(validate_holder("replica\n1").is_err());
        assert!(validate_holder(&"r".repeat(129)).is_err());
        assert!(validate_holder("replica-1").is_ok());
        assert!(lease_expiry(Utc::now(), std::time::Duration::ZERO).is_err());
        assert!(lease_expiry(Utc::now(), std::time::Duration::from_micros(500)).is_err());
        assert!(lease_expiry(Utc::now(), std::time::Duration::from_secs(u64::MAX)).is_err());
    }

    #[test]
    fn claimed_fence_shape_is_a_valid_grant_fence() {
        let fence = format!("g{}-{}", u64::MAX, uuid::Uuid::new_v4().simple());
        assert!(MoqPublisherPublicationGrant::new(fence, Utc::now()).is_ok());
    }
}
