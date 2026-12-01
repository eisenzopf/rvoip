//! RFC 4733 telephone-event packets taken off the broadcast path's media
//! stream, kept in arrival order for the session's receive task.
//!
//! The receive loop decodes a telephone-event packet into
//! `RtpEvent::DtmfEvent` and does not publish it as `RtpEvent::MediaReceived`,
//! so its payload never reaches a media consumer or an audio decoder. Its
//! sequence number still belongs to the SSRC's sequence space (RFC 4733 §2.1,
//! RFC 3550 §5.1): if the session never sees it, the next media packet looks
//! like a gap and every received digit is reported as loss (issue #366). The
//! decoded event cannot carry the sequence number to the session (its fields
//! are public API, and the RFC 4733 §2.5.1.3 retransmit dedup publishes no
//! event at all for two of the three end-of-event packets), so the loop also
//! records each telephone-event packet here.
//!
//! The session's receive task must account those packets in arrival order
//! relative to the media packets it reads from the broadcast, or a telephone
//! event would read as reordered (accounted early) or as lost and then late
//! (accounted late). Each record is stamped with the number of
//! `MediaReceived` events the loop had published before it. A
//! [`TelephoneEventCursor`] counts the `MediaReceived` events its receiver
//! has read, and takes a record only once every media packet published before
//! it has been read and none published after it: exactly arrival order.
//!
//! Executor v2's inline path does not use this: the socket owner hands a
//! telephone-event packet to the session's inline ingress
//! (`InlineRtpIngress::on_telephone_event`), in order, itself.
//!
//! The ledger also holds which payload type is telephone-event on this
//! transport ([`TelephoneEventLedger::is_telephone_event`]): 101 until the
//! signalling layer sets the negotiated one, or none.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// The payload type decoded as telephone-event until the signalling layer
/// sets the negotiated one: the conventional dynamic payload type for RFC
/// 4733 events, and the one this transport always used.
pub(crate) const DEFAULT_TELEPHONE_EVENT_PAYLOAD_TYPE: u8 = 101;

/// [`TelephoneEventLedger::payload_type`] when no payload type is
/// telephone-event (outside the 7-bit RTP payload type range).
const NO_TELEPHONE_EVENT: u8 = u8::MAX;

/// Records held for a receive task that has fallen behind. More than a
/// default broadcast channel holds; past it the oldest record is dropped
/// (its sequence number then reads as lost, as a media packet that lagged
/// out of the broadcast does).
const MAX_PENDING_TELEPHONE_EVENTS: usize = 1024;

/// One telephone-event packet, as the session's accounting needs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TelephoneEventPacket {
    pub(crate) ssrc: u32,
    pub(crate) sequence_number: u16,
    /// The bytes v1 accounts for a packet: a 12-byte minimal header plus
    /// payload and padding.
    pub(crate) wire_size: usize,
    pub(crate) source: SocketAddr,
    pub(crate) arrival: Instant,
}

#[derive(Debug)]
struct Pending {
    /// `MediaReceived` events published before this packet arrived.
    after_media: u64,
    packet: TelephoneEventPacket,
}

/// Per transport: written by its RTP receive loop, read by the session's
/// receive task through a [`TelephoneEventCursor`].
#[derive(Debug)]
pub(crate) struct TelephoneEventLedger {
    /// The RTP payload type decoded as telephone-event on this transport, or
    /// [`NO_TELEPHONE_EVENT`]. Read once per received RTP packet.
    payload_type: AtomicU8,
    /// A cursor exists; until then nothing is recorded.
    enabled: AtomicBool,
    /// `MediaReceived` events the receive loop has published. Written only
    /// by the loop (one task), so its own relaxed loads are exact.
    media_published: AtomicU64,
    /// Records not yet taken, so the reader skips the lock while there are
    /// none.
    pending_len: AtomicUsize,
    pending: parking_lot::Mutex<VecDeque<Pending>>,
}

impl Default for TelephoneEventLedger {
    fn default() -> Self {
        Self {
            payload_type: AtomicU8::new(DEFAULT_TELEPHONE_EVENT_PAYLOAD_TYPE),
            enabled: AtomicBool::new(false),
            media_published: AtomicU64::new(0),
            pending_len: AtomicUsize::new(0),
            pending: parking_lot::Mutex::new(VecDeque::new()),
        }
    }
}

impl TelephoneEventLedger {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The payload type decoded as telephone-event, if any.
    pub(crate) fn payload_type(&self) -> Option<u8> {
        let payload_type = self.payload_type.load(Ordering::Relaxed);
        (payload_type != NO_TELEPHONE_EVENT).then_some(payload_type)
    }

