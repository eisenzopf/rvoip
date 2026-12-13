//! Keyframe-request relay across a bridge.
//!
//! A bridge that transcodes or repacketizes owns no encoder state it could
//! answer a keyframe request from, and the egress leg's SSRC is not the
//! ingress sender's. So the bridge terminates the request on the egress leg
//! and issues a *new* request on the ingress leg, at most once per
//! [`DEFAULT_KEYFRAME_REQUEST_INTERVAL`] per direction. It never answers a
//! request itself.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::debug;

use crate::stream::{KeyframeRequest, MediaStream};

/// Minimum spacing between keyframe requests a bridge issues on one leg.
/// Matches the PLI interval RTP endpoints commonly enforce; a burst of
/// requests from the egress peer inside the window collapses into one.
pub const DEFAULT_KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_millis(500);

/// Forwarding tasks for one bridge generation. Forwards only while active;
/// dropping it stops forwarding.
pub(crate) struct KeyframeRelay {
    active: Arc<AtomicBool>,
    tasks: Vec<JoinHandle<()>>,
}

impl KeyframeRelay {
    /// Relay requests that `egress`'s peer sends about the media it receives
    /// from this bridge to `ingress`, the leg whose sender produces that
    /// media. `directions` lists `(egress, ingress)` pairs that carry media.
    /// Returns `None` when no egress leg surfaces keyframe requests.
    pub(crate) fn start(
        directions: Vec<(Arc<dyn MediaStream>, Arc<dyn MediaStream>)>,
        interval: Duration,
    ) -> Option<Self> {
        let active = Arc::new(AtomicBool::new(false));
        let tasks: Vec<_> = directions
            .into_iter()
            .filter_map(|(egress, ingress)| {
                let requests = egress.subscribe_keyframe_requests()?;
                Some(tokio::spawn(forward(
                    requests,
                    ingress,
                    interval,
                    Arc::clone(&active),
                )))
            })
            .collect();
        (!tasks.is_empty()).then_some(Self { active, tasks })
    }

    pub(crate) fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Release);
    }
}

impl Drop for KeyframeRelay {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
        for task in &self.tasks {
            task.abort();
        }
    }
}

async fn forward(
    mut requests: broadcast::Receiver<KeyframeRequest>,
    ingress: Arc<dyn MediaStream>,
    interval: Duration,
    active: Arc<AtomicBool>,
) {
    let mut last_sent: Option<Instant> = None;
    loop {
        let request = match requests.recv().await {
            Ok(request) => request,
            // Missed requests are covered by the next one: a keyframe
            // answers all of them.
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => break,
        };
        if !active.load(Ordering::Acquire) {
            continue;
        }
        let now = Instant::now();
        if last_sent.is_some_and(|sent| now.duration_since(sent) < interval) {
            metrics::counter!("rvoip_core_bridge_keyframe_requests_suppressed_total").increment(1);
            continue;
        }
        last_sent = Some(now);
        match ingress.request_keyframe(request) {
            Ok(()) => {
                metrics::counter!("rvoip_core_bridge_keyframe_requests_forwarded_total")
                    .increment(1);
            }
            Err(error) => debug!(%error, ?request, "ingress leg refused a keyframe request"),
        }
    }
}
