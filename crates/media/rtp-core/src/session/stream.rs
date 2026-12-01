use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, warn};

use crate::packet::{rtcp::RtcpReportBlock, RtpPacket};
use crate::stats::{JitterEstimator, PacketLossResult, PacketLossTracker};
#[cfg(test)]
use crate::RtpTimestamp;
use crate::{RtpSequenceNumber, RtpSsrc};

/// Represents an RTP stream with sequence tracking and statistics
pub struct RtpStream {
    /// SSRC of the stream
    pub ssrc: RtpSsrc,

    /// Latest sequence number received
    latest_seq: RtpSequenceNumber,

    /// Highest sequence number received
    highest_seq: u32,

    /// Base sequence number (first received)
    base_seq: RtpSequenceNumber,

    /// Whether the stream has been initialized
    initialized: bool,

    /// Last time a packet was received
    last_packet_time: Instant,

    /// Number of packets received
    packets_received: u64,

    /// Number of bytes received
    bytes_received: u64,

    /// Number of packets lost (based on sequence gaps)
    packets_lost: u64,

    /// Number of duplicate packets
    duplicates: u64,

    /// Number of packets received behind the highest sequence number.
    reordered: u64,

    /// Interarrival jitter estimate (RFC 3550)
    jitter: f64,

    /// Sequence-aware RFC 3550 jitter estimator.
    jitter_estimator: JitterEstimator,

    /// RTP clock rate used to encode RTCP jitter in timestamp units.
    clock_rate: u32,

    /// Extended sequence and received-window tracker.
    loss_tracker: PacketLossTracker,

    /// Jitter buffer for reordering packets (optional)
    jitter_buffer: Option<Arc<Mutex<VecDeque<RtpPacket>>>>,

    /// Maximum jitter buffer size in packets
    max_jitter_size: usize,

    /// Maximum packet age in the jitter buffer
    max_packet_age: Duration,

    /// Sequence cycle count (for wraparound handling)
    seq_cycles: u16,

    /// RTCP SR timestamp (middle 32 bits of NTP timestamp)
    last_sr_timestamp: Option<u32>,

    /// Time when the last SR was received
    last_sr_time: Option<Instant>,

    #[cfg(feature = "memory-diagnostics")]
    _memory_guard: rvoip_infra_common::memory_diagnostics::ObjectGuard,
}

impl RtpStream {
    /// Create a new RTP stream
    pub fn new(ssrc: RtpSsrc, clock_rate: u32) -> Self {
        Self {
            ssrc,
            latest_seq: 0,
            highest_seq: 0,
            base_seq: 0,
            initialized: false,
            last_packet_time: Instant::now(),
            packets_received: 0,
            bytes_received: 0,
            packets_lost: 0,
            duplicates: 0,
            reordered: 0,
            jitter: 0.0,
            jitter_estimator: JitterEstimator::new(clock_rate),
            clock_rate,
            loss_tracker: PacketLossTracker::new(),
            jitter_buffer: None,
            max_jitter_size: 50,                        // Default size
            max_packet_age: Duration::from_millis(200), // Default 200ms
            seq_cycles: 0,
            last_sr_timestamp: None,
            last_sr_time: None,
            #[cfg(feature = "memory-diagnostics")]
            _memory_guard: rvoip_infra_common::memory_diagnostics::ObjectGuard::new(
                "rtp_core.rtp_stream",
                std::mem::size_of::<Self>(),
            ),
        }
    }

    /// Create a new RTP stream with jitter buffer
    pub fn with_jitter_buffer(
        ssrc: RtpSsrc,
        clock_rate: u32,
        buffer_size: usize,
        max_age_ms: u64,
    ) -> Self {
        let mut stream = Self::new(ssrc, clock_rate);
        stream.enable_jitter_buffer(buffer_size, max_age_ms);
        stream
    }

    /// Enable jitter buffer for this stream
    pub fn enable_jitter_buffer(&mut self, size: usize, max_age_ms: u64) {
        self.jitter_buffer = Some(Arc::new(Mutex::new(VecDeque::with_capacity(size))));
        self.max_jitter_size = size;
        self.max_packet_age = Duration::from_millis(max_age_ms);
    }

    /// Disable jitter buffer
    pub fn disable_jitter_buffer(&mut self) {
        self.jitter_buffer = None;
    }

