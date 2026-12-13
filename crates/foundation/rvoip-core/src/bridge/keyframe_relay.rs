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
    /// Returns `None` when no egress leg surfaces keyframe requests, without
    /// allocating, cloning a stream or spawning a task: bridges whose
    /// transports do not surface keyframe requests (every audio transport
    /// today) pay nothing beyond one `subscribe_keyframe_requests` call per
    /// direction at setup.
    pub(crate) fn start<'a>(
        directions: impl IntoIterator<Item = (&'a Arc<dyn MediaStream>, &'a Arc<dyn MediaStream>)>,
        interval: Duration,
    ) -> Option<Self> {
        let mut relay: Option<Self> = None;
        for (egress, ingress) in directions {
            let Some(requests) = egress.subscribe_keyframe_requests() else {
                continue;
            };
            let relay = relay.get_or_insert_with(|| Self {
                active: Arc::new(AtomicBool::new(false)),
                tasks: Vec::with_capacity(2),
            });
            relay.tasks.push(tokio::spawn(forward(
                requests,
                Arc::clone(ingress),
                interval,
                Arc::clone(&relay.active),
            )));
        }
        relay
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::CodecInfo;
    use crate::connection::Direction;
    use crate::ids::StreamId;
    use crate::stream::{MediaFrame, QualitySnapshot, StreamKind};
    use tokio::sync::mpsc;

    struct Leg {
        requests: Option<broadcast::Sender<KeyframeRequest>>,
    }

    #[async_trait::async_trait]
    impl MediaStream for Leg {
        fn id(&self) -> StreamId {
            StreamId::new()
        }
        fn kind(&self) -> StreamKind {
            StreamKind::Audio
        }
        fn codec(&self) -> CodecInfo {
            CodecInfo {
                name: "PCMU".to_owned(),
                clock_rate_hz: 8_000,
                channels: 1,
                fmtp: None,
                payload_type: None,
            }
        }
        fn direction(&self) -> Direction {
            Direction::Inbound
        }
        fn frames_in(&self) -> mpsc::Receiver<MediaFrame> {
            mpsc::channel(1).1
        }
        fn frames_out(&self) -> mpsc::Sender<MediaFrame> {
            mpsc::channel(1).0
        }
        fn quality_snapshot(&self) -> QualitySnapshot {
            QualitySnapshot::default()
        }
        fn subscribe_keyframe_requests(&self) -> Option<broadcast::Receiver<KeyframeRequest>> {
            self.requests.as_ref().map(broadcast::Sender::subscribe)
        }
        async fn close(self: Arc<Self>) -> crate::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn legs_without_keyframe_requests_start_nothing() {
        let a: Arc<dyn MediaStream> = Arc::new(Leg { requests: None });
        let b: Arc<dyn MediaStream> = Arc::new(Leg { requests: None });
        let relay = KeyframeRelay::start([(&b, &a), (&a, &b)], DEFAULT_KEYFRAME_REQUEST_INTERVAL);
        assert!(relay.is_none());
        // No stream was cloned into a task.
        assert_eq!(Arc::strong_count(&a), 1);
        assert_eq!(Arc::strong_count(&b), 1);
    }

    #[tokio::test]
    async fn only_surfacing_legs_get_a_task() {
        let (requests, _) = broadcast::channel(4);
        let a: Arc<dyn MediaStream> = Arc::new(Leg { requests: None });
        let b: Arc<dyn MediaStream> = Arc::new(Leg {
            requests: Some(requests),
        });
        let relay = KeyframeRelay::start([(&b, &a), (&a, &b)], DEFAULT_KEYFRAME_REQUEST_INTERVAL)
            .expect("one leg surfaces keyframe requests");
        assert_eq!(relay.tasks.len(), 1);
        // The task holds the ingress leg `a`; `b` is only read at setup.
        assert_eq!(Arc::strong_count(&a), 2);
        assert_eq!(Arc::strong_count(&b), 1);
    }
}
