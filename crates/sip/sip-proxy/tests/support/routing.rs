use std::collections::HashMap;
use std::net::SocketAddr;

use async_trait::async_trait;
use rvoip_sip_core::Uri;
use rvoip_sip_proxy::{ForkMode, RedirectDecision, RedirectInfo, RedirectInterceptor};
use rvoip_sip_transport::resolver::{ResolvedTarget, Resolver, ResolverError};
use tokio::sync::Mutex;

#[derive(Default)]
pub struct CannedResolver {
    responses: Mutex<HashMap<String, Vec<ResolvedTarget>>>,
    calls: Mutex<Vec<String>>,
}

impl CannedResolver {
    pub async fn set(&self, uri: &str, targets: Vec<ResolvedTarget>) {
        self.responses.lock().await.insert(uri.into(), targets);
    }

    pub async fn calls(&self) -> Vec<String> {
        self.calls.lock().await.clone()
    }
}

#[async_trait]
impl Resolver for CannedResolver {
    async fn resolve(&self, uri: &Uri) -> Result<Vec<ResolvedTarget>, ResolverError> {
        let key = uri.to_string();
        self.calls.lock().await.push(key.clone());
        self.responses
            .lock()
            .await
            .get(&key)
            .cloned()
            .ok_or(ResolverError::NoCandidates)
    }
}

pub struct FixedRedirectTargets {
    pub targets: Vec<SocketAddr>,
}

#[async_trait]
impl RedirectInterceptor for FixedRedirectTargets {
    async fn on_redirect(&self, _info: RedirectInfo) -> Option<RedirectDecision> {
        Some(RedirectDecision::ReFork {
            mode: ForkMode::Sequential,
            targets: self.targets.clone(),
        })
    }
}