    /// Process a received RTP packet
    /// Returns the packet if it should be processed immediately,
    /// or None if it was placed in the jitter buffer
    pub fn process_packet(&mut self, packet: RtpPacket) -> Option<RtpPacket> {
        self.process_packet_at(packet, Instant::now())
    }

    fn process_packet_at(&mut self, packet: RtpPacket, now: Instant) -> Option<RtpPacket> {
        let is_first_packet = self.account_packet_at(
            packet.header.sequence_number,
            packet.header.timestamp,
            packet.size(),
            now,
        );

        // Preserve the existing first-packet behavior even when a jitter
        // buffer is enabled.
        if is_first_packet {
            return Some(packet);
        }

        // If using jitter buffer, add to buffer and return ordered packets
        if let Some(buffer) = &self.jitter_buffer {
            self.add_to_jitter_buffer(packet, buffer.clone());
            self.get_next_from_jitter_buffer(buffer.clone())
        } else {
            // No jitter buffer, return packet immediately
            Some(packet)
        }
    }

    /// Sequence, loss, duplicate, reorder and jitter accounting for one
    /// received packet, without taking the packet. Returns whether this was
    /// the stream's first packet. [`Self::process_packet`] is exactly this
    /// followed by the (optional) legacy jitter buffer; the executor v2
    /// inline path calls it directly because session streams never enable
    /// that buffer (see [`Self::has_jitter_buffer`]).
    pub(crate) fn account_packet_at(
        &mut self,
        seq: RtpSequenceNumber,
        timestamp: u32,
        wire_size: usize,
        now: Instant,
    ) -> bool {
        self.account_at(seq, Some(timestamp), wire_size, now)
    }

    /// Accounting for one received RFC 4733 telephone-event packet. Returns
    /// whether this was the stream's first packet.
    ///
    /// Telephone events share the SSRC's sequence space with its audio (RFC
    /// 4733 §2.1, RFC 3550 §5.1), so the packet counts as received and its
    /// sequence number takes part in loss, duplicate and reorder accounting
    /// exactly like a media packet's. It is not a jitter sample: every packet
    /// of an event carries the event's start timestamp (RFC 4733 §2.5.1.1),
    /// so its transit time would grow by one packet interval per packet and
    /// read as jitter (RFC 3550 §6.4.1 assumes the timestamp advances with
    /// the sampling clock).
    pub(crate) fn account_telephone_event_at(
        &mut self,
        seq: RtpSequenceNumber,
        wire_size: usize,
        now: Instant,
    ) -> bool {
        self.account_at(seq, None, wire_size, now)
    }

    /// [`Self::account_packet_at`]; `media_timestamp` is `None` for a packet
    /// that is not a jitter sample.
    fn account_at(
        &mut self,
        seq: RtpSequenceNumber,
        media_timestamp: Option<u32>,
        wire_size: usize,
        now: Instant,
    ) -> bool {
        self.last_packet_time = now;

        // Update basic stats
        self.packets_received += 1;
        self.bytes_received += wire_size as u64;

        let loss_result = self.loss_tracker.process(seq);
        let is_first_packet = matches!(loss_result, PacketLossResult::FirstPacket { .. });
        match loss_result {
            PacketLossResult::FirstPacket { seq } => self.init_sequence(seq),
            PacketLossResult::Sequential { seq } => {
                self.latest_seq = seq;
                self.highest_seq = self.loss_tracker.highest_extended_sequence();
            }
            PacketLossResult::Gap {
                seq,
                expected,
                lost,
            } => {
                debug!(
                    "Detected sequence gap: expected={}, got={}, lost={}",
                    expected, seq, lost
                );
                self.latest_seq = seq;
                self.highest_seq = self.loss_tracker.highest_extended_sequence();
            }
            PacketLossResult::Duplicate { .. }
            | PacketLossResult::Reordered { .. }
            | PacketLossResult::Unknown => {}
        }

        let loss_stats = self.loss_tracker.get_stats();
        self.highest_seq = self.loss_tracker.highest_extended_sequence();
        self.seq_cycles = (self.highest_seq >> 16) as u16;
        self.packets_lost = loss_stats.packets_lost;
        self.duplicates = loss_stats.duplicates;
        self.reordered = loss_stats.reordered;
        if let Some(timestamp) = media_timestamp {
            self.jitter = self
                .jitter_estimator
                .update_with_sequence(seq, timestamp, now);
        }
        self.initialized = true;
        is_first_packet
    }

