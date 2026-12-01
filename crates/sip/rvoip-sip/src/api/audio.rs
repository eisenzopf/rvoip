//! Audio streaming types for rvoip-sip.
//!
//! Provides a split duplex audio stream per session, carrying
//! [`rvoip_media_core::types::AudioFrame`] values produced by the
//! [`rvoip_media_core::MediaSession`] underneath an active call. The caller
//! owns the send/receive loop, enabling flexible bridging (mix-minus,
//! recording, AEC) in higher layers. RTP packetisation, jitter buffering,
//! and SRTP handling stay inside [`rvoip_rtp_core`] — this module surfaces
//! only decoded/encoded frames.

#![deny(missing_docs)]

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::errors::{Result, SessionError};
use rvoip_media_core::types::AudioFrame;
use tokio::sync::mpsc;

/// Atomic evidence returned after a response-generation advance.
pub use rvoip_audio_send_queue::GenerationAdvance as AudioGenerationAdvance;
/// Observable counters for the bounded outbound audio queue.
pub use rvoip_audio_send_queue::Metrics as AudioSendMetrics;
/// Typed rejection returned by generation-aware outbound audio submission.
pub use rvoip_audio_send_queue::SendError as AudioSendError;

/// Split duplex audio stream for a single session.
///
/// Obtain one via [`SessionHandle::audio()`][crate::api::handle::SessionHandle::audio].
/// The stream can be split into independent [`AudioSender`] and [`AudioReceiver`] halves
/// for use across separate tasks.
///
/// # Example
///
/// ```rust,no_run
/// # async fn example(handle: rvoip_sip::SessionHandle) -> anyhow::Result<()> {
/// let audio = handle.audio().await?;
/// let (mut tx, mut rx) = audio.split();
///
/// // Spawn audio producer
/// tokio::spawn(async move {
///     loop {
///         let frame = rvoip_media_core::types::AudioFrame::new(
///             vec![0i16; 160], 8000, 1, 0
///         );
///         if tx.send(frame).await.is_err() { break; }
///         tokio::time::sleep(std::time::Duration::from_millis(20)).await;
///     }
/// });
///
/// // Receive audio in current task
/// while let Some(frame) = rx.recv().await {
///     // process frame ...
/// }
/// # Ok(())
/// # }
/// ```
pub struct AudioStream {
    /// Send audio to the remote party
    pub sender: AudioSender,
    /// Receive audio from the remote party
    pub receiver: AudioReceiver,
}

impl AudioStream {
    pub(crate) fn new(sender: AudioSender, receiver: AudioReceiver) -> Self {
        Self { sender, receiver }
    }

    /// Split into independent sender and receiver halves.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(call: rvoip_sip::SessionHandle) -> rvoip_sip::Result<()> {
    /// let stream = call.audio().await?;
    /// let (sender, mut receiver) = stream.split();
    /// # let _ = sender.is_open();
    /// # let _ = receiver.try_recv();
    /// # Ok(())
    /// # }
    /// ```
    pub fn split(self) -> (AudioSender, AudioReceiver) {
        (self.sender, self.receiver)
    }
}

/// Send half of an [`AudioStream`].
///
/// Cheap to clone — both clones share the same underlying channel to the
/// media layer.
///
/// # Back-pressure
///
/// Frames pass through a bounded queue to the call's media pump: nine
/// pending frames plus the one being sent, 200 ms of 20 ms audio. When the
/// queue is full, [`send`](Self::send) waits for room for up to
/// [`Config::audio_send_timeout`](crate::api::unified::Config::audio_send_timeout)
/// (default 60 ms, three frame periods), so a producer that runs faster than
/// real time, such as TTS or a file reader, is simply slowed to the pace the
/// call can take, and `for frame in frames { sender.send(frame).await? }` is
/// correct. If the queue is still full when the wait ends, that one frame is
/// not queued and `send` returns [`SessionError::Timeout`]; the stream stays
/// open and later sends work once the media pump catches up, so the
/// application can retry or drop the frame. [`send_timeout`](Self::send_timeout)
/// takes the wait per call and returns the typed
/// [`AudioSendError::Overloaded`] with the queue's numbers, and
/// [`try_send`](Self::try_send) never waits.
///
/// # Before media keys exist
///
/// With DTLS-SRTP the call's keys come from a handshake that finishes
/// shortly after the answer. Frames sent before then are accepted and
/// dropped, as stale real-time audio would be; media starts flowing as soon
/// as the keys are installed, with no action from the application.
///
/// # When the call can no longer send
///
/// If the media layer fails for good (the session's media is gone, or DTLS
/// key agreement failed), the stream stops: a warning is logged, every later
/// [`send`](Self::send) returns [`SessionError::MediaError`], and
/// [`failure_reason`](Self::failure_reason) says why. After an ordinary
/// close (hang-up, [`close_and_flush`](Self::close_and_flush)) `send`
/// returns [`SessionError::Other`]. Both are permanent for this stream;
/// overload never is.
#[derive(Clone)]
pub struct AudioSender {
    tx: rvoip_audio_send_queue::Sender<AudioFrame>,
    failure: AudioSendFailure,
    send_timeout: Duration,
}

