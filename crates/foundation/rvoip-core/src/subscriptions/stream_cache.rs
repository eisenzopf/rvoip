//! Subscriber-side streams cached by multi-party fan-out.
//!
//! The cache is indexed by subscriber, then by Stream id, so the per-frame
//! lookup borrows the ids it is given and allocates nothing. A tuple key
//! would need owned ids, four `String` clones per subscriber per frame.

use std::collections::HashMap;
use std::sync::Arc;

use dashmap::DashMap;

use crate::ids::{ConnectionId, SessionId, StreamId};
use crate::stream::MediaStream;

/// Routes one subscriber receives on one Stream id: `(Session, publisher,
/// stream)`. Ids are unique, so this almost always holds one entry.
type Routes<V> = Vec<(SessionId, ConnectionId, V)>;

/// `(Session, subscriber, publisher, stream)` → the subscriber-side stream.
pub(crate) struct SubscriberStreamCache<V = Arc<dyn MediaStream>> {
    by_subscriber: DashMap<ConnectionId, HashMap<StreamId, Routes<V>>>,
}

impl<V> Default for SubscriberStreamCache<V> {
    fn default() -> Self {
        Self {
            by_subscriber: DashMap::new(),
        }
    }
}

impl<V: Clone> SubscriberStreamCache<V> {
    pub(crate) fn get(
        &self,
        sid: &SessionId,
        subscriber: &ConnectionId,
        publisher: &ConnectionId,
        stream: &StreamId,
    ) -> Option<V> {
        let streams = self.by_subscriber.get(subscriber)?;
        streams
            .get(stream)?
            .iter()
            .find(|(session, owner, _)| session == sid && owner == publisher)
            .map(|(_, _, cached)| cached.clone())
    }

    pub(crate) fn insert(
        &self,
        sid: &SessionId,
        subscriber: &ConnectionId,
        publisher: &ConnectionId,
        stream: &StreamId,
        cached: V,
    ) {
        let mut streams = self.by_subscriber.entry(subscriber.clone()).or_default();
        let routes = streams.entry(stream.clone()).or_default();
        match routes
            .iter_mut()
            .find(|(session, owner, _)| session == sid && owner == publisher)
        {
            Some(route) => route.2 = cached,
            None => routes.push((sid.clone(), publisher.clone(), cached)),
        }
    }

    pub(crate) fn remove(
        &self,
        sid: &SessionId,
        subscriber: &ConnectionId,
        publisher: &ConnectionId,
        stream: &StreamId,
    ) {
        self.retain_for(subscriber, |session, owner, route_stream| {
            session != sid || owner != publisher || route_stream != stream
        });
    }

    /// Keep only the entries for which `keep(session, subscriber, publisher,
    /// stream)` holds.
    pub(crate) fn retain(
        &self,
        keep: impl Fn(&SessionId, &ConnectionId, &ConnectionId, &StreamId) -> bool,
    ) {
        self.by_subscriber.retain(|subscriber, streams| {
            retain_streams(streams, |session, publisher, stream| {
                keep(session, subscriber, publisher, stream)
            });
            !streams.is_empty()
        });
    }

    /// Forget everything `conn` subscribes to or publishes.
    pub(crate) fn drop_connection(&self, conn: &ConnectionId) {
        self.by_subscriber.remove(conn);
        self.retain(|_, _, publisher, _| publisher != conn);
    }

    fn retain_for(
        &self,
        subscriber: &ConnectionId,
        keep: impl Fn(&SessionId, &ConnectionId, &StreamId) -> bool,
    ) {
        self.by_subscriber.remove_if_mut(subscriber, |_, streams| {
            retain_streams(streams, &keep);
            streams.is_empty()
        });
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.by_subscriber
            .iter()
            .map(|streams| streams.values().map(Vec::len).sum::<usize>())
            .sum()
    }
}

fn retain_streams<V>(
    streams: &mut HashMap<StreamId, Routes<V>>,
    keep: impl Fn(&SessionId, &ConnectionId, &StreamId) -> bool,
) {
    streams.retain(|stream, routes| {
        routes.retain(|(session, publisher, _)| keep(session, publisher, stream));
        !routes.is_empty()
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream() -> Arc<u8> {
        Arc::new(0)
    }

    #[test]
    fn entries_are_scoped_by_session_subscriber_publisher_and_stream() {
        let cache = SubscriberStreamCache::<Arc<u8>>::default();
        let (sid, other_sid) = (SessionId::new(), SessionId::new());
        let (sub, publisher, other_pub) = (
            ConnectionId::new(),
            ConnectionId::new(),
            ConnectionId::new(),
        );
        let strm = StreamId::new();
        cache.insert(&sid, &sub, &publisher, &strm, stream());
        cache.insert(&other_sid, &sub, &publisher, &strm, stream());
        cache.insert(&sid, &sub, &other_pub, &strm, stream());
        assert_eq!(cache.len(), 3);
        assert!(cache.get(&sid, &sub, &publisher, &strm).is_some());
        assert!(cache
            .get(&sid, &sub, &publisher, &StreamId::new())
            .is_none());
        assert!(cache
            .get(&sid, &ConnectionId::new(), &publisher, &strm)
            .is_none());

        cache.remove(&sid, &sub, &publisher, &strm);
        assert!(cache.get(&sid, &sub, &publisher, &strm).is_none());
        assert!(cache.get(&other_sid, &sub, &publisher, &strm).is_some());

        cache.retain(|session, _, _, _| session != &other_sid);
        assert_eq!(cache.len(), 1);
        cache.drop_connection(&other_pub);
        assert_eq!(cache.len(), 0);
        assert!(cache.by_subscriber.is_empty());
    }
}
