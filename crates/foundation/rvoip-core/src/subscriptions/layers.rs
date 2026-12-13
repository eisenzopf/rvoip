//! Per-subscriber layer choice for layered (simulcast) publisher sources.
//!
//! A publisher that sends one source at several qualities publishes each
//! quality as its own Stream. [`StreamLayerTable`] records which Streams are
//! layers of the same source, and which layer each subscriber Connection
//! wants. [`crate::Orchestrator::fanout_frame`] consults it so a subscriber
//! receives exactly one layer of each source, on one subscriber-side stream,
//! even when it switches layers.
//!
//! Streams that are not registered as layers are untouched: fan-out works
//! exactly as before for them.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use dashmap::DashMap;

use crate::ids::{ConnectionId, SessionId, StreamId};

/// One quality layer of a layered publisher source.
///
/// Higher values carry more quality (for simulcast, a higher resolution or
/// bitrate). The values are opaque to core: a publisher numbers its layers
/// and subscribers ask for one by number. A subscriber that asks for a layer
/// the source does not have receives the closest lower layer, or the lowest
/// layer when every layer is higher.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MediaLayer(u8);

impl MediaLayer {
    /// The lowest layer.
    pub const LOW: Self = Self(0);
    /// A middle layer.
    pub const MEDIUM: Self = Self(1);
    /// A high layer.
    pub const HIGH: Self = Self(2);

    /// A layer by number; higher is better quality.
    #[must_use]
    pub const fn new(index: u8) -> Self {
        Self(index)
    }

    /// The layer's number.
    #[must_use]
    pub const fn index(self) -> u8 {
        self.0
    }
}

impl fmt::Display for MediaLayer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "layer {}", self.0)
    }
}

/// Entries for one id, scoped by Session and publisher. Ids are unique in
/// practice, so these vectors hold one entry.
type Scoped<T> = Vec<(SessionId, ConnectionId, T)>;

fn find<'a, T>(rows: &'a Scoped<T>, sid: &SessionId, publisher: &ConnectionId) -> Option<&'a T> {
    rows.iter()
        .find(|(session, owner, _)| session == sid && owner == publisher)
        .map(|(_, _, value)| value)
}

fn find_mut<'a, T>(
    rows: &'a mut Scoped<T>,
    sid: &SessionId,
    publisher: &ConnectionId,
) -> Option<&'a mut T> {
    rows.iter_mut()
        .find(|(session, owner, _)| session == sid && owner == publisher)
        .map(|(_, _, value)| value)
}

fn take<T>(rows: &mut Scoped<T>, sid: &SessionId, publisher: &ConnectionId) -> Option<T> {
    let index = rows
        .iter()
        .position(|(session, owner, _)| session == sid && owner == publisher)?;
    Some(rows.swap_remove(index).2)
}

#[derive(Clone)]
struct LayerRow {
    source: StreamId,
    layer: MediaLayer,
}

/// The layers of one source: `(layer, stream)` sorted by layer.
type SourceLayers = Arc<Vec<(MediaLayer, StreamId)>>;

#[derive(Default)]
struct SourceEntry {
    layers: SourceLayers,
    /// Layer Streams that ended while the source went on. Their
    /// subscribers stay subscribers of the source until it ends.
    retired: Vec<StreamId>,
    /// `layers` and `retired` together: every Stream whose subscribers
    /// receive this source.
    members: Arc<Vec<StreamId>>,
}

impl SourceEntry {
    fn refresh_members(&mut self) {
        self.members = Arc::new(
            self.layers
                .iter()
                .map(|(_, stream)| stream.clone())
                .chain(self.retired.iter().cloned())
                .collect(),
        );
    }
}

/// A source whose last layer is gone.
pub(crate) struct EmptiedSource {
    /// The source id subscriber-side streams were keyed by.
    pub(crate) source: StreamId,
    /// Layer Streams that ended earlier; their subscriptions can go now.
    pub(crate) retired: Vec<StreamId>,
}

/// What ending a publisher Stream means for layering.
pub(crate) enum LayerEnd {
    /// The Stream was not a layer.
    NotLayer,
    /// Other layers of its source go on; its subscribers stay with them.
    SourceContinues,
    /// It was the source's last layer.
    SourceEnded(EmptiedSource),
}