    /// Hot call state: stop maintaining the loss tracker's write-only
    /// history (a heap line and a shift per packet); every statistic is
    /// unchanged.
    pub(crate) fn disable_loss_history(&mut self) {
        self.loss_tracker.disable_history();
    }

    /// Whether the legacy per-stream jitter buffer is enabled. Session-owned
    /// streams are always unbuffered.
    pub(crate) fn has_jitter_buffer(&self) -> bool {
        self.jitter_buffer.is_some()
    }

    /// Initialize sequence tracking
    fn init_sequence(&mut self, seq: RtpSequenceNumber) {
        self.base_seq = seq;
        self.latest_seq = seq;
        self.highest_seq = seq as u32;
        debug!("Initialized RTP stream with seq={}", seq);
    }

    /// Add a packet to the jitter buffer
    fn add_to_jitter_buffer(&self, packet: RtpPacket, buffer: Arc<Mutex<VecDeque<RtpPacket>>>) {
        if let Ok(mut buffer_lock) = buffer.lock() {
            if buffer_lock.len() >= self.max_jitter_size {
                // Buffer is full, remove oldest packet
                buffer_lock.pop_front();
                warn!("Jitter buffer full, dropping oldest packet");
            }

            // Find the correct position to insert this packet (sorted by sequence number)
            let seq = packet.header.sequence_number;
            let pos = buffer_lock.iter().position(|p| {
                let p_seq = p.header.sequence_number;
                is_sequence_newer(seq, p_seq)
            });

            if let Some(pos) = pos {
                buffer_lock.insert(pos, packet);
            } else {
                // Add to end
                buffer_lock.push_back(packet);
            }
        }
    }

    /// Get the next packet from the jitter buffer if it's ready to be processed
    fn get_next_from_jitter_buffer(
        &self,
        buffer: Arc<Mutex<VecDeque<RtpPacket>>>,
    ) -> Option<RtpPacket> {
        if let Ok(mut buffer_lock) = buffer.lock() {
            if buffer_lock.is_empty() {
                return None;
            }

            // Check if the oldest packet is old enough to be released
            let first_packet = buffer_lock.front()?;
            let expected_seq = (self.latest_seq as u32 + 1) & 0xFFFF;

            // Release packet if it's the next expected one, or if it's old
            if first_packet.header.sequence_number == expected_seq as u16 {
                return buffer_lock.pop_front();
            }

            // If buffer has enough packets or packet is too old, release it
            if buffer_lock.len() > self.max_jitter_size / 2 {
                return buffer_lock.pop_front();
            }
        }

        None
    }

    /// Get the current jitter estimate in milliseconds
    pub fn get_jitter_ms(&self) -> f64 {
        self.jitter * 1000.0
    }

    /// Get statistics for this stream
    pub fn get_stats(&self) -> RtpStreamStats {
        RtpStreamStats {
            ssrc: self.ssrc,
            packets_received: self.packets_received,
            bytes_received: self.bytes_received,
            packets_lost: self.packets_lost,
            duplicates: self.duplicates,
            packets_out_of_order: self.reordered,
            last_packet_time: Some(self.last_packet_time),
            jitter: self.jitter_timestamp_units(),
            first_seq: self.base_seq as u32,
            highest_seq: self.highest_seq,
            received: self.packets_received as u32,
        }
    }

    /// Ensure the stream is initialized with the given sequence number
    /// This is useful when packets might be held in the jitter buffer
    /// or discarded, but we still want to track the stream.
    pub fn ensure_initialized(&mut self, seq: u16) {
        if !self.initialized {
            self.init_sequence(seq as RtpSequenceNumber);

            // Make sure all required state is properly initialized
            self.packets_received = 0;
            self.highest_seq = seq as u32;
            self.latest_seq = seq as RtpSequenceNumber;
            self.packets_lost = 0;
            self.duplicates = 0;
            self.reordered = 0;
            self.jitter = 0.0;
            self.loss_tracker.reset();
            self.jitter_estimator.reset();

            self.initialized = true;
            debug!("Initialized RTP stream with seq={}", seq);
        }
    }

    /// Update the last SR information
    pub fn update_last_sr_info(&mut self, sr_timestamp: u32, time: Instant) {
        self.last_sr_timestamp = Some(sr_timestamp);
        self.last_sr_time = Some(time);
    }

    /// Get the last SR information
    pub fn get_last_sr_info(&self) -> (Option<u32>, Option<Instant>) {
        (self.last_sr_timestamp, self.last_sr_time)
    }