    /// Decode telephone-event on `payload_type` from now on, or on no
    /// payload type with `None`. A value outside the 7-bit RTP payload type
    /// range matches no packet, like `None`.
    pub(crate) fn set_payload_type(&self, payload_type: Option<u8>) {
        let stored = payload_type
            .filter(|payload_type| *payload_type < 128)
            .unwrap_or(NO_TELEPHONE_EVENT);
        self.payload_type.store(stored, Ordering::Relaxed);
    }

    /// Whether an RTP packet is an RFC 4733 telephone event: it carries the
    /// payload type this transport decodes as telephone-event, with at least
    /// the four-octet event block. A shorter body, or any other payload type
    /// (101 included, when it is not the telephone-event one), is not an
    /// event and stays media, like any payload type that was not negotiated.
    #[inline]
    pub(crate) fn is_telephone_event(&self, payload_type: u8, payload_len: usize) -> bool {
        let configured = self.payload_type.load(Ordering::Relaxed);
        configured != NO_TELEPHONE_EVENT && payload_type == configured && payload_len >= 4
    }

    /// The receive loop published one `MediaReceived` event. Called after
    /// the send, so a lagged reader's resynchronization never runs ahead
    /// (see [`TelephoneEventCursor::lagged`]).
    #[inline]
    pub(crate) fn media_published(&self) {
        self.media_published.fetch_add(1, Ordering::Relaxed);
    }

    /// The receive loop took one telephone-event packet off the media
    /// stream. Recorded before its `DtmfEvent` is published, so a reader
    /// that handles the event finds the record.
    pub(crate) fn record(&self, packet: TelephoneEventPacket) {
        if !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        let after_media = self.media_published.load(Ordering::Relaxed);
        let mut pending = self.pending.lock();
        if pending.len() >= MAX_PENDING_TELEPHONE_EVENTS {
            pending.pop_front();
        }
        pending.push_back(Pending {
            after_media,
            packet,
        });
        self.pending_len.store(pending.len(), Ordering::Release);
    }

    /// The reader for a receive task that subscribed to the transport
    /// broadcast just before: media published from here on is what it
    /// reads.
    pub(crate) fn cursor(self: &Arc<Self>) -> TelephoneEventCursor {
        self.enabled.store(true, Ordering::Relaxed);
        TelephoneEventCursor {
            media_read: self.media_published.load(Ordering::Acquire),
            ledger: Arc::clone(self),
            ready: Vec::new(),
        }
    }
}

/// A receive task's position in its transport's [`TelephoneEventLedger`].
#[derive(Debug)]
pub(crate) struct TelephoneEventCursor {
    ledger: Arc<TelephoneEventLedger>,
    /// `MediaReceived` events this reader has read (or lost to a lag).
    media_read: u64,
    /// Reused for the records one call takes.
    ready: Vec<TelephoneEventPacket>,
}

impl TelephoneEventCursor {
    /// The telephone-event packets that arrived before the next
    /// `MediaReceived` this reader has not read yet, oldest first. Account
    /// them before that media packet; call at any event.
    pub(crate) fn take_ready(&mut self) -> &[TelephoneEventPacket] {
        self.ready.clear();
        if self.ledger.pending_len.load(Ordering::Acquire) == 0 {
            return &self.ready;
        }
        let mut pending = self.ledger.pending.lock();
        while pending
            .front()
            .is_some_and(|front| front.after_media <= self.media_read)
        {
            if let Some(front) = pending.pop_front() {
                self.ready.push(front.packet);
            }
        }
        self.ledger
            .pending_len
            .store(pending.len(), Ordering::Release);
        &self.ready
    }

    /// This reader read one `MediaReceived` event (after
    /// [`Self::take_ready`]).
    pub(crate) fn media_read(&mut self) {
        self.media_read += 1;
    }

