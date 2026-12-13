//! Managed MediaGraph routes that feed a [`BroadcastPublisher`].
//!
//! [`Orchestrator::attach_broadcast_publisher`](crate::orchestrator::Orchestrator::attach_broadcast_publisher)
//! composes a broadcast from a Connection's reusable audio source: it adds a
//! managed MediaGraph sink in the publisher's codec whose target is the
//! publisher's own frame input. The graph transcodes once per codec group, so
//! several publishers in the same codec share one encode, and the source
//! receiver stays owned by the graph, so bridges, recorders and other
//! publishers keep reading the same source.

use std::fmt;
use std::sync::Arc;

use crate::broadcast::BroadcastPublisher;
use crate::ids::ConnectionId;
use crate::media_graph::{
    ManagedMediaRoute, MediaGraphRouteState, MediaGraphRouteStatus, GRAPH_CLOSED,
    GRAPH_REMOVAL_CANCELLED,
};
use crate::{Result, RvoipError};

/// Owning lease for a MediaGraph route that feeds a broadcast publisher.
///
/// Explicit [`Self::close`] removes the graph route and waits for the graph
/// to acknowledge it. Dropping the handle detaches the route without
/// waiting. Neither closes the publisher itself: the caller still owns it
/// and may attach it again or shut it down. Both paths are idempotent with
/// Connection and Session teardown, which end the route on their own.
#[must_use = "dropping the managed broadcast route immediately detaches it"]
pub struct ManagedBroadcastRoute {
    connection_id: ConnectionId,
    publisher: Arc<dyn BroadcastPublisher>,
    route: Option<ManagedMediaRoute>,
}

impl ManagedBroadcastRoute {
    pub(crate) fn new(
        connection_id: ConnectionId,
        publisher: Arc<dyn BroadcastPublisher>,
        route: ManagedMediaRoute,
    ) -> Self {
        Self {
            connection_id,
            publisher,
            route: Some(route),
        }
    }

    /// The Connection whose audio feeds the publisher.
    pub fn connection_id(&self) -> &ConnectionId {
        &self.connection_id
    }

    /// The publisher this route feeds.
    pub fn publisher(&self) -> &Arc<dyn BroadcastPublisher> {
        &self.publisher
    }

    /// Current lifecycle of the graph route, including its terminal reason
    /// once the source or the publisher has gone away.
    pub fn route_status(&self) -> MediaGraphRouteStatus {
        self.route
            .as_ref()
            .expect("managed broadcast route is present until close")
            .status()
    }

    /// Remove the graph route and await the graph's acknowledgement. A route
    /// that already ended (source disconnected, publisher closed) needs no
    /// second acknowledgement and closes immediately. A graph that already
    /// shut down (Connection teardown) has removed every route, so closing
    /// after it also returns `Ok(())`.
    pub async fn close(mut self) -> Result<()> {
        if let Some(route) = self.route.take() {
            if matches!(route.state(), MediaGraphRouteState::Terminal(_)) {
                drop(route);
            } else {
                match route.remove().await {
                    Ok(_) => {}
                    Err(RvoipError::InvalidState(detail))
                        if detail == GRAPH_CLOSED || detail == GRAPH_REMOVAL_CANCELLED => {}
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }
}

impl fmt::Debug for ManagedBroadcastRoute {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ManagedBroadcastRoute")
            .field("connection_id", &self.connection_id)
            .field("codec", &self.publisher.codec().name)
            .field("route", &self.route.as_ref().map(|route| route.state()))
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broadcast::{BroadcastDescriptor, BroadcastTransport};
    use crate::capability::CodecInfo;
    use crate::media_graph::start_media_graph;
    use crate::stream::MediaFrame;
    use tokio::sync::mpsc;

    fn pcmu() -> CodecInfo {
        CodecInfo {
            name: "PCMU".to_owned(),
            clock_rate_hz: 8_000,
            channels: 1,
            fmtp: None,
            payload_type: None,
        }
    }

    struct Publisher(mpsc::Sender<MediaFrame>);

    #[async_trait::async_trait]
    impl BroadcastPublisher for Publisher {
        fn descriptor(&self) -> BroadcastDescriptor {
            BroadcastDescriptor {
                transport: BroadcastTransport::UctpQuic,
                namespace: "managed-broadcast".into(),
                audio_track: "audio".into(),
                catalog_track: None,
                protocol_version: "test".into(),
            }
        }

        fn codec(&self) -> CodecInfo {
            pcmu()
        }

        fn frames_out(&self) -> mpsc::Sender<MediaFrame> {
            self.0.clone()
        }

        async fn close(self: Arc<Self>) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn close_after_graph_teardown_is_ok() {
        let (_source_tx, source_rx) = mpsc::channel(1);
        let graph = start_media_graph(source_rx, pcmu(), Default::default()).unwrap();
        let (frames_tx, _frames_rx) = mpsc::channel(1);
        let mut route = graph.add_managed_sink(pcmu(), frames_tx.clone()).unwrap();
        let status = route.status();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while status.state() != MediaGraphRouteState::Active {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("route becomes active");
        // Teardown wins the race: the actor no longer takes commands while
        // the status has not yet reported the shutdown.
        route.detach_from_graph_for_test();
        assert_eq!(route.state(), MediaGraphRouteState::Active);
        let managed = ManagedBroadcastRoute {
            connection_id: ConnectionId::new(),
            publisher: Arc::new(Publisher(frames_tx)),
            route: Some(route),
        };
        managed.close().await.expect("close after teardown");
        drop(graph);
    }
}
