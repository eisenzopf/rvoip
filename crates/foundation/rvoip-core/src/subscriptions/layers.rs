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

use std::fmt;
use std::sync::Arc;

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

type PublisherStreamKey = (SessionId, ConnectionId, StreamId);

#[derive(Clone)]
struct LayerRow {
    source: StreamId,
    layer: MediaLayer,
}

/// The layers of one source: `(layer, stream)` sorted by layer.
type SourceLayers = Arc<Vec<(MediaLayer, StreamId)>>;

/// Where a frame on a layered Stream goes.
pub(crate) struct LayerRoute {
    /// The source the Stream is a layer of. Subscriber-side streams are
    /// keyed by this, so a layer switch keeps the subscriber's stream.
    pub(crate) source: StreamId,
    /// The layer this frame carries.
    pub(crate) layer: MediaLayer,
    /// Every layer of the source, sorted by layer.
    pub(crate) layers: SourceLayers,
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

/// Layer registrations and subscriber layer choices.
#[derive(Default)]
pub(crate) struct StreamLayerTable {
    by_stream: DashMap<PublisherStreamKey, LayerRow>,
    by_source: DashMap<PublisherStreamKey, SourceLayers>,
    choices: DashMap<ConnectionId, MediaLayer>,
}

impl StreamLayerTable {
    pub(crate) fn is_empty(&self) -> bool {
        self.by_stream.is_empty()
    }

    /// Record `stream` as `layer` of `source`. Re-registering a Stream moves
    /// it; registering another Stream at a layer the source already has
    /// replaces that layer's Stream.
    pub(crate) fn set_layer(
        &self,
        sid: &SessionId,
        publisher: &ConnectionId,
        source: &StreamId,
        stream: &StreamId,
        layer: MediaLayer,
    ) {
        self.clear_layer(sid, publisher, stream);
        let source_key = (sid.clone(), publisher.clone(), source.clone());
        let mut entry = self.by_source.entry(source_key).or_default();
        let mut layers: Vec<(MediaLayer, StreamId)> = entry
            .iter()
            .filter(|(existing, _)| *existing != layer)
            .cloned()
            .collect();
        if let Some((_, displaced)) = entry.iter().find(|(existing, _)| *existing == layer) {
            self.by_stream
                .remove(&(sid.clone(), publisher.clone(), displaced.clone()));
        }
        layers.push((layer, stream.clone()));
        layers.sort_by_key(|(layer, _)| *layer);
        *entry = Arc::new(layers);
        self.by_stream.insert(
            (sid.clone(), publisher.clone(), stream.clone()),
            LayerRow {
                source: source.clone(),
                layer,
            },
        );
    }

    /// Forget `stream`'s layer registration. Returns the source it belonged
    /// to when that source has no layers left.
    pub(crate) fn clear_layer(
        &self,
        sid: &SessionId,
        publisher: &ConnectionId,
        stream: &StreamId,
    ) -> Option<StreamId> {
        let (_, row) = self
            .by_stream
            .remove(&(sid.clone(), publisher.clone(), stream.clone()))?;
        let source_key = (sid.clone(), publisher.clone(), row.source.clone());
        let emptied = {
            let mut entry = self.by_source.get_mut(&source_key)?;
            let layers: Vec<_> = entry
                .iter()
                .filter(|(_, existing)| existing != stream)
                .cloned()
                .collect();
            let emptied = layers.is_empty();
            *entry = Arc::new(layers);
            emptied
        };
        if emptied {
            self.by_source
                .remove_if(&source_key, |_, layers| layers.is_empty());
            return Some(row.source);
        }
        None
    }

    /// Route for a frame on `stream`, or `None` when it is not a layer.
    pub(crate) fn route(
        &self,
        sid: &SessionId,
        publisher: &ConnectionId,
        stream: &StreamId,
    ) -> Option<LayerRoute> {
        let row = self
            .by_stream
            .get(&(sid.clone(), publisher.clone(), stream.clone()))?
            .clone();
        let layers = self
            .by_source
            .get(&(sid.clone(), publisher.clone(), row.source.clone()))?
            .clone();
        Some(LayerRoute {
            source: row.source,
            layer: row.layer,
            layers,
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
        self.by_stream
            .retain(|(_, publisher, _), _| publisher != conn);
        self.by_source
            .retain(|(_, publisher, _), _| publisher != conn);
    }

    pub(crate) fn drop_session(&self, sid: &SessionId) {
        self.by_stream.retain(|(session, _, _), _| session != sid);
        self.by_source.retain(|(session, _, _), _| session != sid);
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

        assert_eq!(table.clear_layer(&sid, &publisher, &low), None);
        assert_eq!(table.clear_layer(&sid, &publisher, &high2), Some(source));
        assert!(table.is_empty());
        assert!(table.by_source.is_empty());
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
        assert!(table.by_source.is_empty());
    }
}