    /// The broadcast dropped events this reader had not read; `queued` is
    /// what its receiver still holds. Every media event published and not
    /// still queued was read or dropped, so the count moves up to that floor
    /// (a floor: `queued` also counts other events).
    pub(crate) fn lagged(&mut self, queued: usize) {
        let floor = self
            .ledger
            .media_published
            .load(Ordering::Acquire)
            .saturating_sub(queued as u64);
        self.media_read = self.media_read.max(floor);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(sequence_number: u16) -> TelephoneEventPacket {
        TelephoneEventPacket {
            ssrc: 0x1234,
            sequence_number,
            wire_size: 16,
            source: "192.0.2.1:4000".parse().unwrap(),
            arrival: Instant::now(),
        }
    }

    fn sequences(ready: &[TelephoneEventPacket]) -> Vec<u16> {
        ready.iter().map(|packet| packet.sequence_number).collect()
    }

    /// Telephone-event is payload type 101 until set; it then follows the
    /// negotiated payload type, or matches nothing.
    #[test]
    fn telephone_event_payload_type_follows_the_setting() {
        let ledger = TelephoneEventLedger::new();
        assert_eq!(ledger.payload_type(), Some(101));
        assert!(ledger.is_telephone_event(101, 4));
        assert!(!ledger.is_telephone_event(101, 3));
        assert!(!ledger.is_telephone_event(96, 4));

        ledger.set_payload_type(Some(96));
        assert_eq!(ledger.payload_type(), Some(96));
        assert!(ledger.is_telephone_event(96, 4));
        assert!(!ledger.is_telephone_event(101, 4));

        ledger.set_payload_type(None);
        assert_eq!(ledger.payload_type(), None);
        assert!((0..=u8::MAX).all(|pt| !ledger.is_telephone_event(pt, 4)));

        ledger.set_payload_type(Some(200));
        assert_eq!(ledger.payload_type(), None);
        assert!((0..=u8::MAX).all(|pt| !ledger.is_telephone_event(pt, 4)));
    }

    /// Nothing is recorded, so nothing accumulates, while no session reads.
    #[test]
    fn records_nothing_without_a_cursor() {
        let ledger = Arc::new(TelephoneEventLedger::new());
        ledger.record(packet(1));
        ledger.media_published();
        let mut cursor = ledger.cursor();
        assert!(cursor.take_ready().is_empty());
        assert_eq!(ledger.pending.lock().len(), 0);
    }

    /// Wire order: audio 10, DTMF 11 and 12, audio 13, DTMF 14. The reader
    /// is handed each telephone event exactly between the media packets it
    /// arrived between, however far behind the loop it reads.
    #[test]
    fn hands_telephone_events_over_in_arrival_order() {
        let ledger = Arc::new(TelephoneEventLedger::new());
        let mut cursor = ledger.cursor();
        // The loop runs ahead of the reader: everything is on the wire
        // before the reader reads anything.
        ledger.media_published(); // audio 10
        ledger.record(packet(11));
        ledger.record(packet(12));
        ledger.media_published(); // audio 13
        ledger.record(packet(14));

        // Reading audio 10: nothing arrived before it.
        assert!(cursor.take_ready().is_empty());
        cursor.media_read();
        // A DtmfEvent for 11 read now: 11 and 12 arrived before audio 13.
        assert_eq!(sequences(cursor.take_ready()), [11, 12]);
        // Reading audio 13.
        assert!(cursor.take_ready().is_empty());
        cursor.media_read();
        assert_eq!(sequences(cursor.take_ready()), [14]);
        assert!(cursor.take_ready().is_empty());
    }

    /// A telephone event that overtook a media packet on the wire is handed
    /// over before it, so the stream sees the reordering the wire had.
    #[test]
    fn a_telephone_event_that_arrived_first_is_handed_over_first() {
        let ledger = Arc::new(TelephoneEventLedger::new());
        let mut cursor = ledger.cursor();
        ledger.media_published(); // audio 20
        ledger.record(packet(22)); // arrived before audio 21
        ledger.media_published(); // audio 21

        assert!(cursor.take_ready().is_empty());
        cursor.media_read(); // audio 20
        assert_eq!(sequences(cursor.take_ready()), [22]);
        cursor.media_read(); // audio 21
    }

    /// Media published before the cursor existed is not the reader's to
    /// count.
    #[test]
    fn a_cursor_starts_at_the_media_already_published() {
        let ledger = Arc::new(TelephoneEventLedger::new());
        ledger.media_published();
        ledger.media_published();
        let mut cursor = ledger.cursor();
        ledger.record(packet(5));
        assert_eq!(sequences(cursor.take_ready()), [5]);
    }

    /// After a lag the reader resumes no later than the media it can still
    /// read: records older than the queued media are released.
    #[test]
    fn a_lag_moves_the_reader_to_the_media_still_queued() {
        let ledger = Arc::new(TelephoneEventLedger::new());
        let mut cursor = ledger.cursor();
        for _ in 0..5 {
            ledger.media_published();
        }
        ledger.record(packet(40));
        ledger.media_published();
        // Without the lag, 40 waits for five media reads.
        assert!(cursor.take_ready().is_empty());
        // The receiver dropped the first five events and still holds one.
        cursor.lagged(1);
        assert_eq!(sequences(cursor.take_ready()), [40]);
        // The floor never moves the reader back.
        cursor.lagged(6);
        cursor.media_read();
        assert!(cursor.take_ready().is_empty());
    }

    #[test]
    fn a_reader_far_behind_keeps_the_newest_records() {
        let ledger = Arc::new(TelephoneEventLedger::new());
        let mut cursor = ledger.cursor();
        let total = MAX_PENDING_TELEPHONE_EVENTS as u16 + 3;
        for sequence in 0..total {
            ledger.record(packet(sequence));
        }
        let ready = sequences(cursor.take_ready());
        assert_eq!(ready.len(), MAX_PENDING_TELEPHONE_EVENTS);
        assert_eq!(ready.first(), Some(&3));
        assert_eq!(ready.last(), Some(&(total - 1)));
    }
}
