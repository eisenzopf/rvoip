//! Redis-backed, replica-safe MOQT publication authority.
//!
//! [`RedisMoqPublicationAuthority`] lets several relay or publisher replicas
//! agree on one writer for each exact publication, identified by the
//! publisher certificate's SHA-256 fingerprint and the MOQT namespace.
//!
//! - [`claim`](RedisMoqPublicationAuthority::claim) takes a time-limited lease
//!   when no live lease exists. Every successful claim draws a new generation
//!   from a Redis `INCR` counter, so a publication that is released and
//!   claimed again gets a different, higher fence.
//! - [`renew`](RedisMoqPublicationAuthority::renew) extends the lease, and
//!   [`release`](RedisMoqPublicationAuthority::release) ends it; both succeed
//!   only for the caller holding the current fence.
//! - [`active_publication`](MoqPublisherPublicationAuthority::active_publication)
//!   is the read-only lookup `RvoipMoqPublisherAdmission` uses to admit and
//!   revalidate publisher sessions. A lease that has lapsed is reported as
//!   absent, so a replica that lost its lease is fenced out on its next
//!   revalidation.
//!
//! # One clock
//!
//! Lease liveness is decided by the Redis server's clock alone: the scripts
//! read `TIME` and set the key's expiry from it, and a lease is live exactly
//! while its key exists. Replica clocks never decide who holds a
//! publication, so a replica whose clock runs ahead cannot take over a live
//! lease, and one whose clock runs behind cannot shorten its own lease.
//!
//! # Fence uniqueness
//!
//! Each fence is `g<generation>-<nonce>`, where the nonce is random per
//! claim. The generation counter is kept for
//! [`with_generation_retention`](RedisMoqPublicationAuthorityConfig::with_generation_retention)
//! (24 hours by default, and never less than the lease TTL) after the last
//! claim, so an idle publication does not leave a key behind for ever. When
//! the counter expires, or is lost with Redis data, generations restart, but
//! fences stay unique because of the nonce.
//!
//! All keys for one publication share a hash tag, so the Lua operations are
//! valid on a cluster-aware Redis client.

use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rvoip_moq::{
    MoqNamespace, MoqPublisherPublicationAuthority, MoqPublisherPublicationAuthorityError,
    MoqPublisherPublicationGrant, MoqPublisherPublicationRequest,
};

use crate::moq::hex_bytes;

const DEFAULT_NAMESPACE: &str = "rvoip:moq";
const DEFAULT_GENERATION_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);
const DEFAULT_CONNECTION_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_RESPONSE_TIMEOUT: Duration = Duration::from_secs(2);
/// Upper bound for lease TTLs and generation retention. It keeps every
/// millisecond timestamp the scripts compute exact in Lua's doubles.
const MAX_DURATION: Duration = Duration::from_secs(365 * 24 * 60 * 60);
const MAX_NAMESPACE_BYTES: usize = 128;
const MAX_HOLDER_BYTES: usize = 128;

const RESULT_OK: i64 = 0;
const RESULT_HELD: i64 = 1;
const RESULT_STALE_FENCE: i64 = 2;
const RESULT_EXPIRED: i64 = 3;

/// KEYS[1] = lease hash, KEYS[2] = generation counter.
/// ARGV: ttl_ms, holder, nonce, generation_retention_ms.
/// Returns {code, generation, fence, expires_ms}.
const CLAIM_SCRIPT: &str = r#"
local time = redis.call("TIME")
local now_ms = tonumber(time[1]) * 1000 + math.floor(tonumber(time[2]) / 1000)
local current_expiry = tonumber(redis.call("HGET", KEYS[1], "expires_ms"))
if current_expiry and current_expiry > now_ms then
    return {1, 0, "", 0}
end
local generation = redis.call("INCR", KEYS[2])
redis.call("PEXPIRE", KEYS[2], ARGV[4])
local expires_ms = now_ms + tonumber(ARGV[1])
local fence = "g" .. generation .. "-" .. ARGV[3]
redis.call("DEL", KEYS[1])
redis.call("HSET", KEYS[1],
    "fence", fence,
    "holder", ARGV[2],
    "generation", generation,
    "expires_ms", string.format("%d", expires_ms))
