# rvoip-redis

Redis-backed implementations of `rvoip-auth-core` provider contracts.

This crate is optional. Protocol crates depend on `rvoip-auth-core` traits and
applications can choose this crate when they need shared state for clustered
authentication:

- SIP Digest nonce and nonce-count replay through `DigestReplayStore`;
- JWT or opaque-token revocation through `TokenRevocationChecker`;
- auth failure counters and lockout decisions through `AuthRateLimiter`.

## Connections and deadlines

The provider lazily creates one shared single-node connection manager or one
shared cluster topology connection and reuses it across cloned providers and
commands. Every constructor applies finite connection, response, retry, and
per-command operation limits. The defaults are available from
`RedisAuthRuntimeConfig::default`; deployments can supply reviewed limits with
`from_config_with_runtime` or `from_cluster_config_with_runtime`.

`redis://` and certificate-verified `rediss://` URLs are supported for both
single-node and cluster seeds. All cluster seeds must use compatible TLS and
authentication settings. Bundled public Web PKI roots are the default.
Private deployments can provide a PEM trust bundle and optional PEM client
identity through `RedisAuthTlsConfig` and the additive `from_config_with_tls` or
`from_cluster_config_with_tls` constructors. Certificate, credential, and
private-key bytes are never included in provider TLS `Debug` output.

## Digest replay admission

`RedisAuthProvider` implements the bounded, client-aware Digest extensions in
`DigestReplayStore`. Nonces are atomically admitted into a tenant-namespaced
pool and reused when that pool is full. Nonce-count state is retained through
the server nonce's validity and stale window, even when `nonce_count_ttl` is
configured shorter. Default fair-share limits prevent one username or one
shared nonce from consuming the complete tenant replay budget; applications
can set explicit limits with `with_digest_replay_limits`.

The legacy `record_nonce` and `(username, nonce)` `accept_nonce_count` methods
retain their original source signature. New
clustered listeners call `admit_nonce` and `accept_client_nonce_count`. A
custom replay store that implements only the legacy methods now fails closed
on those secure paths until it implements the two additive methods; this is
intentional migration behavior and avoids an unbounded compatibility fallback.

## Atomic authentication rate limits

`RedisAuthProvider` implements the atomic `reserve_auth_attempt` and
`complete_auth_attempt` contract. Admission reserves both a peer aggregate
and a subject aggregate in one Lua operation. A failure retains one count; a
success releases only the matching reservation, and repeated completion is
idempotent. This avoids check-then-record races, double counting, username
or realm rotation around peer limits, and peer or realm rotation around
subject limits. The configured provider namespace is the trusted tenant
boundary; pre-authentication realm values never shard these aggregates.
When a subject is not known yet, its aggregate is derived from the known peer;
when a peer is unavailable, its aggregate is derived from the known subject.
A key missing both dimensions fails closed instead of entering a shared global
sentinel cohort. Protocol-normal initial SIP challenges use the distinct
`SipChallenge` kind and a configurable per-peer budget set with
the additive provider builder `with_max_initial_challenges_per_window` (120 per
window by default), so they do not consume the invalid-credential budget. The
budget is private provider state rather than a new public `RedisAuthConfig`
field, preserving source compatibility for existing exhaustive config literals.

Rate-limit state uses a fixed set of Redis keys with bounded peer, subject,
and incomplete-reservation cohorts. Configure those bounds with
`with_auth_rate_limit_limits` and inspect aggregate-safe counts with
`auth_rate_limit_cardinality`. Explicit limits also have a hard one-million
entry ceiling, so a mistaken deployment value cannot turn the bounded design
back into unlimited state. Redis key and rate-kind encodings use an explicit
internal schema version rather than Rust debug strings. The legacy
`check_auth_attempt` and
`record_auth_result` entry points now fail closed on this provider because
they cannot provide atomic admission.

Local live tests use `RVOIP_REDIS_URL`, for example:

```sh
RVOIP_REDIS_URL=redis://127.0.0.1:6379 cargo test -p rvoip-redis
```

## MOQT session leases (`moq` feature)

The optional `moq` Cargo feature (`moq = ["dep:rvoip-moq"]`) adds
`RedisMoqSessionLeaseStore`, a Redis-backed implementation of
`rvoip_moq::MoqSessionLeaseStore` for durable MOQT admission leases.
Construct it with `RedisMoqSessionLeaseStore::new(redis_url)` or
`from_config(RedisMoqSessionLeaseConfig)`; the config exposes
`with_namespace` for tenant scoping. Redis atomically enforces the
tenant-scoped active-session quota, and every key touched by one admission
operation shares a tenant hash tag. A relay still owns its own process-global
permits; this store does not approximate a cross-tenant global limit.

The live test runs against `RVOIP_REDIS_URL`:

```sh
RVOIP_REDIS_URL=redis://127.0.0.1:6379 \
    cargo test -p rvoip-redis --features moq --test moq_session_lease_live
```

## MOQT publication authority (`moq-publication` feature)

