#![cfg(feature = "moq-publication")]

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::Utc;
use rvoip_moq::{MoqNamespace, MoqPublisherPublicationAuthority, MoqPublisherPublicationRequest};
use rvoip_redis::{
    RedisMoqPublicationAuthority, RedisMoqPublicationAuthorityConfig, RedisMoqPublicationError,
};

static TEST_SEQUENCE: AtomicU64 = AtomicU64::new(0);
const TTL: Duration = Duration::from_secs(30);

fn redis_url() -> Option<String> {
    std::env::var("RVOIP_REDIS_URL").ok()
}

fn authority(url: String, test: &str) -> RedisMoqPublicationAuthority {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("test clock must follow the Unix epoch")
        .as_nanos();
    let sequence = TEST_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    RedisMoqPublicationAuthority::from_config(
        RedisMoqPublicationAuthorityConfig::new(url).with_namespace(format!(
            "rvoip:test:moq-pub:{test}:{}:{nanos}:{sequence}",
            std::process::id()
        )),
    )
    .expect("live test authority configuration must be valid")
}

fn request(certificate: u8, broadcast: &str) -> MoqPublisherPublicationRequest {
    MoqPublisherPublicationRequest::new(
        [certificate; 32],
        MoqNamespace::new("tenant-a", broadcast).expect("valid test namespace"),
    )
}

#[tokio::test]
async fn second_claimer_is_refused_while_the_lease_is_live() {
    let Some(url) = redis_url() else {
        return;
    };
    let authority = authority(url, "second-claimer");
    let request = request(1, "broadcast-a");
    let now = Utc::now();

    assert_eq!(
        authority.active_publication(&request, now).await.unwrap(),
        None
    );
    let lease = authority
        .claim(&request, "replica-a", TTL, now)
        .await
        .expect("first claim must succeed");
    assert_eq!(lease.holder(), "replica-a");
    assert!(lease.generation() >= 1);

    for holder in ["replica-b", "replica-a"] {
        assert_eq!(
            authority.claim(&request, holder, TTL, now).await,
            Err(RedisMoqPublicationError::AlreadyClaimed),
            "{holder} must not claim a live publication"
        );
    }
    assert_eq!(
        authority.active_publication(&request, now).await.unwrap(),
        Some(lease.grant())
    );

    // Other certificates and namespaces are independent publications.
    authority
        .claim(&self::request(2, "broadcast-a"), "replica-b", TTL, now)
        .await
        .expect("another certificate is a separate publication");
    authority
        .claim(&self::request(1, "broadcast-b"), "replica-b", TTL, now)
        .await
        .expect("another namespace is a separate publication");
}

#[tokio::test]
async fn renew_keeps_the_fence_and_extends_the_grant() {
    let Some(url) = redis_url() else {
        return;
    };
    let authority = authority(url, "renew");
    let request = request(3, "broadcast-a");
    let now = Utc::now();
    let lease = authority
        .claim(&request, "replica-a", TTL, now)
        .await
        .unwrap();
    let later = now + chrono::Duration::seconds(20);
    let renewed = authority.renew(&lease, TTL, later).await.unwrap();
    assert_eq!(renewed.fence(), lease.fence());
    assert_eq!(renewed.generation(), lease.generation());
    assert!(renewed.expires_at() > lease.expires_at());

    // Past the original expiry, the renewed lease is still active.
    let past_original = lease.expires_at() + chrono::Duration::seconds(1);
    let grant = authority
        .active_publication(&request, past_original)
        .await
        .unwrap()
        .expect("renewed lease must stay active");
    assert_eq!(grant.fence(), lease.fence());
    assert_eq!(grant.expires_at(), renewed.expires_at());
}