redis.call("PEXPIREAT", KEYS[1], string.format("%d", expires_ms))
return {0, generation, fence, expires_ms}
"#;

/// KEYS[1] = lease hash. ARGV: ttl_ms, fence, holder.
/// Returns {code, expires_ms}.
const RENEW_SCRIPT: &str = r#"
local time = redis.call("TIME")
local now_ms = tonumber(time[1]) * 1000 + math.floor(tonumber(time[2]) / 1000)
local fence = redis.call("HGET", KEYS[1], "fence")
if not fence then
    return {3, 0}
end
if fence ~= ARGV[2] or redis.call("HGET", KEYS[1], "holder") ~= ARGV[3] then
    return {2, 0}
end
local current_expiry = tonumber(redis.call("HGET", KEYS[1], "expires_ms"))
if not current_expiry or current_expiry <= now_ms then
    return {3, 0}
end
local expires_ms = now_ms + tonumber(ARGV[1])
redis.call("HSET", KEYS[1], "expires_ms", string.format("%d", expires_ms))
redis.call("PEXPIREAT", KEYS[1], string.format("%d", expires_ms))
return {0, expires_ms}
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
    /// Redis could not be reached, timed out or returned an unexpected reply.
    #[error("Redis MOQT publication authority operation failed")]
    BackendUnavailable,
}

/// Configuration for [`RedisMoqPublicationAuthority`].
#[derive(Clone, Eq, PartialEq)]
#[non_exhaustive]
pub struct RedisMoqPublicationAuthorityConfig {
    redis_url: String,
    namespace: String,
    generation_retention: Duration,
    connection_timeout: Duration,
    response_timeout: Duration,
}

impl RedisMoqPublicationAuthorityConfig {
    /// Configuration for `redis_url` with the default key namespace, a
    /// 24-hour generation retention and 2-second connection and response
    /// timeouts.
    pub fn new(redis_url: impl Into<String>) -> Self {
        Self {
            redis_url: redis_url.into(),
            namespace: DEFAULT_NAMESPACE.to_owned(),
            generation_retention: DEFAULT_GENERATION_RETENTION,
            connection_timeout: DEFAULT_CONNECTION_TIMEOUT,
            response_timeout: DEFAULT_RESPONSE_TIMEOUT,
        }
    }

    /// Logical key namespace shared by all replicas of one deployment.
    pub fn with_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.namespace = namespace.into();
        self
    }

    /// How long a publication's generation counter is kept after its last
    /// claim. A claim never keeps it for less than its own lease TTL.
    pub const fn with_generation_retention(mut self, retention: Duration) -> Self {
        self.generation_retention = retention;
        self
    }

    /// Bound on establishing a Redis connection.
    pub const fn with_connection_timeout(mut self, timeout: Duration) -> Self {
        self.connection_timeout = timeout;
        self
    }

    /// Bound on each Redis command's response.
    pub const fn with_response_timeout(mut self, timeout: Duration) -> Self {
        self.response_timeout = timeout;
        self
    }

    /// The configured key namespace.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// The configured generation retention.
    pub const fn generation_retention(&self) -> Duration {
        self.generation_retention
    }

    /// The configured connection timeout.
    pub const fn connection_timeout(&self) -> Duration {
        self.connection_timeout
    }

    /// The configured response timeout.
    pub const fn response_timeout(&self) -> Duration {
        self.response_timeout
    }
}

