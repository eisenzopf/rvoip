//! Opt-in per-packet RTP taps.
//!
//! A test tool can watch every RTP packet of a session and change what the
//! session sends, to measure a call or to degrade it on purpose:
//!
//! - an [`RtpReceiveTap`] sees each received packet once, in plaintext: after
//!   SRTP authentication and decryption, after the symmetric-RTP source
//!   check, before the packet is split into media and RFC 4733 telephone
//!   events;
//! - an [`RtpSendInterceptor`] sees each sent packet once, in plaintext:
//!   after its sequence number is assigned and before SRTP protection, and
//!   decides whether it leaves now, later, twice or not at all
//!   ([`RtpSendVerdict`]).
//!
//! Install them on a session with
//! [`RtpSession::install_packet_taps`](crate::session::RtpSession::install_packet_taps).
//! With none installed a session does one atomic load per packet in each
//! direction and nothing else.
//!
//! Both callbacks run inline on the media path: on the task that owns the
//! socket for receive, and under the session's ordered writer for send. They
//! must return quickly and must not block. [`RtpTapRecorder`] is a ready-made
//! tap that copies each packet into a bounded queue and counts what the queue
//! could not take, so a slow consumer never stalls media.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::sync::mpsc;

use crate::packet::header::RtpHeader;
use crate::packet::rtp::RtpPacket;

/// Which way a tapped packet travels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum RtpTapDirection {
    /// Received from the peer.
    Receive,
    /// Sent to the peer.
    Send,
}

/// A plaintext RTP packet as a tap sees it. It borrows the payload, so
/// looking at a packet costs no copy and no allocation.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct RtpTapPacket<'a> {
    /// Which way the packet travels.
    pub direction: RtpTapDirection,
    /// When the packet was read from the socket (receive) or handed to the
    /// writer (send).
    pub at: Instant,
    /// The packet's source (receive) or destination (send).
    pub peer: SocketAddr,
    /// RTP synchronization source.
    pub ssrc: u32,
    /// RTP sequence number.
    pub sequence_number: u16,
    /// RTP timestamp.
    pub timestamp: u32,
    /// RTP payload type.
    pub payload_type: u8,
    /// RTP marker bit.
    pub marker: bool,
    /// RTP padding octets after the payload (RFC 3550 §5.1).
    pub padding_size: u8,
    /// The payload, decrypted when the session uses SRTP.
    pub payload: &'a [u8],
    /// Whether the packet is SRTP-protected on the wire.
    pub srtp: bool,
    /// Receive only: whether the session treats the packet as an RFC 4733
    /// telephone event rather than media.
    pub telephone_event: bool,
}

impl<'a> RtpTapPacket<'a> {
    /// The send-side view of a packet the session built.
    pub(crate) fn sent(packet: &'a RtpPacket, peer: SocketAddr, srtp: bool) -> Self {
        Self {
            direction: RtpTapDirection::Send,
            at: Instant::now(),
            peer,
            ssrc: packet.header.ssrc,
            sequence_number: packet.header.sequence_number,
            timestamp: packet.header.timestamp,
            payload_type: packet.header.payload_type,
            marker: packet.header.marker,
            padding_size: packet.padding_size,
            payload: &packet.payload,
            srtp,
            telephone_event: false,
        }
    }

    /// Size of the plaintext packet: a 12-byte header, the payload and the
    /// padding.
    pub fn plaintext_len(&self) -> usize {
        12 + self.payload.len() + usize::from(self.padding_size)
    }

    /// An owned copy of the packet (allocates).
    pub fn to_packet(&self) -> RtpPacket {
        let mut header = RtpHeader::new(
            self.payload_type,
            self.sequence_number,
            self.timestamp,
            self.ssrc,
        );
        header.marker = self.marker;
        header.padding = self.padding_size != 0;
        RtpPacket {
            header,
            payload: Bytes::copy_from_slice(self.payload),
            padding_size: self.padding_size,
        }
    }
}