/// Where a frame on a layered Stream goes.
pub(crate) struct LayerRoute {
    /// The source the Stream is a layer of. Subscriber-side streams are
    /// keyed by this, so a layer switch keeps the subscriber's stream.
    pub(crate) source: StreamId,
    /// The layer this frame carries.
    pub(crate) layer: MediaLayer,
    /// Every layer of the source, sorted by layer.
    pub(crate) layers: SourceLayers,
    /// Every Stream whose subscribers receive the source.
    pub(crate) members: Arc<Vec<StreamId>>,
}

impl LayerRoute {
    /// The layer a subscriber with `preference` receives from this source.
    pub(crate) fn selected(&self, preference: Option<MediaLayer>) -> Option<MediaLayer> {
        select_layer(&self.layers, preference)
    }
}

fn select_layer(
    layers: &[(MediaLayer, StreamId)],
    preference: Option<MediaLayer>,
) -> Option<MediaLayer> {
    let highest = layers.last().map(|(layer, _)| *layer);
    let Some(wanted) = preference else {
        return highest;
    };
    layers
        .iter()
        .rev()
        .map(|(layer, _)| *layer)
        .find(|layer| *layer <= wanted)
        .or_else(|| layers.first().map(|(layer, _)| *layer))
}

#[derive(Default)]
struct Inner {
    /// Layer registrations by layer Stream id.
    streams: HashMap<StreamId, Scoped<LayerRow>>,
    /// Layered sources by source id.
    sources: HashMap<StreamId, Scoped<SourceEntry>>,
}

impl Inner {
    fn registrations(&self) -> usize {
        self.streams.values().map(Vec::len).sum()
    }

    /// Remove `stream`'s registration. With `retire`, the Stream ended and
    /// its subscribers stay with the source; otherwise it simply stops
    /// being a layer.
    fn unregister(
        &mut self,
        sid: &SessionId,
        publisher: &ConnectionId,
        stream: &StreamId,
        retire: bool,
    ) -> Option<Option<EmptiedSource>> {
        let rows = self.streams.get_mut(stream)?;
        let row = take(rows, sid, publisher)?;
        if rows.is_empty() {
            self.streams.remove(stream);
        }
        let Some(entries) = self.sources.get_mut(&row.source) else {
            return Some(None);
        };
        let Some(entry) = find_mut(entries, sid, publisher) else {
            return Some(None);
        };
        entry.layers = Arc::new(
            entry
                .layers
                .iter()
                .filter(|(_, existing)| existing != stream)
                .cloned()
                .collect(),
        );
        if retire {
            entry.retired.push(stream.clone());
        }
        if !entry.layers.is_empty() {
            entry.refresh_members();
            return Some(None);
        }
        let entry = take(entries, sid, publisher).unwrap_or_default();
        if entries.is_empty() {
            self.sources.remove(&row.source);
        }
        Some(Some(EmptiedSource {
            source: row.source,
            retired: entry.retired,
        }))
    }

    fn retain_scope(&mut self, keep: impl Fn(&SessionId, &ConnectionId) -> bool) {
        self.streams.retain(|_, rows| {
            rows.retain(|(sid, publisher, _)| keep(sid, publisher));
            !rows.is_empty()
        });
        self.sources.retain(|_, rows| {
            rows.retain(|(sid, publisher, _)| keep(sid, publisher));
            !rows.is_empty()
        });
    }
}

/// Layer registrations and subscriber layer choices.
///
/// Fan-out reads [`Self::has_layers`] on every frame. It is one atomic load,
/// so a process that never registers a layer pays nothing more per frame.
#[derive(Default)]
pub(crate) struct StreamLayerTable {
    /// Number of layer registrations, kept in step with `inner` under its
    /// write lock.
    registered: AtomicUsize,
    inner: RwLock<Inner>,
    choices: DashMap<ConnectionId, MediaLayer>,
}