    /// Calculate the delay since last SR in 1/65536 seconds units
    pub fn calculate_delay_since_last_sr(&self) -> u32 {
        if let (Some(_timestamp), Some(time)) = (self.last_sr_timestamp, self.last_sr_time) {
            // Calculate delay in seconds, then convert to 1/65536 seconds
            let delay_secs = Instant::now().duration_since(time).as_secs_f64();
            (delay_secs * 65536.0) as u32
        } else {
            0
        }
    }

    /// Build and snapshot this source's RFC 3550 reception report block.
    pub(crate) fn take_report_block(&mut self) -> RtcpReportBlock {
        let (last_sr, delay_since_last_sr) = match self.last_sr_timestamp {
            Some(timestamp) => (timestamp, self.calculate_delay_since_last_sr()),
            None => (0, 0),
        };

        RtcpReportBlock {
            ssrc: self.ssrc,
            fraction_lost: self.loss_tracker.take_interval_fraction_lost(),
            cumulative_lost: self.loss_tracker.get_cumulative_lost(),
            highest_seq: self.loss_tracker.highest_extended_sequence(),
            jitter: self.jitter_timestamp_units(),
            last_sr,
            delay_since_last_sr,
        }
    }

    fn jitter_timestamp_units(&self) -> u32 {
        let units = self.jitter * f64::from(self.clock_rate);
        if !units.is_finite() || units <= 0.0 {
            0
        } else if units >= f64::from(u32::MAX) {
            u32::MAX
        } else {
            units.round() as u32
        }
    }
}

/// Determines if sequence a is newer than sequence b, accounting for wraparound
fn is_sequence_newer(a: RtpSequenceNumber, b: RtpSequenceNumber) -> bool {
    let half_range = 0x8000;
    // If the difference is larger than half the range, it's due to wraparound
    if b < a {
        (a - b) <= half_range
    } else {
        (b - a) > half_range
    }
}

/// Stats for an RTP stream
#[derive(Debug, Clone, Default)]
pub struct RtpStreamStats {
    /// SSRC of the stream
    pub ssrc: RtpSsrc,

    /// Number of packets received
    pub packets_received: u64,

    /// Number of bytes received
    pub bytes_received: u64,

    /// Number of packets lost (based on sequence gaps)
    pub packets_lost: u64,

    /// Number of duplicate packets
    pub duplicates: u64,

    /// Number of packets received behind the highest sequence number.
    pub packets_out_of_order: u64,

    /// Last time a packet was received
    pub last_packet_time: Option<Instant>,

    /// Interarrival jitter (RFC 3550)
    pub jitter: u32,

    /// First sequence number received
    pub first_seq: u32,

    /// Highest sequence number received
    pub highest_seq: u32,

    /// Number of packets actually received (may differ from packets_received due to jitter buffer)
    pub received: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::RtpHeader;
    use bytes::Bytes;

    fn create_test_packet(seq: RtpSequenceNumber, ts: RtpTimestamp) -> RtpPacket {
        let header = RtpHeader::new(96, seq, ts, 0x12345678);
        let payload = Bytes::from_static(b"test");
        RtpPacket::new(header, payload)
    }

    #[test]
    fn test_sequence_tracking() {
        let mut stream = RtpStream::new(0x12345678, 8000);

        // Process first packet
        stream.process_packet(create_test_packet(1000, 80000));
        assert_eq!(stream.base_seq, 1000);
        assert_eq!(stream.highest_seq, 1000);
        assert_eq!(stream.packets_received, 1);
        assert_eq!(stream.packets_lost, 0);

        // Process next packet in sequence
        stream.process_packet(create_test_packet(1001, 80160));
        assert_eq!(stream.highest_seq, 1001);
        assert_eq!(stream.packets_received, 2);
        assert_eq!(stream.packets_lost, 0);

        // Process packet with gap
        stream.process_packet(create_test_packet(1005, 80800));
        assert_eq!(stream.highest_seq, 1005);
        assert_eq!(stream.packets_received, 3);
        assert_eq!(stream.packets_lost, 3); // Missing 1002, 1003, 1004

        // Process duplicate
        stream.process_packet(create_test_packet(1005, 80800));
        assert_eq!(stream.highest_seq, 1005);
        assert_eq!(stream.packets_received, 4);
        assert_eq!(stream.duplicates, 1);

        // Process out-of-order packet
        stream.process_packet(create_test_packet(1003, 80480));
        assert_eq!(stream.highest_seq, 1005); // Highest shouldn't change
        assert_eq!(stream.packets_received, 5);
        assert_eq!(stream.packets_lost, 2); // Late packet fills one gap
    }