/// Observes every RTP packet a session receives, in plaintext.
///
/// Called inline on the task that owns the socket: return quickly and never
/// block. See the [module docs](self).
pub trait RtpReceiveTap: Send + Sync + 'static {
    /// One received packet; called exactly once per accepted packet.
    fn on_receive(&self, packet: &RtpTapPacket<'_>);
}

/// What happens to a packet the session is about to send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RtpSendVerdict {
    /// Send it now, unchanged.
    Pass,
    /// Never send it. Its sequence number stays used, so the peer sees a
    /// gap, as with loss on the network.
    Drop,
    /// Send it after this delay. Packets delayed by different amounts leave
    /// in a different order. At most [`MAX_DELAYED_SENDS`] packets wait at
    /// once per session; a packet beyond that is dropped. Packets still
    /// waiting when the session closes are dropped at once.
    ///
    /// On a UDP transport the packet is SRTP-protected when it is held, in
    /// sequence order, and only the datagram waits, so a delay of any
    /// length works under SRTP. (Protecting at send time would refuse a
    /// packet delayed past the outbound SRTP index window, about 64 packets
    /// or 1.28 s at 20 ms.) Other transports protect when the packet leaves,
    /// with that limit.
    Delay(Duration),
    /// Send it twice, back to back: the same datagram (under SRTP, one
    /// protected packet) leaves twice, as a duplicating network would
    /// deliver it.
    Duplicate,
}

/// Packets one session may hold for [`RtpSendVerdict::Delay`] at once.
pub const MAX_DELAYED_SENDS: usize = 4096;

/// Decides the fate of every RTP packet a session sends, in plaintext.
///
/// Called under the session's ordered writer, so packets arrive in sequence
/// order: return quickly and never block. See the [module docs](self).
pub trait RtpSendInterceptor: Send + Sync + 'static {
    /// One packet about to be sent; called exactly once per packet.
    fn on_send(&self, packet: &RtpTapPacket<'_>) -> RtpSendVerdict;
}

/// The taps to install on one RTP session. Both are optional.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct RtpPacketTaps {
    /// Sees every received packet.
    pub receive: Option<Arc<dyn RtpReceiveTap>>,
    /// Sees, and decides the fate of, every sent packet.
    pub send: Option<Arc<dyn RtpSendInterceptor>>,
}

impl RtpPacketTaps {
    /// No taps.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the receive tap.
    pub fn with_receive_tap(mut self, tap: Arc<dyn RtpReceiveTap>) -> Self {
        self.receive = Some(tap);
        self
    }

    /// Set the send interceptor.
    pub fn with_send_interceptor(mut self, interceptor: Arc<dyn RtpSendInterceptor>) -> Self {
        self.send = Some(interceptor);
        self
    }

    /// Whether neither tap is set.
    pub fn is_empty(&self) -> bool {
        self.receive.is_none() && self.send.is_none()
    }
}

impl std::fmt::Debug for RtpPacketTaps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtpPacketTaps")
            .field("receive", &self.receive.is_some())
            .field("send", &self.send.is_some())
            .finish()
    }
}

/// An owned copy of a tapped packet, as [`RtpTapRecorder`] queues it.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RtpTapRecord {
    /// Which way the packet travels.
    pub direction: RtpTapDirection,
    /// See [`RtpTapPacket::at`].
    pub at: Instant,
    /// See [`RtpTapPacket::peer`].
    pub peer: SocketAddr,
    /// RTP synchronization source.
    pub ssrc: u32,
    /// RTP sequence number.
    pub sequence_number: u16,
    /// RTP timestamp.
    pub timestamp: u32,
    /// RTP payload type.
    pub payload_type: u8,
    /// RTP marker bit.
    pub marker: bool,
    /// RTP padding octets.
    pub padding_size: u8,
    /// Plaintext packet size (header, payload and padding).
    pub plaintext_len: usize,
    /// The plaintext payload, when the recorder keeps payloads.
    pub payload: Option<Bytes>,
    /// Whether the packet is SRTP-protected on the wire.
    pub srtp: bool,
    /// Receive only: whether it is an RFC 4733 telephone event.
    pub telephone_event: bool,
}

