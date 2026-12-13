#![cfg(feature = "saml")]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{Duration, Utc};
use rvoip_redis::{RedisAuthConfig, RedisAuthProvider, RedisSamlReplayStore};
use rvoip_saml::SamlReplayStore;

static TEST_SEQUENCE: AtomicU64 = AtomicU64::new(0);
const ISSUER: &str = "https://idp.example.test";

fn live_store(test: &str) -> Option<RedisSamlReplayStore> {
    let url = std::env::var("RVOIP_REDIS_URL").ok()?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("test clock must follow the Unix epoch")
        .as_nanos();
    let sequence = TEST_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let namespace = format!(
        "rvoip:test:saml-replay:{test}:{}:{nanos}:{sequence}",
        std::process::id()
    );
    let provider =
        RedisAuthProvider::from_config(RedisAuthConfig::new(url).with_namespace(namespace))
            .expect("RVOIP_REDIS_URL must construct a Redis auth provider");
    Some(RedisSamlReplayStore::new(provider))
}

#[tokio::test]
async fn second_consume_is_refused_across_store_instances() {
    let Some(store) = live_store("second-consume") else {
        return;
    };
    let other_instance = store.clone();
    let expiry = Utc::now() + Duration::minutes(5);

    assert!(store.consume_once("a1", ISSUER, expiry).await.unwrap());
    assert!(!store.consume_once("a1", ISSUER, expiry).await.unwrap());
    assert!(!other_instance
        .consume_once("a1", ISSUER, expiry)
        .await
        .unwrap());

    // Scoped by issuer.
    assert!(store
        .consume_once("a1", "https://other-idp.example.test", expiry)
        .await
        .unwrap());
    store.provider().clear_namespace_for_tests().await.unwrap();
}

#[tokio::test]
async fn record_expires_at_not_on_or_after() {
    let Some(store) = live_store("expiry") else {
        return;
    };
    let expiry = Utc::now() + Duration::milliseconds(300);
    assert!(store.consume_once("short", ISSUER, expiry).await.unwrap());
    assert!(!store.consume_once("short", ISSUER, expiry).await.unwrap());

    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    let later = Utc::now() + Duration::minutes(5);
    assert!(store.consume_once("short", ISSUER, later).await.unwrap());

    // An already-expired instant does not leave a lasting record.
    let past = Utc::now() - Duration::minutes(1);
    assert!(store.consume_once("past", ISSUER, past).await.unwrap());
    store.provider().clear_namespace_for_tests().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_double_consume_is_refused() {
    let Some(store) = live_store("race") else {
        return;
    };
    let store = Arc::new(store);
    let expiry = Utc::now() + Duration::minutes(5);
    let tasks: Vec<_> = (0..32)
        .map(|_| {
            let store = Arc::clone(&store);
            tokio::spawn(async move { store.consume_once("race", ISSUER, expiry).await })
        })
        .collect();
    let mut accepted = 0;
    for task in tasks {
        if task.await.unwrap().unwrap() {
            accepted += 1;
        }
    }
    assert_eq!(accepted, 1);
    store.provider().clear_namespace_for_tests().await.unwrap();
}

#[tokio::test]
async fn unreachable_redis_refuses_the_assertion() {
    // Port 1 is reserved; nothing listens there.
    let provider = RedisAuthProvider::new("redis://127.0.0.1:1").unwrap();
    let store = RedisSamlReplayStore::new(provider);
    let result = store
        .consume_once("a1", ISSUER, Utc::now() + Duration::minutes(5))
        .await;
    assert!(result.is_err());
}
