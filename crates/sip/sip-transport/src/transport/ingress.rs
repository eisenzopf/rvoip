use rvoip_sip_core::framing::SipFramingError;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::time::Instant;

/// Default time to finish a TCP or TLS SIP frame after its first bytes arrive.
pub const DEFAULT_PENDING_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Fixed receive failure classes. These contain no peer or message data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
#[repr(usize)]
pub enum IngressFailureReason {
    DatagramTooLarge,
    FrameTooLarge,
    Framing,
    IncompleteFrame,
    Parse,
    /// A partial TCP or TLS SIP frame exceeded its socket read deadline.
    PendingReadTimeout,
    ConnectionLimit,
    HandshakeTimeout,
    HandshakeFailed,
    /// An established connection reached its idle or absolute lifetime.
    ConnectionExpired,
}

const FAILURE_REASONS: usize = IngressFailureReason::ConnectionExpired as usize + 1;

impl IngressFailureReason {
    pub(crate) fn from_framing(error: SipFramingError) -> Self {
        use SipFramingError::*;
        match error {
            HeaderTooLarge | LineTooLong | TooManyHeaders | BodyTooLarge | MessageTooLarge => {
                Self::FrameTooLarge
            }
            _ => Self::Framing,
        }
    }
}

/// Cumulative receive counts as sampled from one transport's fixed counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IngressFailureStats {
    counts: [u64; FAILURE_REASONS],
}

impl IngressFailureStats {
    /// Returns the total for a failure class in this sample.
    pub fn count(self, reason: IngressFailureReason) -> u64 {
        self.counts[reason as usize]
    }
}

#[derive(Debug, Default)]
pub(crate) struct IngressFailures {
    counts: [AtomicU64; FAILURE_REASONS],
}

impl IngressFailures {
    pub(crate) fn record(&self, reason: IngressFailureReason) {
        self.counts[reason as usize].fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn snapshot(&self) -> IngressFailureStats {
        IngressFailureStats {
            counts: std::array::from_fn(|index| self.counts[index].load(Ordering::Relaxed)),
        }
    }
}

/// Bound a pending stream buffer to the frame limit plus one byte to detect
/// overflow. Keep the allowance for a four-byte CRLF keepalive independent
/// of the SIP frame limit.
pub(crate) fn stream_read_size(
    buffered: usize,
    max_message_bytes: usize,
    available: usize,
) -> usize {
    max_message_bytes
        .saturating_add(1)
        .max(4)
        .saturating_sub(buffered)
        .clamp(1, available)
}

/// Track when the first bytes of each buffered SIP frame were received.
///
/// The deadline only counts time spent waiting on socket input. Once a
/// complete frame is handed to its consumer, the clock is suspended until
/// the reader is about to wait on the socket again, so a consumer that
/// applies backpressure (a full receive queue, a slow caller of a pull API)
/// never expires the partial frame buffered behind it.
#[derive(Default)]
pub(crate) struct PendingFrameRead {
    started: Option<Instant>,
    last_read: Option<Instant>,
    handed_off: Option<Instant>,
}

impl PendingFrameRead {
    pub(crate) fn mark_read(&mut self) {
        let now = Instant::now();
        self.started.get_or_insert(now);
        self.last_read = Some(now);
    }

    pub(crate) fn advance(&mut self, remaining_bytes: usize) {
        // Bytes after this complete frame could only have arrived in the
        // latest read. The caller always parses all complete buffered frames
        // before reading again.
        self.started = if remaining_bytes == 0 {
            None
        } else {
            self.last_read
        };
        // Time from the first hand-off until the next socket wait belongs to
        // the consumer, not to the peer.
        self.handed_off.get_or_insert_with(Instant::now);
    }

    /// Exclude consumer time since the first [`advance`](Self::advance)
    /// from the pending deadline. Call before each socket wait.
    pub(crate) fn resume(&mut self) {
        let Some(handed_off) = self.handed_off.take() else {
            return;
        };
        let consumer_time = handed_off.elapsed();
        self.started = self.started.map(|started| started + consumer_time);
        self.last_read = self.last_read.map(|last_read| last_read + consumer_time);
    }

    pub(crate) async fn expire(&self, timeout: Duration) {
        let Some(started) = self.started else {
            return std::future::pending().await;
        };
        // Match the TLS queue wait convention for durations that cannot be
        // represented as an Instant on this platform.
        let deadline = started
            .checked_add(timeout)
            .unwrap_or_else(|| started + Duration::from_secs(86_400 * 365 * 30));
        tokio::time::sleep_until(deadline).await;
    }
}