    #[test]
    fn test_sequence_wraparound() {
        let mut stream = RtpStream::new(0x12345678, 8000);

        // Start with high sequence number
        stream.process_packet(create_test_packet(65530, 80000));
        assert_eq!(stream.base_seq, 65530);
        assert_eq!(stream.highest_seq, 65530);
        assert_eq!(stream.seq_cycles, 0);

        // Process packets up to wraparound
        stream.process_packet(create_test_packet(65531, 80160));
        stream.process_packet(create_test_packet(65532, 80320));
        stream.process_packet(create_test_packet(65533, 80480));
        stream.process_packet(create_test_packet(65534, 80640));
        stream.process_packet(create_test_packet(65535, 80800));
        assert_eq!(stream.highest_seq, 65535);
        assert_eq!(stream.seq_cycles, 0);

        // Process packet after wraparound
        stream.process_packet(create_test_packet(0, 80960));
        assert_eq!(stream.highest_seq, 65536); // 1 cycle + sequence 0
        assert_eq!(stream.seq_cycles, 1);

        // Process a few more packets
        stream.process_packet(create_test_packet(1, 81120));
        stream.process_packet(create_test_packet(2, 81280));
        assert_eq!(stream.highest_seq, 65538); // 1 cycle + sequence 2
        assert_eq!(stream.seq_cycles, 1);
    }

    #[test]
    fn test_reordered_packet_from_before_wrap_fills_gap() {
        let mut stream = RtpStream::new(0x12345678, 8000);

        stream.process_packet(create_test_packet(65534, 0));
        stream.process_packet(create_test_packet(0, 320));
        assert_eq!(stream.highest_seq, 0x1_0000);
        assert_eq!(stream.packets_lost, 1);

        stream.process_packet(create_test_packet(65535, 160));
        assert_eq!(stream.highest_seq, 0x1_0000);
        assert_eq!(stream.packets_lost, 0);
    }

    #[test]
    fn report_blocks_use_interval_loss_and_timestamp_unit_jitter() {
        let mut stream = RtpStream::new(0x12345678, 8000);
        let start = Instant::now();

        stream.process_packet_at(create_test_packet(10, 0), start);
        // RTP advances by 20 ms while arrival advances by 40 ms. The first
        // RFC 3550 jitter sample is 20 ms / 16 = 1.25 ms = 10 ticks at 8 kHz.
        stream.process_packet_at(
            create_test_packet(12, 160),
            start + Duration::from_millis(40),
        );

        let first = stream.take_report_block();
        assert_eq!(first.fraction_lost, 85);
        assert_eq!(first.cumulative_lost, 1);
        assert_eq!(first.jitter, 10);

        for (offset, sequence) in (13..=20).enumerate() {
            stream.process_packet_at(
                create_test_packet(sequence, 320 + offset as u32 * 160),
                start + Duration::from_millis(60 + offset as u64 * 20),
            );
        }

        let second = stream.take_report_block();
        assert_eq!(second.fraction_lost, 0);
        assert_eq!(second.cumulative_lost, 1);
    }

    /// One received datagram of a test stream: audio carries an advancing
    /// media timestamp, a telephone event only its sequence number.
    #[derive(Clone, Copy)]
    enum Rx {
        Audio(RtpSequenceNumber),
        Dtmf(RtpSequenceNumber),
    }

    /// Feed `datagrams` 20 ms apart, as their wire sizes (12-byte header
    /// plus 160 bytes of PCMU, or 4 bytes of RFC 4733 event).
    fn feed(stream: &mut RtpStream, start: Instant, datagrams: &[Rx]) {
        for (index, datagram) in datagrams.iter().enumerate() {
            let now = start + Duration::from_millis(index as u64 * 20);
            match *datagram {
                Rx::Audio(seq) => {
                    stream.account_packet_at(seq, u32::from(seq) * 160, 12 + 160, now);
                }
                Rx::Dtmf(seq) => {
                    stream.account_telephone_event_at(seq, 12 + 4, now);
                }
            }
        }
    }