impl std::fmt::Debug for RedisMoqPublicationAuthorityConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RedisMoqPublicationAuthorityConfig")
            .field("redis_url", &"<redacted>")
            .field("namespace", &self.namespace)
            .field("generation_retention", &self.generation_retention)
            .field("connection_timeout", &self.connection_timeout)
            .field("response_timeout", &self.response_timeout)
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

    /// Generation drawn when this lease was claimed. It increases with every
    /// claim while the generation counter is retained.
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Opaque fence; it changes on every claim and stays the same on renew.
    pub fn fence(&self) -> &str {
        &self.fence
    }

    /// When the lease lapses unless renewed, by the Redis server's clock.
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
/// per publication at a time, fenced by a per-claim generation.
#[derive(Clone)]
pub struct RedisMoqPublicationAuthority {
    client: redis::Client,
    config: RedisMoqPublicationAuthorityConfig,
    connection_config: redis::AsyncConnectionConfig,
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
    /// Authority for `redis_url` with the default configuration.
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
        duration_millis(config.generation_retention).map_err(|_| {
            RedisMoqPublicationError::InvalidInput("generation retention is invalid")
        })?;
        if config.connection_timeout.is_zero() || config.response_timeout.is_zero() {
            return Err(RedisMoqPublicationError::InvalidInput(
                "Redis timeouts must be greater than zero",
            ));
        }
        if config.redis_url.starts_with("rediss:") {
            crate::ensure_process_crypto_provider();
        }
        let client = redis::Client::open(config.redis_url.as_str())
            .map_err(|_| RedisMoqPublicationError::InvalidInput("Redis URL is invalid"))?;
        let connection_config = redis::AsyncConnectionConfig::new()
            .set_connection_timeout(Some(config.connection_timeout))
            .set_response_timeout(Some(config.response_timeout));
        let namespace_hex = hex_bytes(config.namespace.as_bytes());
        Ok(Self {
            client,
            config,
            connection_config,
            namespace_hex,
        })
    }

    /// The authority's configuration.
    pub const fn config(&self) -> &RedisMoqPublicationAuthorityConfig {
        &self.config
    }

    /// Claims the publication for `holder` for `ttl`, timed by the Redis
    /// server's clock.
    ///
    /// Fails with [`RedisMoqPublicationError::AlreadyClaimed`] while any
    /// holder, including `holder` itself, has a live lease. Once that lease
    /// lapses or is released, the next claim gets a new fence.
    pub async fn claim(
        &self,
        request: &MoqPublisherPublicationRequest,
        holder: &str,
        ttl: Duration,
    ) -> Result<RedisMoqPublicationLease, RedisMoqPublicationError> {
        validate_holder(holder)?;
        let ttl_ms = lease_ttl_millis(ttl)?;
        let retention_ms = duration_millis(self.config.generation_retention)
            .map_err(|_| RedisMoqPublicationError::InvalidInput("generation retention is invalid"))?
            .max(ttl_ms);
        let certificate_sha256 = request.certificate_sha256_hex();
        let keys = self.keys(&certificate_sha256, request.namespace());
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let mut connection = self.connection().await?;
        let (code, generation, fence, expires_ms): (i64, i64, String, i64) =
            redis::Script::new(CLAIM_SCRIPT)
                .key(&keys.lease)
                .key(&keys.generation)
                .arg(ttl_ms)
                .arg(holder)
                .arg(&nonce)
                .arg(retention_ms)
                .invoke_async(&mut connection)
                .await
                .map_err(backend_error)?;
        match_result(code)?;
        let generation =
            u64::try_from(generation).map_err(|_| RedisMoqPublicationError::BackendUnavailable)?;
        let expires_at = redis_instant(expires_ms)?;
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

    /// Extends `lease` to `ttl` from now by the Redis server's clock,
    /// keeping its fence.
    ///
    /// Fails with [`RedisMoqPublicationError::StaleFence`] once another holder
    /// has claimed the publication, and with
    /// [`RedisMoqPublicationError::Expired`] when the lease lapsed first.
    pub async fn renew(
        &self,
        lease: &RedisMoqPublicationLease,
        ttl: Duration,
    ) -> Result<RedisMoqPublicationLease, RedisMoqPublicationError> {
        let ttl_ms = lease_ttl_millis(ttl)?;
        let keys = self.keys(&lease.certificate_sha256, &lease.namespace);
        let mut connection = self.connection().await?;
        let (code, expires_ms): (i64, i64) = redis::Script::new(RENEW_SCRIPT)
            .key(&keys.lease)
            .arg(ttl_ms)
            .arg(&lease.fence)
            .arg(&lease.holder)
            .invoke_async(&mut connection)
            .await
            .map_err(backend_error)?;
        match_result(code)?;
        Ok(RedisMoqPublicationLease {
            expires_at: redis_instant(expires_ms)?,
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
            .get_multiplexed_async_connection_with_config(&self.connection_config)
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
    /// Reports the live lease, if any. Liveness is decided by the lease key's
    /// Redis expiry, not by `now`; the admission policy compares the
    /// returned `expires_at` with its own clock.
    async fn active_publication(
        &self,
        request: &MoqPublisherPublicationRequest,
        _now: DateTime<Utc>,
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
        let expires_at = redis_instant(expires_ms)
            .map_err(|_| MoqPublisherPublicationAuthorityError::Unavailable)?;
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

/// Whole milliseconds in `duration`, which must be at least 1 ms and at most
/// [`MAX_DURATION`].
fn duration_millis(duration: Duration) -> Result<u64, ()> {
    if duration > MAX_DURATION {
        return Err(());
    }
    match u64::try_from(duration.as_millis()) {
        Ok(0) | Err(_) => Err(()),
        Ok(millis) => Ok(millis),
    }
}

fn lease_ttl_millis(ttl: Duration) -> Result<u64, RedisMoqPublicationError> {
    duration_millis(ttl)
        .map_err(|_| RedisMoqPublicationError::InvalidInput("publication lease TTL is invalid"))
}

fn redis_instant(millis: i64) -> Result<DateTime<Utc>, RedisMoqPublicationError> {
    if millis <= 0 {
        return Err(RedisMoqPublicationError::BackendUnavailable);
    }
    DateTime::from_timestamp_millis(millis).ok_or(RedisMoqPublicationError::BackendUnavailable)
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
    fn rejects_invalid_configuration() {
        let config = || RedisMoqPublicationAuthorityConfig::new("redis://127.0.0.1");
        for (config, message) in [
            (
                config().with_namespace(""),
                "Redis namespace must contain 1 to 128 non-control bytes",
            ),
            (
                config().with_generation_retention(Duration::ZERO),
                "generation retention is invalid",
            ),
            (
                config().with_generation_retention(MAX_DURATION + Duration::from_secs(1)),
                "generation retention is invalid",
            ),
            (
                config().with_connection_timeout(Duration::ZERO),
                "Redis timeouts must be greater than zero",
            ),
            (
                config().with_response_timeout(Duration::ZERO),
                "Redis timeouts must be greater than zero",
            ),
        ] {
            assert_eq!(
                RedisMoqPublicationAuthority::from_config(config).err(),
                Some(RedisMoqPublicationError::InvalidInput(message))
            );
        }
        assert!(RedisMoqPublicationAuthority::from_config(config()).is_ok());
    }

    #[test]
    fn rejects_invalid_holder_and_ttl() {
        assert!(validate_holder("").is_err());
        assert!(validate_holder("replica\n1").is_err());
        assert!(validate_holder(&"r".repeat(129)).is_err());
        assert!(validate_holder("replica-1").is_ok());
        assert!(lease_ttl_millis(Duration::ZERO).is_err());
        assert!(lease_ttl_millis(Duration::from_micros(500)).is_err());
        assert!(lease_ttl_millis(MAX_DURATION + Duration::from_millis(1)).is_err());
        assert_eq!(lease_ttl_millis(MAX_DURATION), Ok(31_536_000_000));
        assert_eq!(lease_ttl_millis(Duration::from_millis(1)), Ok(1));
    }

    #[test]
    fn claimed_fence_shape_is_a_valid_grant_fence() {
        let fence = format!("g{}-{}", u64::MAX, uuid::Uuid::new_v4().simple());
        assert!(MoqPublisherPublicationGrant::new(fence, Utc::now()).is_ok());
    }
}