#[tokio::test]
async fn expired_lease_is_taken_over_with_a_new_fence() {
    let Some(url) = redis_url() else {
        return;
    };
    let authority = authority(url, "takeover");
    let request = request(4, "broadcast-a");
    let now = Utc::now();
    let first = authority
        .claim(&request, "replica-a", Duration::from_millis(300), now)
        .await
        .unwrap();

    // Wait for Redis itself to evict the lease, then take over.
    tokio::time::sleep(Duration::from_millis(600)).await;
    let now = Utc::now();
    assert_eq!(
        authority.active_publication(&request, now).await.unwrap(),
        None
    );
    let second = authority
        .claim(&request, "replica-b", TTL, now)
        .await
        .expect("a lapsed lease must be claimable");
    assert!(second.generation() > first.generation());
    assert_ne!(second.fence(), first.fence());

    // A lease past its expiry by the caller's clock is also claimable, before
    // Redis evicts the key.
    let after_second = second.expires_at() + chrono::Duration::milliseconds(1);
    let third = authority
        .claim(&request, "replica-c", TTL, after_second)
        .await
        .expect("an expired lease must be claimable");
    assert!(third.generation() > second.generation());
    assert_ne!(third.fence(), second.fence());
}

#[tokio::test]
async fn stale_fence_is_rejected_after_failover() {
    let Some(url) = redis_url() else {
        return;
    };
    let authority = authority(url, "failover");
    let request = request(5, "broadcast-a");
    let now = Utc::now();
    let old = authority
        .claim(&request, "replica-a", TTL, now)
        .await
        .unwrap();

    // replica-a stalls past its lease; replica-b fails over.
    let failover = old.expires_at() + chrono::Duration::seconds(1);
    let new = authority
        .claim(&request, "replica-b", TTL, failover)
        .await
        .unwrap();

    assert_eq!(
        authority.renew(&old, TTL, failover).await,
        Err(RedisMoqPublicationError::StaleFence)
    );
    assert_eq!(
        authority.release(&old).await,
        Err(RedisMoqPublicationError::StaleFence)
    );
    // The authority now reports only the new fence, so a session admitted on
    // the old grant fails its next revalidation.
    let grant = authority
        .active_publication(&request, failover)
        .await
        .unwrap()
        .expect("new holder must be active");
    assert_eq!(grant.fence(), new.fence());
    assert_ne!(grant.fence(), old.fence());

    // A lapsed lease cannot be renewed back to life by its old holder.
    let lapsed = new.expires_at() + chrono::Duration::seconds(1);
    assert_eq!(
        authority.renew(&new, TTL, lapsed).await,
        Err(RedisMoqPublicationError::Expired)
    );
}

#[tokio::test]
async fn release_is_only_honoured_for_the_holder() {
    let Some(url) = redis_url() else {
        return;
    };
    let authority = authority(url, "release");
    let request = request(6, "broadcast-a");
    let now = Utc::now();

    // Build a non-holder lease with the same identity but another fence by
    // claiming, releasing and claiming again.
    let stale = authority
        .claim(&request, "replica-a", TTL, now)
        .await
        .unwrap();
    authority.release(&stale).await.expect("holder releases");
    assert_eq!(
        authority.active_publication(&request, now).await.unwrap(),
        None
    );
    let holder = authority
        .claim(&request, "replica-a", TTL, now)
        .await
        .expect("released publication is claimable");
    assert_ne!(holder.fence(), stale.fence());

    assert_eq!(
        authority.release(&stale).await,
        Err(RedisMoqPublicationError::StaleFence)
    );
    assert_eq!(
        authority
            .active_publication(&request, now)
            .await
            .unwrap()
            .map(|grant| grant.fence().to_owned()),
        Some(holder.fence().to_owned())
    );

    authority.release(&holder).await.expect("holder releases");
    authority
        .release(&holder)
        .await
        .expect("releasing again is idempotent");
    assert_eq!(
        authority.active_publication(&request, now).await.unwrap(),
        None
    );
}

#[tokio::test]
async fn unreachable_redis_is_unavailable() {
    let authority = RedisMoqPublicationAuthority::new("redis://127.0.0.1:1")
        .expect("valid authority configuration");
    let request = request(7, "broadcast-a");
    assert!(authority
        .active_publication(&request, Utc::now())
        .await
        .is_err());
    assert_eq!(
        authority
            .claim(&request, "replica-a", TTL, Utc::now())
            .await,
        Err(RedisMoqPublicationError::BackendUnavailable)
    );
}
