#![cfg(feature = "moq-publication")]

//! Live tests against `RVOIP_REDIS_URL`. Lease liveness follows the Redis
//! server's clock, so expiry is forced with short TTLs and a real wait.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::Utc;
use rvoip_moq::{MoqNamespace, MoqPublisherPublicationAuthority, MoqPublisherPublicationRequest};
use rvoip_redis::{
    RedisMoqPublicationAuthority, RedisMoqPublicationAuthorityConfig, RedisMoqPublicationError,
};

static TEST_SEQUENCE: AtomicU64 = AtomicU64::new(0);
const TTL: Duration = Duration::from_secs(30);
const SHORT_TTL: Duration = Duration::from_millis(300);
const PAST_SHORT_TTL: Duration = Duration::from_millis(700);

fn redis_url() -> Option<String> {
    std::env::var("RVOIP_REDIS_URL").ok()
}

fn config(url: String, test: &str) -> RedisMoqPublicationAuthorityConfig {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("test clock must follow the Unix epoch")
        .as_nanos();
    let sequence = TEST_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    RedisMoqPublicationAuthorityConfig::new(url).with_namespace(format!(
        "rvoip:test:moq-pub:{test}:{}:{nanos}:{sequence}",
        std::process::id()
    ))
}

fn authority(url: String, test: &str) -> RedisMoqPublicationAuthority {
    RedisMoqPublicationAuthority::from_config(config(url, test))
        .expect("live test authority configuration must be valid")
}

fn publication(certificate: u8, broadcast: &str) -> MoqPublisherPublicationRequest {
    MoqPublisherPublicationRequest::new(
        [certificate; 32],
        MoqNamespace::new("tenant-a", broadcast).expect("valid test namespace"),
    )
}