/// Where the media pump behind an [`AudioSender`] records why it stopped.
#[derive(Clone, Default)]
pub(crate) struct AudioSendFailure(Arc<OnceLock<String>>);

impl AudioSendFailure {
    /// Record the first fatal reason; later ones are ignored.
    pub(crate) fn record(&self, reason: String) {
        let _ = self.0.set(reason);
    }

    fn reason(&self) -> Option<&str> {
        self.0.get().map(String::as_str)
    }
}

impl AudioSender {
    /// Create a sender over a queue of `capacity` pending frames whose
    /// [`send`](Self::send) waits up to `send_timeout` for room.
    pub(crate) fn channel(
        capacity: usize,
        send_timeout: Duration,
    ) -> (Self, rvoip_audio_send_queue::Receiver<AudioFrame>) {
        let (tx, rx) = rvoip_audio_send_queue::channel(capacity);
        (
            Self {
                tx,
                failure: AudioSendFailure::default(),
                send_timeout,
            },
            rx,
        )
    }

    /// Handle the media pump uses to report a fatal stop.
    pub(crate) fn failure_slot(&self) -> AudioSendFailure {
        self.failure.clone()
    }

    /// Send an audio frame to the remote party, waiting for queue space for
    /// up to [`Config::audio_send_timeout`](crate::api::unified::Config::audio_send_timeout).
    ///
    /// # Errors
    ///
    /// - [`SessionError::Timeout`]: the outbound queue stayed full for the
    ///   whole wait. Only this frame was refused; the stream stays open, so
    ///   retry it or drop it and carry on.
    ///   [`send_timeout`](Self::send_timeout) returns the same condition as
    ///   the typed [`AudioSendError::Overloaded`].
    /// - [`SessionError::MediaError`]: the media layer failed for good; see
    ///   [`failure_reason`](Self::failure_reason).
    /// - [`SessionError::Other`]: the session ended, or the response
    ///   generation advanced while this frame waited (see
    ///   [`advance_generation`](Self::advance_generation)).
    ///
    /// Frames sent while DTLS-SRTP keys are still being agreed succeed and
    /// are dropped.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(sender: rvoip_sip::AudioSender) -> rvoip_sip::Result<()> {
    /// let frame = rvoip_media_core::types::AudioFrame::new(vec![0i16; 160], 8000, 1, 0);
    /// sender.send(frame).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn send(&self, frame: AudioFrame) -> Result<()> {
        let timeout = self.send_timeout;
        self.send_timeout(frame, timeout).await.map_err(|error| {
            match (error, self.failure.reason()) {
                (AudioSendError::Closed, Some(reason)) => {
                    SessionError::MediaError(reason.to_string())
                }
                (
                    AudioSendError::Overloaded {
                        capacity_frames,
                        pending_frames,
                    },
                    _,
                ) => SessionError::Timeout(format!(
                    "outbound audio queue stayed full for {timeout:?} \
                     ({pending_frames} of {capacity_frames} frames pending); \
                     the frame was not sent and the stream stays open"
                )),
                (error, _) => SessionError::Other(error.to_string()),
            }
        })
    }

    /// Send an audio frame, waiting at most `timeout` for queue space.
    ///
    /// Returns [`AudioSendError::Overloaded`] (with the queue's capacity and
    /// pending depth) if the queue is still full when `timeout` elapses;
    /// that frame is dropped and the stream stays open.
    /// [`AudioSendError::Closed`] means the stream has ended for good (see
    /// [`failure_reason`](Self::failure_reason) for a media failure). A zero
    /// `timeout` never waits, like [`try_send`](Self::try_send).
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(sender: rvoip_sip::AudioSender) {
    /// use std::time::Duration;
    /// let frame = rvoip_media_core::types::AudioFrame::new(vec![0i16; 160], 8000, 1, 0);
    /// match sender.send_timeout(frame, Duration::from_millis(100)).await {
    ///     Ok(()) => {}
    ///     Err(rvoip_sip::AudioSendError::Overloaded { .. }) => { /* drop or retry */ }
    ///     Err(_) => { /* the stream has ended */ }
    /// }
    /// # }
    /// ```
    pub async fn send_timeout(
        &self,
        frame: AudioFrame,
        timeout: Duration,
    ) -> std::result::Result<(), AudioSendError> {
        self.tx
            .send_timeout(self.current_generation(), frame, timeout)
            .await
    }

    /// Send an audio frame without waiting: a full queue returns
    /// [`AudioSendError::Overloaded`] at once and the stream stays open.
    pub fn try_send(&self, frame: AudioFrame) -> std::result::Result<(), AudioSendError> {
        self.try_send_generation(self.current_generation(), frame)
    }

    /// Why the media layer stopped accepting this stream's audio, once it
    /// has failed for good; `None` while the stream is healthy or after an
    /// ordinary close (hang-up, [`close_and_flush`](Self::close_and_flush)).
    pub fn failure_reason(&self) -> Option<String> {
        self.failure.reason().map(str::to_string)
    }

    /// Submit a frame for an exact response generation without waiting.
    ///
    /// A full queue returns [`AudioSendError::Overloaded`] and stays open.
    pub fn try_send_generation(
        &self,
        generation: u64,
        frame: AudioFrame,
    ) -> std::result::Result<(), AudioSendError> {
        self.tx.try_send(generation, frame)
    }

    /// Accept a newer response generation and synchronously flush older frames.
    pub fn advance_generation(&self, generation: u64) -> Option<AudioGenerationAdvance> {
        self.tx.advance_to(generation)
    }

    /// Close the queue and synchronously remove pending frames.
    pub fn close_and_flush(&self) {
        self.tx.close_and_flush();
    }

    /// Return the generation currently accepted by this sender.
    pub fn current_generation(&self) -> u64 {
        self.tx.generation()
    }

    /// Return a point-in-time snapshot of bounded queue counters.
    pub fn metrics(&self) -> AudioSendMetrics {
        self.tx.metrics()
    }

    /// Returns `true` if the underlying session is still active.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # fn example(sender: rvoip_sip::AudioSender) {
    /// if sender.is_open() {
    ///     println!("audio send channel is open");
    /// }
    /// # }
    /// ```
    pub fn is_open(&self) -> bool {
        self.tx.is_open()
    }
}

