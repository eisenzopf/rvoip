//! Caller input other than speech for AI attachments.
//!
//! Only an attachment whose `DialogProvider` supports an input kind registers
//! here, so one that does not costs nothing. Lookups happen once per received
//! keypress, never per media frame. Digits may be a PIN or a card number:
//! nothing in this module logs or formats them.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use tokio::sync::mpsc;
use tracing::warn;

use crate::harness::DialogInputEvent;
use crate::ids::{AiAttachmentId, ConnectionId};

/// Keypresses one attachment holds while its dialog session is busy.
pub(crate) const AI_INPUT_QUEUE_CAPACITY: usize = 64;

/// The attachments that accept input, by the Connection they are attached to.
#[derive(Default)]
pub(crate) struct AiInputRoutes {
    /// Live registrations. While it is zero a keypress costs one load.
    registered: AtomicUsize,
    by_connection: DashMap<ConnectionId, Vec<(AiAttachmentId, mpsc::Sender<DialogInputEvent>)>>,
}

impl AiInputRoutes {
    /// Route input on `connection_id` to the returned queue until the returned
    /// registration is dropped.
    pub(crate) fn register(
        self: &Arc<Self>,
        connection_id: ConnectionId,
        attachment_id: AiAttachmentId,
    ) -> (AiInputRegistration, AiInputQueue) {
        let (sender, receiver) = mpsc::channel(AI_INPUT_QUEUE_CAPACITY);
        self.by_connection
            .entry(connection_id.clone())
            .or_default()
            .push((attachment_id.clone(), sender));
        self.registered.fetch_add(1, Ordering::Release);
        (
            AiInputRegistration {
                routes: Arc::clone(self),
                connection_id,
                attachment_id,
            },
            AiInputQueue {
                receiver: Some(receiver),
                waiting: None,
            },
        )
    }

    /// Queue each digit, in order, for every attachment on `connection_id`
    /// that accepts DTMF. Never waits: a keypress that finds a full queue is
    /// dropped and counted.
    pub(crate) fn deliver_dtmf(
        &self,
        connection_id: &ConnectionId,
        digits: &str,
        duration_ms: u32,
    ) {
        if self.registered.load(Ordering::Acquire) == 0 {
            return;
        }
        let Some(targets) = self.by_connection.get(connection_id) else {
            return;
        };
        for event in digits
            .chars()
            .filter_map(|digit| DialogInputEvent::dtmf(digit, duration_ms))
        {
            for (attachment_id, sender) in targets.iter() {
                if let Err(mpsc::error::TrySendError::Full(_)) = sender.try_send(event.clone()) {
                    metrics::counter!("rvoip_ai_input_dropped_total", "kind" => "dtmf")
                        .increment(1);
                    warn!(%attachment_id, "AI input queue is full; dropped a DTMF keypress");
                }
            }
        }
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.by_connection.is_empty() && self.registered.load(Ordering::Acquire) == 0
    }
}

/// Keeps one attachment's input route installed.
pub(crate) struct AiInputRegistration {
    routes: Arc<AiInputRoutes>,
    connection_id: ConnectionId,
    attachment_id: AiAttachmentId,
}

impl Drop for AiInputRegistration {
    fn drop(&mut self) {
        self.routes.registered.fetch_sub(1, Ordering::Release);
        if let Entry::Occupied(mut entry) =
            self.routes.by_connection.entry(self.connection_id.clone())
        {
            entry.get_mut().retain(|(id, _)| id != &self.attachment_id);
            if entry.get().is_empty() {
                entry.remove();
            }
        }
    }
}

/// The attachment task's end of its input route.
#[derive(Default)]
pub(crate) struct AiInputQueue {
    /// `None` when the attachment accepts no input.
    receiver: Option<mpsc::Receiver<DialogInputEvent>>,
    /// An event taken off the channel to interrupt a reply, not yet handled.
    waiting: Option<DialogInputEvent>,
}

impl AiInputQueue {
    /// Whether an event can still arrive or is already waiting.
    pub(crate) fn is_enabled(&self) -> bool {
        self.receiver.is_some() || self.waiting.is_some()
    }

    /// Whether an event is waiting to be handled.
    pub(crate) fn has_waiting(&self) -> bool {
        self.waiting.is_some() || self.receiver.as_ref().is_some_and(|rx| !rx.is_empty())
    }

    /// Wait until an event is waiting, without handing it out. Pends forever
    /// once no more can arrive. Cancel safe.
    pub(crate) async fn arrived(&mut self) {
        if self.waiting.is_some() {
            return;
        }
        if let Some(receiver) = self.receiver.as_mut() {
            if let Some(event) = receiver.recv().await {
                self.waiting = Some(event);
                return;
            }
            self.receiver = None;
        }
        std::future::pending().await
    }

    /// The next event. Cancel safe.
    pub(crate) async fn next(&mut self) -> DialogInputEvent {
        loop {
            if let Some(event) = self.waiting.take() {
                return event;
            }
            self.arrived().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digit(event: DialogInputEvent) -> char {
        let DialogInputEvent::Dtmf { digit, .. } = event else {
            panic!("expected a DTMF event");
        };
        digit
    }

    #[tokio::test]
    async fn routes_by_connection_and_cleans_up_on_drop() {
        let routes = Arc::new(AiInputRoutes::default());
        let connection = ConnectionId::new();
        let (first, mut first_queue) = routes.register(connection.clone(), AiAttachmentId::new());
        let (second, mut second_queue) = routes.register(connection.clone(), AiAttachmentId::new());

        routes.deliver_dtmf(&ConnectionId::new(), "9", 100);
        assert!(!first_queue.has_waiting());

        // Characters that are not DTMF digits are skipped.
        routes.deliver_dtmf(&connection, "1?a", 100);
        for queue in [&mut first_queue, &mut second_queue] {
            assert_eq!(digit(queue.next().await), '1');
            assert_eq!(digit(queue.next().await), 'A');
            assert!(!queue.has_waiting());
        }

        drop(first);
        routes.deliver_dtmf(&connection, "2", 100);
        assert!(!first_queue.has_waiting());
        assert_eq!(digit(second_queue.next().await), '2');
        drop(second);
        assert!(routes.is_empty());
    }

    #[tokio::test]
    async fn a_full_queue_drops_the_newest_keypress_without_waiting() {
        let routes = Arc::new(AiInputRoutes::default());
        let connection = ConnectionId::new();
        let (_registration, mut queue) = routes.register(connection.clone(), AiAttachmentId::new());
        routes.deliver_dtmf(&connection, &"1".repeat(AI_INPUT_QUEUE_CAPACITY), 100);
        routes.deliver_dtmf(&connection, "2", 100);
        for _ in 0..AI_INPUT_QUEUE_CAPACITY {
            assert_eq!(digit(queue.next().await), '1');
        }
        assert!(!queue.has_waiting());
    }

    #[tokio::test]
    async fn an_event_that_interrupted_a_reply_is_still_handed_out_once() {
        let routes = Arc::new(AiInputRoutes::default());
        let connection = ConnectionId::new();
        let (_registration, mut queue) = routes.register(connection.clone(), AiAttachmentId::new());
        routes.deliver_dtmf(&connection, "57", 100);
        queue.arrived().await;
        queue.arrived().await;
        assert!(queue.has_waiting());
        assert_eq!(digit(queue.next().await), '5');
        assert_eq!(digit(queue.next().await), '7');
        assert!(!queue.has_waiting());
    }
}