    /// Issue #366: telephone events interleaved with audio in one sequence
    /// space are received packets, not gaps.
    #[test]
    fn interleaved_telephone_events_are_received_not_lost() {
        let mut stream = RtpStream::new(0x12345678, 8000);
        feed(
            &mut stream,
            Instant::now(),
            &[
                Rx::Audio(100),
                Rx::Dtmf(101),
                Rx::Dtmf(102),
                Rx::Dtmf(103),
                Rx::Audio(104),
                Rx::Audio(105),
                Rx::Dtmf(106),
                Rx::Audio(107),
            ],
        );
        let stats = stream.get_stats();
        assert_eq!(stats.packets_lost, 0);
        assert_eq!(stats.packets_received, 8, "DTMF packets count as received");
        assert_eq!(stats.bytes_received, 4 * (12 + 160) + 4 * (12 + 4));
        assert_eq!(stats.duplicates, 0);
        assert_eq!(stats.packets_out_of_order, 0);
        assert_eq!(stats.highest_seq, 107);
        assert_eq!(stream.take_report_block().cumulative_lost, 0);
    }

    /// Real loss is counted in the shared sequence space whichever packet
    /// type went missing (RFC 3550 §6.4.1: expected minus received).
    #[test]
    fn lost_audio_and_lost_telephone_events_both_count() {
        let mut stream = RtpStream::new(0x12345678, 8000);
        // 202 (DTMF) and 204 (audio) never arrive.
        feed(
            &mut stream,
            Instant::now(),
            &[
                Rx::Audio(200),
                Rx::Dtmf(201),
                Rx::Dtmf(203),
                Rx::Audio(205),
                Rx::Audio(206),
            ],
        );
        let stats = stream.get_stats();
        assert_eq!(stats.packets_lost, 2);
        assert_eq!(stats.packets_received, 5);
        assert_eq!(stream.take_report_block().cumulative_lost, 2);
    }

    /// A reordered telephone event fills its gap and counts as out of order;
    /// a repeated one is a duplicate, as for audio.
    #[test]
    fn reordered_and_duplicate_telephone_events_are_tracked() {
        let mut stream = RtpStream::new(0x12345678, 8000);
        feed(
            &mut stream,
            Instant::now(),
            &[
                Rx::Audio(300),
                Rx::Dtmf(302),
                Rx::Dtmf(301),
                Rx::Dtmf(302),
                Rx::Audio(303),
                Rx::Audio(303),
            ],
        );
        let stats = stream.get_stats();
        assert_eq!(stats.packets_lost, 0, "the late 301 fills its gap");
        assert_eq!(stats.packets_out_of_order, 1);
        assert_eq!(stats.duplicates, 2);
        assert_eq!(stats.packets_received, 6);
    }

    /// Telephone events are not jitter samples: their repeated event
    /// timestamp would read as jitter. Interleaving them leaves the estimate
    /// exactly where the audio alone puts it.
    #[test]
    fn telephone_events_do_not_feed_jitter() {
        let start = Instant::now();
        let mut with_events = RtpStream::new(0x12345678, 8000);
        feed(
            &mut with_events,
            start,
            &[
                Rx::Audio(400),
                Rx::Dtmf(401),
                Rx::Dtmf(402),
                Rx::Dtmf(403),
                Rx::Audio(404),
                Rx::Audio(405),
            ],
        );
        let mut audio_only = RtpStream::new(0x12345678, 8000);
        for (index, seq) in [(0_u64, 400_u16), (4, 404), (5, 405)] {
            audio_only.account_packet_at(
                seq,
                u32::from(seq) * 160,
                12 + 160,
                start + Duration::from_millis(index * 20),
            );
        }
        assert_eq!(with_events.get_jitter_ms(), audio_only.get_jitter_ms());
        assert_eq!(with_events.get_jitter_ms(), 0.0);
    }

    #[test]
    fn test_is_sequence_newer() {
        // Normal cases
        assert!(is_sequence_newer(101, 100));
        assert!(!is_sequence_newer(100, 101));

        // Equal case
        assert!(!is_sequence_newer(100, 100));

        // Wraparound cases
        assert!(is_sequence_newer(0, 65535));
        assert!(!is_sequence_newer(65535, 0));

        // Edge cases around wraparound
        assert!(is_sequence_newer(1, 65000));
        assert!(!is_sequence_newer(65000, 1));

        // Edge cases within half range
        assert!(is_sequence_newer(32768, 0));
        assert!(!is_sequence_newer(0, 32768));
    }
}