The optional `moq-publication` feature (which enables `moq` and
`rvoip-moq/relay-admission`) adds `RedisMoqPublicationAuthority`, which
implements `rvoip_moq::MoqPublisherPublicationAuthority`, so it can back
`RvoipMoqPublisherAdmission` when several replicas could publish the same
stream. A publication is keyed by the publisher certificate's SHA-256
fingerprint and its MOQT namespace, and has one writer at a time:

- `claim(request, holder, ttl)` takes a time-limited lease, or fails with
  `AlreadyClaimed` while a live lease exists. Every claim draws a new
  generation from a Redis `INCR` counter, so the fence changes on every claim.
- `renew(lease, ttl)` extends the lease and keeps its fence. It fails with
  `StaleFence` once another holder has taken over and with `Expired` once the
  lease has lapsed.
- `release(lease)` ends the lease; only the current fence holder can release.
- `active_publication` reports the live fence, so a replica that lost its lease
  fails its next admission revalidation.

Lease liveness is decided by the Redis server's clock only (the scripts read
`TIME`), so replica clock skew cannot hand a live lease to another replica.
The generation counter is kept for 24 hours after the last claim
(`with_generation_retention`, never less than the lease TTL); fences also
carry a random per-claim nonce, so they stay unique if the counter expires or
is lost. Connection and response timeouts default to 2 seconds.

```sh
RVOIP_REDIS_URL=redis://127.0.0.1:6379 \
    cargo test -p rvoip-redis --features moq-publication \
    --test moq_publication_authority_live
```

## SAML replay store (`saml` feature)

The optional `saml` feature adds `RedisSamlReplayStore`, an implementation of
`rvoip_saml::SamlReplayStore` that lets several `SamlServiceProvider`
instances share one record of consumed assertions. It writes through a
`RedisAuthProvider`, so it uses the same connection mode (single node or
cluster), TLS, timeouts and namespace:

```rust
let redis = RedisAuthProvider::new("redis://127.0.0.1:6379")?;
let provider = provider.with_replay_store(Arc::new(RedisSamlReplayStore::new(redis)));
```

Each consume is one `SET NX PXAT` keyed by a SHA-256 digest of the issuer and
assertion ID, expiring at the instant the service provider passes (the
assertion's `NotOnOrAfter` plus its allowed clock skew). It needs Redis 6.2 or
later. `PXAT` is an absolute time judged by the Redis server's clock, so keep
the Redis server and the service-provider nodes in clock sync (NTP); a Redis
clock running ahead expires records early. If Redis cannot be reached, the
assertion is refused.

```sh
RVOIP_REDIS_URL=redis://127.0.0.1:6379 \
    cargo test -p rvoip-redis --features saml --test saml_replay_live
```

## Redis Cluster

Single-node construction remains unchanged through `RedisAuthProvider::new`
and `RedisAuthProvider::from_config`. Clustered deployments opt in explicitly
with `RedisAuthProvider::new_cluster` or
`RedisAuthProvider::from_cluster_config`, passing one or more seed URLs. The
provider uses the Redis asynchronous cluster client, follows slot redirects,
and keeps every key touched by each Digest Lua script in one cluster hash slot.

The disposable Docker-backed cluster test can be run with:

```sh
crates/extensions/rvoip-redis/tests/run_redis_cluster.sh
```

The fixture creates an ephemeral CA plus server and client identities, requires
password-authenticated mTLS for both a standalone Redis server and a
three-primary cluster, and rejects an unrelated CA. It also initializes the
cluster client from one seed, reassigns an empty slot between primaries after
the connection has cached its topology, and verifies that Digest Lua execution
follows the real `MOVED` redirect. The fixture restores the slot before it exits
and deletes its certificate material. Constructor or operation errors never
turn into a skipped test once a cluster environment variable has been
configured.

For an existing cluster, set `RVOIP_REDIS_CLUSTER_URLS` to a comma-separated
seed list and run the `redis_cluster_live` integration test. Each provider
namespace must remain tenant-specific. The single-node-only
`clear_namespace_for_tests` helper intentionally rejects cluster mode because
cluster-wide key enumeration is not a safe production operation.

Authenticated TLS clusters can be covered with credentialed `rediss://` URLs
whose server certificate chains to a trust root available to rustls:

```sh
RVOIP_REDIS_CLUSTER_TLS_URLS='rediss://:password@redis-one.example.test:6379,rediss://:password@redis-two.example.test:6379' \
    cargo test -p rvoip-redis --test redis_cluster_live \
    authenticated_rediss_cluster_operates_when_configured -- --nocapture
```

The TLS test skips only when `RVOIP_REDIS_CLUSTER_TLS_URLS` is absent. If it is
present, empty seeds, non-`rediss` URLs, missing credentials, constructor
errors, certificate errors, authentication errors, and operation errors fail
the test. Set `RVOIP_REDIS_TLS_CA_CERT` for a private CA and set both
`RVOIP_REDIS_TLS_CLIENT_CERT` and `RVOIP_REDIS_TLS_CLIENT_KEY` when the server
requires mTLS. `RVOIP_REDIS_SINGLE_TLS_URL` enables the corresponding
single-node live test. The provider intentionally does not disable certificate
verification.