fn hex(input: &[u8]) -> String {
    input.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[tokio::test]
async fn second_claimer_is_refused_while_the_lease_is_live() {
    let Some(url) = redis_url() else {
        return;
    };
    let authority = authority(url, "second-claimer");
    let request = publication(1, "broadcast-a");

    assert_eq!(
        authority
            .active_publication(&request, Utc::now())
            .await
            .unwrap(),
        None
    );
    let lease = authority
        .claim(&request, "replica-a", TTL)
        .await
        .expect("first claim must succeed");
    assert_eq!(lease.holder(), "replica-a");
    assert!(lease.generation() >= 1);

    for holder in ["replica-b", "replica-a"] {
        assert_eq!(
            authority.claim(&request, holder, TTL).await,
            Err(RedisMoqPublicationError::AlreadyClaimed),
            "{holder} must not claim a live publication"
        );
    }
    assert_eq!(
        authority
            .active_publication(&request, Utc::now())
            .await
            .unwrap(),
        Some(lease.grant())
    );

    // A replica whose clock runs far ahead still sees the lease as live:
    // the caller's `now` plays no part in liveness.
    let skewed = lease.expires_at() + chrono::Duration::hours(1);
    assert_eq!(
        authority
            .active_publication(&request, skewed)
            .await
            .unwrap(),
        Some(lease.grant())
    );

    // Other certificates and namespaces are independent publications.
    authority
        .claim(&publication(2, "broadcast-a"), "replica-b", TTL)
        .await
        .expect("another certificate is a separate publication");
    authority
        .claim(&publication(1, "broadcast-b"), "replica-b", TTL)
        .await
        .expect("another namespace is a separate publication");
}

#[tokio::test]
async fn renew_keeps_the_fence_and_extends_the_lease() {
    let Some(url) = redis_url() else {
        return;
    };
    let authority = authority(url, "renew");
    let request = publication(3, "broadcast-a");
    let lease = authority
        .claim(&request, "replica-a", SHORT_TTL)
        .await
        .unwrap();
    let renewed = authority.renew(&lease, TTL).await.unwrap();
    assert_eq!(renewed.fence(), lease.fence());
    assert_eq!(renewed.generation(), lease.generation());
    assert!(renewed.expires_at() > lease.expires_at());

    // Past the original TTL, the renewed lease is still active and held.
    tokio::time::sleep(PAST_SHORT_TTL).await;
    assert_eq!(
        authority
            .active_publication(&request, Utc::now())
            .await
            .unwrap(),
        Some(renewed.grant())
    );
    assert_eq!(
        authority.claim(&request, "replica-b", TTL).await,
        Err(RedisMoqPublicationError::AlreadyClaimed)
    );
}

#[tokio::test]
async fn expired_lease_is_taken_over_with_a_new_fence() {
    let Some(url) = redis_url() else {
        return;
    };
    let authority = authority(url, "takeover");
    let request = publication(4, "broadcast-a");
    let first = authority
        .claim(&request, "replica-a", SHORT_TTL)
        .await
        .unwrap();

    tokio::time::sleep(PAST_SHORT_TTL).await;
    assert_eq!(
        authority
            .active_publication(&request, Utc::now())
            .await
            .unwrap(),
        None
    );
    let second = authority
        .claim(&request, "replica-b", TTL)
        .await
        .expect("a lapsed lease must be claimable");
    assert!(second.generation() > first.generation());
    assert_ne!(second.fence(), first.fence());
}

#[tokio::test]
async fn stale_fence_is_rejected_after_failover() {
    let Some(url) = redis_url() else {
        return;
    };
    let authority = authority(url, "failover");
    let request = publication(5, "broadcast-a");
    let old = authority
        .claim(&request, "replica-a", SHORT_TTL)
        .await
        .unwrap();

    // replica-a stalls past its lease; replica-b fails over.
    tokio::time::sleep(PAST_SHORT_TTL).await;
    let new = authority
        .claim(&request, "replica-b", SHORT_TTL)
        .await
        .unwrap();

    assert_eq!(
        authority.renew(&old, TTL).await,
        Err(RedisMoqPublicationError::StaleFence)
    );
    assert_eq!(
        authority.release(&old).await,
        Err(RedisMoqPublicationError::StaleFence)
    );
    // The authority reports only the new fence, so a session admitted on the
    // old grant fails its next revalidation.
    let grant = authority
        .active_publication(&request, Utc::now())
        .await
        .unwrap()
        .expect("new holder must be active");
    assert_eq!(grant.fence(), new.fence());
    assert_ne!(grant.fence(), old.fence());

    // A lapsed lease cannot be renewed back to life by its holder.
    tokio::time::sleep(PAST_SHORT_TTL).await;
    assert_eq!(
        authority.renew(&new, TTL).await,
        Err(RedisMoqPublicationError::Expired)
    );
}

#[tokio::test]
async fn release_is_only_honoured_for_the_holder() {
    let Some(url) = redis_url() else {
        return;
    };
    let authority = authority(url, "release");
    let request = publication(6, "broadcast-a");

    // A superseded lease with the same holder name: claim, release, claim.
    let stale = authority.claim(&request, "replica-a", TTL).await.unwrap();
    authority.release(&stale).await.expect("holder releases");
    assert_eq!(
        authority
            .active_publication(&request, Utc::now())
            .await
            .unwrap(),
        None
    );
    let holder = authority
        .claim(&request, "replica-a", TTL)
        .await
        .expect("released publication is claimable");
    assert_ne!(holder.fence(), stale.fence());

    assert_eq!(
        authority.release(&stale).await,
        Err(RedisMoqPublicationError::StaleFence)
    );
    assert_eq!(
        authority
            .active_publication(&request, Utc::now())
            .await
            .unwrap(),
        Some(holder.grant())
    );

    authority.release(&holder).await.expect("holder releases");
    authority
        .release(&holder)
        .await
        .expect("releasing again is idempotent");
    assert_eq!(
        authority
            .active_publication(&request, Utc::now())
            .await
            .unwrap(),
        None
    );
}

async fn pttl(connection: &mut redis::aio::MultiplexedConnection, key: &str) -> i64 {
    redis::cmd("PTTL")
        .arg(key)
        .query_async(connection)
        .await
        .expect("PTTL must succeed")
}

#[tokio::test]
async fn generation_counter_expires_after_retention() {
    let Some(url) = redis_url() else {
        return;
    };
    let config =
        config(url.clone(), "retention").with_generation_retention(Duration::from_secs(60));
    let namespace_hex = hex(config.namespace().as_bytes());
    let authority = RedisMoqPublicationAuthority::from_config(config).unwrap();
    let request = publication(8, "broadcast-a");
    let generation_key = format!(
        "{{rvoip-moq-pub:{}:{}}}:{namespace_hex}:publication:generation",
        request.certificate_sha256_hex(),
        hex(request.namespace().as_str().as_bytes()),
    );
    let client = redis::Client::open(url).unwrap();
    let mut connection = client.get_multiplexed_async_connection().await.unwrap();
    // Retention applies from the claim.
    let lease = authority.claim(&request, "replica-a", TTL).await.unwrap();
    let ttl = pttl(&mut connection, &generation_key).await;
    assert!(ttl > 30_000 && ttl <= 60_000, "generation PTTL {ttl}");

    // A lease TTL longer than the retention extends the counter with it.
    authority.release(&lease).await.unwrap();
    authority
        .claim(&request, "replica-a", Duration::from_secs(120))
        .await
        .unwrap();
    let ttl = pttl(&mut connection, &generation_key).await;
    assert!(ttl > 60_000 && ttl <= 120_000, "generation PTTL {ttl}");
}

#[tokio::test]
async fn unreachable_redis_is_unavailable() {
    let authority = RedisMoqPublicationAuthority::from_config(
        RedisMoqPublicationAuthorityConfig::new("redis://127.0.0.1:1")
            .with_connection_timeout(Duration::from_millis(500)),
    )
    .expect("valid authority configuration");
    let request = publication(7, "broadcast-a");
    assert!(authority
        .active_publication(&request, Utc::now())
        .await
        .is_err());
    assert_eq!(
        authority.claim(&request, "replica-a", TTL).await,
        Err(RedisMoqPublicationError::BackendUnavailable)
    );
}