/// Receive half of an [`AudioStream`].
pub struct AudioReceiver {
    rx: mpsc::Receiver<AudioFrame>,
}

impl AudioReceiver {
    pub(crate) fn new(rx: mpsc::Receiver<AudioFrame>) -> Self {
        Self { rx }
    }

    /// Wait for the next audio frame from the remote party.
    ///
    /// Returns `None` when the session ends and no more frames will arrive.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # async fn example(mut receiver: rvoip_sip::AudioReceiver) {
    /// while let Some(frame) = receiver.recv().await {
    ///     println!("received {} samples", frame.samples.len());
    /// }
    /// # }
    /// ```
    pub async fn recv(&mut self) -> Option<AudioFrame> {
        self.rx.recv().await
    }

    /// Try to receive an audio frame without blocking.
    ///
    /// Returns `None` if no frame is available right now.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # fn example(mut receiver: rvoip_sip::AudioReceiver) {
    /// if let Some(frame) = receiver.try_recv() {
    ///     println!("received {} samples", frame.samples.len());
    /// }
    /// # }
    /// ```
    pub fn try_recv(&mut self) -> Option<AudioFrame> {
        self.rx.try_recv().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::Instant;

    /// The production default: three 20 ms frame periods.
    const SEND_TIMEOUT: Duration = Duration::from_millis(60);

    fn frame() -> AudioFrame {
        AudioFrame::new(vec![0i16; 160], 8_000, 1, 0)
    }

    /// Take one queued frame as the media pump does and record it sent.
    async fn pump_one(receiver: &mut rvoip_audio_send_queue::Receiver<AudioFrame>) {
        let mut delivery = receiver.recv().await.expect("a queued frame");
        let _frame = delivery.take();
        delivery.mark_submitted();
    }

    #[tokio::test]
    async fn a_pump_that_fails_for_good_surfaces_its_reason_to_the_application() {
        let (sender, receiver) = AudioSender::channel(4, SEND_TIMEOUT);
        sender
            .send(frame())
            .await
            .expect("live stream accepts audio");
        assert_eq!(sender.failure_reason(), None);

        sender
            .failure_slot()
            .record("the call can no longer send audio".to_string());
        drop(receiver); // the pump exits
        assert!(!sender.is_open());
        match sender.send(frame()).await {
            Err(SessionError::MediaError(reason)) => {
                assert_eq!(reason, "the call can no longer send audio")
            }
            other => panic!("expected the pump's failure, got {other:?}"),
        }
        assert_eq!(
            sender.failure_reason().as_deref(),
            Some("the call can no longer send audio")
        );
    }

    #[tokio::test]
    async fn an_ordinary_close_is_not_reported_as_a_media_failure() {
        let (sender, receiver) = AudioSender::channel(4, SEND_TIMEOUT);
        drop(receiver);
        assert!(matches!(
            sender.send(frame()).await,
            Err(SessionError::Other(_))
        ));
        assert_eq!(sender.try_send(frame()), Err(AudioSendError::Closed));
        assert_eq!(sender.failure_reason(), None);
    }

    /// Issue #367: a burst that overflows the queue must not end outbound
    /// audio for the rest of the call.
    #[tokio::test]
    async fn a_burst_that_fills_the_queue_recovers_after_the_pump_drains() {
        // A zero wait reproduces the old non-waiting `send` exactly.
        let (sender, mut receiver) = AudioSender::channel(9, Duration::ZERO);
        for _ in 0..9 {
            sender.send(frame()).await.expect("room in the queue");
        }
        for _ in 9..25 {
            assert!(matches!(
                sender.send(frame()).await,
                Err(SessionError::Timeout(_))
            ));
        }
        assert!(sender.is_open(), "overload must not close the stream");
        assert_eq!(sender.failure_reason(), None);

        for _ in 0..9 {
            pump_one(&mut receiver).await;
        }
        for _ in 0..9 {
            sender.send(frame()).await.expect("audio continues");
        }
        let metrics = sender.metrics();
        assert_eq!(metrics.accepted_frames, 18);
        assert_eq!(metrics.submitted_frames, 9);
        assert_eq!(metrics.rejected_overflow_frames, 16);
        assert_eq!(metrics.overload_terminal_transitions, 1);
        assert!(!metrics.terminal);
    }

    #[tokio::test(start_paused = true)]
    async fn send_waits_for_capacity_when_the_pump_drains_within_the_timeout() {
        let (sender, mut receiver) = AudioSender::channel(2, SEND_TIMEOUT);
        sender.send(frame()).await.unwrap();
        sender.send(frame()).await.unwrap();
        let pump = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            pump_one(&mut receiver).await;
            receiver
        });

