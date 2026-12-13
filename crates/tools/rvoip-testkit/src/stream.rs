use bytes::Bytes;
use chrono::Utc;
use rvoip_core::capability::CodecInfo;
use rvoip_core::connection::Direction;
use rvoip_core::error::{Result, RvoipError};
use rvoip_core::ids::StreamId;
use rvoip_core::stream::{
    MediaFrame, MediaReceiverReservation, MediaStream, QualitySnapshot, StreamKind,
};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

/// Frames each direction of a [`FakeMediaStream`] buffers unless
/// [`FakeMediaStream::with_channel_capacity`] says otherwise.
pub const DEFAULT_CHANNEL_CAPACITY: usize = 64;

/// A channel-backed [`MediaStream`] for tests.
///
/// Inbound frames come from the test ([`Self::push_inbound`] or
/// [`Self::inbound_sender`]) and reach whoever acquired the stream's receiver.
/// Frames written to the stream through [`MediaStream::try_frames_out`] land
/// in a receiver the test takes with [`Self::take_outbound`]. The stream keeps
/// that receiver open until it is taken, so the outbound channel never closes
/// under a writer. Both directions are bounded, though:
/// [`DEFAULT_CHANNEL_CAPACITY`] frames each, unless
/// [`Self::with_channel_capacity`] sets another size. Once a direction holds
/// that many frames that nobody has drained, `try_send` returns `Full` and an
/// awaited `send` waits, as on a real transport's bounded queue. A test that
/// writes more frames than that without reading them should raise the
/// capacity or drain the receiver.
///
/// The inbound receiver has a single owner, as on a real transport: a second
/// [`MediaStream::try_frames_in`] fails with [`RvoipError::InvalidState`], and
/// [`MediaStream::reserve_frames_in`] gives a reservation that returns the
/// receiver to the stream when dropped uncommitted.
pub struct FakeMediaStream {
    id: StreamId,
    kind: StreamKind,
    codec: CodecInfo,
    direction: Direction,
    inbound_tx: mpsc::Sender<MediaFrame>,
    inbound_rx: Arc<Mutex<Option<mpsc::Receiver<MediaFrame>>>>,
    outbound_tx: mpsc::Sender<MediaFrame>,
    outbound_rx: Mutex<Option<mpsc::Receiver<MediaFrame>>>,
    closed: AtomicBool,
}

impl FakeMediaStream {
    /// A stream of `kind` carrying `codec`, flowing in `direction`.
    pub fn new(kind: StreamKind, codec: CodecInfo, direction: Direction) -> Self {
        Self::with_capacity(kind, codec, direction, DEFAULT_CHANNEL_CAPACITY)
    }

    /// The same stream with room for `capacity` undrained frames in each
    /// direction (at least one). Call it before handing the stream out: it
    /// builds new channels and gives the stream a new id.
    pub fn with_channel_capacity(self, capacity: usize) -> Self {
        Self::with_capacity(self.kind, self.codec, self.direction, capacity)
    }

    fn with_capacity(
        kind: StreamKind,
        codec: CodecInfo,
        direction: Direction,
        capacity: usize,
    ) -> Self {
        let capacity = capacity.max(1);
        let (inbound_tx, inbound_rx) = mpsc::channel(capacity);
        let (outbound_tx, outbound_rx) = mpsc::channel(capacity);
        Self {
            id: StreamId::new(),
            kind,
            codec,
            direction,
            inbound_tx,
            inbound_rx: Arc::new(Mutex::new(Some(inbound_rx))),
            outbound_tx,
            outbound_rx: Mutex::new(Some(outbound_rx)),
            closed: AtomicBool::new(false),
        }
    }

    /// An inbound G.711 µ-law (PCMU, 8 kHz mono) audio stream.
    pub fn pcmu() -> Self {
        Self::new(
            StreamKind::Audio,
            CodecInfo {
                name: "PCMU".into(),
                clock_rate_hz: 8_000,
                channels: 1,
                fmtp: None,
                payload_type: None,
            },
            Direction::Inbound,
        )
    }

    /// A frame of this stream's kind carrying `payload`.
    pub fn frame(&self, payload: impl Into<Bytes>, timestamp_rtp: u32) -> MediaFrame {
        MediaFrame {
            stream_id: self.id.clone(),
            kind: self.kind,
            payload: payload.into(),
            timestamp_rtp,
            captured_at: Utc::now(),
            payload_type: self.codec.payload_type,
        }
    }

    /// Deliver `frame` to the owner of the inbound receiver. Fails when the
    /// receiver was dropped.
    pub async fn push_inbound(&self, frame: MediaFrame) -> Result<()> {
        self.inbound_tx
            .send(frame)
            .await
            .map_err(|_| RvoipError::InvalidState("fake media stream receiver dropped"))
    }

    /// A sender into the inbound side, for a test task that produces frames.
    pub fn inbound_sender(&self) -> mpsc::Sender<MediaFrame> {
        self.inbound_tx.clone()
    }

    /// Take the receiver of frames written to this stream. `None` after the
    /// first call.
    pub fn take_outbound(&self) -> Option<mpsc::Receiver<MediaFrame>> {
        lock(&self.outbound_rx).take()
    }

    /// Whether [`MediaStream::close`] ran.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

impl fmt::Debug for FakeMediaStream {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FakeMediaStream")
            .field("kind", &self.kind)
            .field("direction", &self.direction)
            .field("closed", &self.is_closed())
            .finish()
    }
}

#[async_trait::async_trait]
impl MediaStream for FakeMediaStream {
    fn id(&self) -> StreamId {
        self.id.clone()
    }

    fn kind(&self) -> StreamKind {
        self.kind
    }

    fn codec(&self) -> CodecInfo {
        self.codec.clone()
    }

    fn direction(&self) -> Direction {
        self.direction
    }

    fn frames_in(&self) -> mpsc::Receiver<MediaFrame> {
        // Like the built-in transports, a second acquisition gets a closed
        // receiver; `try_frames_in` reports it instead.
        self.try_frames_in().unwrap_or_else(|_| mpsc::channel(1).1)
    }

    fn try_frames_in(&self) -> Result<mpsc::Receiver<MediaFrame>> {
        lock(&self.inbound_rx)
            .take()
            .ok_or(RvoipError::InvalidState(
                "fake media stream inbound receiver already acquired",
            ))
    }

    fn reserve_frames_in(&self) -> Result<MediaReceiverReservation> {
        let receiver = self.try_frames_in()?;
        let slot = Arc::clone(&self.inbound_rx);
        Ok(MediaReceiverReservation::new(receiver, move |receiver| {
            *lock(&slot) = Some(receiver);
        }))
    }

    fn frames_out(&self) -> mpsc::Sender<MediaFrame> {
        self.outbound_tx.clone()
    }

    fn quality_snapshot(&self) -> QualitySnapshot {
        QualitySnapshot::default()
    }

    async fn close(self: Arc<Self>) -> Result<()> {
        self.closed.store(true, Ordering::SeqCst);
        Ok(())
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
