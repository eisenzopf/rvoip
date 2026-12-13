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
use crate::media_graph::{ManagedMediaRoute, MediaGraphRouteState, MediaGraphRouteStatus};
use crate::Result;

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
    /// second acknowledgement and closes immediately.
    pub async fn close(mut self) -> Result<()> {
        if let Some(route) = self.route.take() {
            if matches!(route.state(), MediaGraphRouteState::Terminal(_)) {
                drop(route);
            } else {
                let _ = route.remove().await?;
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