        let started = Instant::now();
        sender
            .send(frame())
            .await
            .expect("send waits for the pump instead of failing");
        assert_eq!(started.elapsed(), Duration::from_millis(20));
        let _receiver = pump.await.unwrap();
        let metrics = sender.metrics();
        assert_eq!(metrics.accepted_frames, 3);
        assert_eq!(metrics.rejected_overflow_frames, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_queue_that_stays_full_returns_a_typed_overload_and_the_stream_keeps_working() {
        let (sender, mut receiver) = AudioSender::channel(2, SEND_TIMEOUT);
        sender.send(frame()).await.unwrap();
        sender.send(frame()).await.unwrap();

        let started = Instant::now();
        assert!(matches!(
            sender.send(frame()).await,
            Err(SessionError::Timeout(_))
        ));
        assert_eq!(started.elapsed(), SEND_TIMEOUT);
        assert_eq!(
            sender
                .send_timeout(frame(), Duration::from_millis(10))
                .await,
            Err(AudioSendError::Overloaded {
                capacity_frames: 2,
                pending_frames: 2,
            })
        );
        assert_eq!(
            sender.try_send(frame()),
            Err(AudioSendError::Overloaded {
                capacity_frames: 2,
                pending_frames: 2,
            })
        );
        assert!(sender.is_open());
        assert_eq!(sender.failure_reason(), None);

        pump_one(&mut receiver).await;
        sender.send(frame()).await.expect("audio continues");
        sender.try_send(frame()).expect_err("full again");
        pump_one(&mut receiver).await;
        sender.try_send(frame()).expect("room again");
        let metrics = sender.metrics();
        assert_eq!(metrics.rejected_overflow_frames, 4);
        assert!(!metrics.terminal);
    }

    #[tokio::test(start_paused = true)]
    async fn a_media_failure_ends_a_waiting_send_at_once() {
        let (sender, receiver) = AudioSender::channel(1, Duration::from_secs(60));
        sender.send(frame()).await.unwrap();
        let waiting = {
            let sender = sender.clone();
            tokio::spawn(async move { sender.send(frame()).await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiting.is_finished());

        let started = Instant::now();
        sender
            .failure_slot()
            .record("the call can no longer send audio".to_string());
        drop(receiver); // the pump exits
        match waiting.await.unwrap() {
            Err(SessionError::MediaError(reason)) => {
                assert_eq!(reason, "the call can no longer send audio")
            }
            other => panic!("expected the pump's failure, got {other:?}"),
        }
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert!(!sender.is_open());
        assert!(matches!(
            sender.send(frame()).await,
            Err(SessionError::MediaError(_))
        ));
    }
}