impl StreamLayerTable {
    // A writer that panics can leave at worst a stale layer row, which
    // connection or session teardown removes. Fan-out must keep running, so
    // a poisoned lock is still used.
    fn read(&self) -> RwLockReadGuard<'_, Inner> {
        self.inner.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, Inner> {
        self.inner.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether any Stream is registered as a layer.
    pub(crate) fn has_layers(&self) -> bool {
        self.registered.load(Ordering::Acquire) != 0
    }

    fn publish_count(&self, inner: &Inner) {
        self.registered
            .store(inner.registrations(), Ordering::Release);
    }

    /// Record `stream` as `layer` of `source`. Re-registering a Stream moves
    /// it; registering another Stream at a layer the source already has
    /// replaces that layer's Stream. Returns the source `stream` left when
    /// that source has no layers left.
    pub(crate) fn set_layer(
        &self,
        sid: &SessionId,
        publisher: &ConnectionId,
        source: &StreamId,
        stream: &StreamId,
        layer: MediaLayer,
    ) -> Option<EmptiedSource> {
        let mut inner = self.write();
        let previous = inner
            .streams
            .get(stream)
            .and_then(|rows| find(rows, sid, publisher))
            .map(|row| row.source.clone());
        let mut emptied = None;
        if previous.is_some() {
            // Keep the old source alive while re-registering on it.
            let moved = previous.as_ref() != Some(source);
            if let Some(left) = inner.unregister(sid, publisher, stream, false).flatten() {
                if moved {
                    emptied = Some(left);
                } else {
                    // Same source and it was the only layer: carry its
                    // retired Streams over to the re-created entry.
                    let entries = inner.sources.entry(source.clone()).or_default();
                    entries.push((
                        sid.clone(),
                        publisher.clone(),
                        SourceEntry {
                            retired: left.retired,
                            ..SourceEntry::default()
                        },
                    ));
                }
            }
        }
        // A Stream registered again is live, not retired.
        for rows in inner.sources.values_mut() {
            for (session, owner, entry) in rows.iter_mut() {
                if session == sid && owner == publisher && entry.retired.contains(stream) {
                    entry.retired.retain(|retired| retired != stream);
                    entry.refresh_members();
                }
            }
        }
        if find(
            inner.sources.get(source).map_or(&Vec::new(), |rows| rows),
            sid,
            publisher,
        )
        .is_none()
        {
            inner.sources.entry(source.clone()).or_default().push((
                sid.clone(),
                publisher.clone(),
                SourceEntry::default(),
            ));
        }
        let displaced = {
            let rows = inner.sources.get_mut(source).expect("source entry");
            let entry = find_mut(rows, sid, publisher).expect("source entry");
            let displaced = entry
                .layers
                .iter()
                .find(|(existing, _)| *existing == layer)
                .map(|(_, stream)| stream.clone());
            let mut layers: Vec<_> = entry
                .layers
                .iter()
                .filter(|(existing, _)| *existing != layer)
                .cloned()
                .collect();
            layers.push((layer, stream.clone()));
            layers.sort_by_key(|(layer, _)| *layer);
            entry.layers = Arc::new(layers);
            entry.refresh_members();
            displaced
        };
        if let Some(displaced) = displaced {
            // The displaced Stream is no longer a layer of anything.
            if let Some(rows) = inner.streams.get_mut(&displaced) {
                take(rows, sid, publisher);
                if rows.is_empty() {
                    inner.streams.remove(&displaced);
                }
            }
        }
        inner.streams.entry(stream.clone()).or_default().push((
            sid.clone(),
            publisher.clone(),
            LayerRow {
                source: source.clone(),
                layer,
            },
        ));
        self.publish_count(&inner);
        emptied
    }

    /// Stop treating `stream` as a layer; it goes on as an ordinary Stream.
    /// Returns its source when that source has no layers left.
    pub(crate) fn clear_layer(
        &self,
        sid: &SessionId,
        publisher: &ConnectionId,
        stream: &StreamId,
    ) -> Option<EmptiedSource> {
        if !self.has_layers() {
            return None;
        }
        let mut inner = self.write();
        let emptied = inner.unregister(sid, publisher, stream, false).flatten();
        self.publish_count(&inner);
        emptied
    }

    /// The publisher Stream `stream` ended.
    pub(crate) fn end_layer(
        &self,
        sid: &SessionId,
        publisher: &ConnectionId,
        stream: &StreamId,
    ) -> LayerEnd {
        if !self.has_layers() {
            return LayerEnd::NotLayer;
        }
        let mut inner = self.write();
        let outcome = match inner.unregister(sid, publisher, stream, true) {
            None => LayerEnd::NotLayer,
            Some(None) => LayerEnd::SourceContinues,
            Some(Some(emptied)) => LayerEnd::SourceEnded(emptied),
        };
        self.publish_count(&inner);
        outcome
    }

    /// Route for a frame on `stream`, or `None` when it is not a layer.
    /// A miss allocates nothing.
    pub(crate) fn route(
        &self,
        sid: &SessionId,
        publisher: &ConnectionId,
        stream: &StreamId,
    ) -> Option<LayerRoute> {
        if !self.has_layers() {
            return None;
        }
        let inner = self.read();
        let row = find(inner.streams.get(stream)?, sid, publisher)?;
        let entry = find(inner.sources.get(&row.source)?, sid, publisher)?;
        Some(LayerRoute {
            source: row.source.clone(),
            layer: row.layer,
            layers: Arc::clone(&entry.layers),
            members: Arc::clone(&entry.members),
        })
    }

    /// The layered source `stream` belongs to, live or retired, and every
    /// Stream whose subscribers receive that source.
    pub(crate) fn source_of_member(
        &self,
        sid: &SessionId,
        publisher: &ConnectionId,
        stream: &StreamId,
    ) -> Option<(StreamId, Arc<Vec<StreamId>>)> {
        if !self.has_layers() {
            return None;
        }
        let inner = self.read();
        inner.sources.iter().find_map(|(source, rows)| {
            find(rows, sid, publisher)
                .filter(|entry| entry.members.contains(stream))
                .map(|entry| (source.clone(), Arc::clone(&entry.members)))
        })
    }

    pub(crate) fn set_choice(&self, subscriber: &ConnectionId, layer: Option<MediaLayer>) {
        match layer {
            Some(layer) => {
                self.choices.insert(subscriber.clone(), layer);
            }
            None => {
                self.choices.remove(subscriber);
            }
        }
    }

    pub(crate) fn choice(&self, subscriber: &ConnectionId) -> Option<MediaLayer> {
        self.choices.get(subscriber).map(|entry| *entry)
    }

    /// Forget every layer `conn` publishes and its own layer choice.
    pub(crate) fn drop_connection(&self, conn: &ConnectionId) {
        self.choices.remove(conn);
        if !self.has_layers() {
            return;
        }
        let mut inner = self.write();
        inner.retain_scope(|_, publisher| publisher != conn);
        self.publish_count(&inner);
    }

    pub(crate) fn drop_session(&self, sid: &SessionId) {
        if !self.has_layers() {
            return;
        }
        let mut inner = self.write();
        inner.retain_scope(|session, _| session != sid);
        self.publish_count(&inner);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layers(values: &[u8]) -> Vec<(MediaLayer, StreamId)> {
        values
            .iter()
            .map(|value| (MediaLayer::new(*value), StreamId::new()))
            .collect()
    }

    #[test]
    fn selection_prefers_the_closest_lower_layer() {
        let available = layers(&[0, 2, 4]);
        assert_eq!(select_layer(&available, None), Some(MediaLayer::new(4)));
        assert_eq!(
            select_layer(&available, Some(MediaLayer::new(4))),
            Some(MediaLayer::new(4))
        );
        assert_eq!(
            select_layer(&available, Some(MediaLayer::new(3))),
            Some(MediaLayer::new(2))
        );
        assert_eq!(
            select_layer(&available, Some(MediaLayer::new(9))),
            Some(MediaLayer::new(4))
        );
        assert_eq!(
            select_layer(&layers(&[1, 2]), Some(MediaLayer::new(0))),
            Some(MediaLayer::new(1))
        );
        assert_eq!(select_layer(&[], Some(MediaLayer::LOW)), None);
    }

    #[test]
    fn registering_and_clearing_layers_keeps_both_indexes_in_step() {
        let table = StreamLayerTable::default();
        let sid = SessionId::new();
        let publisher = ConnectionId::new();
        let source = StreamId::new();
        let low = StreamId::new();
        let high = StreamId::new();
        table.set_layer(&sid, &publisher, &source, &low, MediaLayer::LOW);
        table.set_layer(&sid, &publisher, &source, &high, MediaLayer::HIGH);

        let route = table.route(&sid, &publisher, &low).expect("low route");
        assert_eq!(route.source, source);
        assert_eq!(route.layer, MediaLayer::LOW);
        assert_eq!(route.layers.len(), 2);
        assert_eq!(route.selected(None), Some(MediaLayer::HIGH));
        assert_eq!(
            route.selected(Some(MediaLayer::MEDIUM)),
            Some(MediaLayer::LOW)
        );

        // A second Stream at the same layer replaces the first.
        let high2 = StreamId::new();
        table.set_layer(&sid, &publisher, &source, &high2, MediaLayer::HIGH);
        assert!(table.route(&sid, &publisher, &high).is_none());
        assert_eq!(
            table.route(&sid, &publisher, &high2).unwrap().layers.len(),
            2
        );

        assert!(table.clear_layer(&sid, &publisher, &low).is_none());
        let emptied = table
            .clear_layer(&sid, &publisher, &high2)
            .expect("last layer empties the source");
        assert_eq!(emptied.source, source);
        assert!(emptied.retired.is_empty());
        assert!(!table.has_layers());
        assert!(table.read().sources.is_empty());
        assert!(table.read().streams.is_empty());
    }

    #[test]
    fn a_layer_that_ends_stays_a_member_until_the_source_ends() {
        let table = StreamLayerTable::default();
        let sid = SessionId::new();
        let publisher = ConnectionId::new();
        let low = StreamId::new();
        let high = StreamId::new();
        // The source is named after its high layer, as the docs allow.
        table.set_layer(&sid, &publisher, &high, &low, MediaLayer::LOW);
        table.set_layer(&sid, &publisher, &high, &high, MediaLayer::HIGH);

        assert!(matches!(
            table.end_layer(&sid, &publisher, &high),
            LayerEnd::SourceContinues
        ));
        let route = table.route(&sid, &publisher, &low).expect("low goes on");
        assert_eq!(route.source, high);
        assert_eq!(route.layers.len(), 1);
        assert!(route.members.contains(&high), "high's viewers stay");
        assert!(route.members.contains(&low));

        let LayerEnd::SourceEnded(emptied) = table.end_layer(&sid, &publisher, &low) else {
            panic!("the last layer ends the source");
        };
        assert_eq!(emptied.source, high);
        assert_eq!(emptied.retired.len(), 2);
        assert!(!table.has_layers());
        assert!(matches!(
            table.end_layer(&sid, &publisher, &low),
            LayerEnd::NotLayer
        ));
    }

    #[test]
    fn moving_the_last_layer_reports_the_emptied_source() {
        let table = StreamLayerTable::default();
        let sid = SessionId::new();
        let publisher = ConnectionId::new();
        let old_source = StreamId::new();
        let new_source = StreamId::new();
        let stream = StreamId::new();
        assert!(table
            .set_layer(&sid, &publisher, &old_source, &stream, MediaLayer::LOW)
            .is_none());
        // Re-registering on the same source empties nothing.
        assert!(table
            .set_layer(&sid, &publisher, &old_source, &stream, MediaLayer::HIGH)
            .is_none());
        let emptied = table
            .set_layer(&sid, &publisher, &new_source, &stream, MediaLayer::LOW)
            .expect("old source emptied");
        assert_eq!(emptied.source, old_source);
        assert_eq!(
            table.route(&sid, &publisher, &stream).unwrap().source,
            new_source
        );
        assert_eq!(table.registered.load(Ordering::Acquire), 1);
    }

    #[test]
    fn dropping_a_connection_forgets_its_layers_and_choice() {
        let table = StreamLayerTable::default();
        let sid = SessionId::new();
        let publisher = ConnectionId::new();
        let subscriber = ConnectionId::new();
        let stream = StreamId::new();
        table.set_layer(&sid, &publisher, &stream, &stream, MediaLayer::LOW);
        table.set_choice(&subscriber, Some(MediaLayer::HIGH));
        table.drop_connection(&subscriber);
        assert_eq!(table.choice(&subscriber), None);
        assert!(table.route(&sid, &publisher, &stream).is_some());
        table.drop_connection(&publisher);
        assert!(table.route(&sid, &publisher, &stream).is_none());
        assert!(!table.has_layers());
        assert!(table.read().sources.is_empty());
    }
}