/// A tap for both directions that copies each packet into a bounded queue.
///
/// When the queue is full the packet's record is dropped and counted
/// ([`Self::dropped`]); media is never held up. As a send interceptor it
/// always answers [`RtpSendVerdict::Pass`].
#[derive(Debug)]
pub struct RtpTapRecorder {
    tx: mpsc::Sender<RtpTapRecord>,
    keep_payload: bool,
    dropped: AtomicU64,
}

impl RtpTapRecorder {
    /// A recorder whose queue holds `capacity` records (at least one).
    /// With `keep_payload` each record carries a copy of the payload.
    pub fn new(capacity: usize, keep_payload: bool) -> (Arc<Self>, mpsc::Receiver<RtpTapRecord>) {
        let (tx, rx) = mpsc::channel(capacity.max(1));
        (
            Arc::new(Self {
                tx,
                keep_payload,
                dropped: AtomicU64::new(0),
            }),
            rx,
        )
    }

    /// Records the queue could not take.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Both taps of this recorder, ready to install.
    pub fn taps(self: &Arc<Self>) -> RtpPacketTaps {
        RtpPacketTaps::new()
            .with_receive_tap(self.clone())
            .with_send_interceptor(self.clone())
    }

    fn record(&self, packet: &RtpTapPacket<'_>) {
        let record = RtpTapRecord {
            direction: packet.direction,
            at: packet.at,
            peer: packet.peer,
            ssrc: packet.ssrc,
            sequence_number: packet.sequence_number,
            timestamp: packet.timestamp,
            payload_type: packet.payload_type,
            marker: packet.marker,
            padding_size: packet.padding_size,
            plaintext_len: packet.plaintext_len(),
            payload: self
                .keep_payload
                .then(|| Bytes::copy_from_slice(packet.payload)),
            srtp: packet.srtp,
            telephone_event: packet.telephone_event,
        };
        if self.tx.try_send(record).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl RtpReceiveTap for RtpTapRecorder {
    fn on_receive(&self, packet: &RtpTapPacket<'_>) {
        self.record(packet);
    }
}

impl RtpSendInterceptor for RtpTapRecorder {
    fn on_send(&self, packet: &RtpTapPacket<'_>) -> RtpSendVerdict {
        self.record(packet);
        RtpSendVerdict::Pass
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(seq: u16) -> RtpPacket {
        RtpPacket::new(
            RtpHeader::new(0, seq, 160, 0x1234),
            Bytes::from_static(&[1, 2, 3]),
        )
    }

    #[test]
    fn recorder_counts_what_its_full_queue_cannot_take() {
        let (recorder, mut rx) = RtpTapRecorder::new(2, true);
        let peer: SocketAddr = "127.0.0.1:4000".parse().unwrap();
        for seq in 0..5 {
            let p = packet(seq);
            recorder.on_receive(&RtpTapPacket::sent(&p, peer, false));
        }
        assert_eq!(recorder.dropped(), 3);
        let first = rx.try_recv().unwrap();
        assert_eq!(first.sequence_number, 0);
        assert_eq!(first.payload.as_deref(), Some(&[1u8, 2, 3][..]));
        assert_eq!(first.plaintext_len, 15);
        assert_eq!(rx.try_recv().unwrap().sequence_number, 1);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn view_round_trips_to_an_owned_packet() {
        let p = packet(7);
        let peer: SocketAddr = "127.0.0.1:4000".parse().unwrap();
        let view = RtpTapPacket::sent(&p, peer, true);
        let owned = view.to_packet();
        assert_eq!(owned.header.sequence_number, 7);
        assert_eq!(owned.payload, p.payload);
        assert!(view.srtp);
        assert_eq!(view.direction, RtpTapDirection::Send);
    }
}
