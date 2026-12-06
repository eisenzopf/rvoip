//! RFC 4733 §2.5 telephone-event sender.
//!
//! Schedules the full RFC-conformant packet sequence for one DTMF
//! digit:
//!
//! 1. **Start packet** — `E=0`, `marker=1` (first packet of a new
//!    event per RFC 3550 §5.1), duration set to one tick worth of
//!    samples.
//! 2. **Continuation packets** — emitted every 20 ms while the tone
//!    is active. `E=0`, `marker=0`, duration incrementing by
//!    `samples_per_tick(DEFAULT_CLOCK_RATE)` each step. Timestamp stays anchored to the
//!    start timestamp (the "tone start" per RFC 4733 §2.1).
//! 3. **Three end-of-event retransmits** — `E=1`, all sharing the
//!    start timestamp + final duration value, sent back-to-back per
//!    RFC 4733 §2.5.1.3. Receivers dedup on `(ssrc, rtp_timestamp)`
//!    so the duplicates are collapsed into one logical digit
//!    upstream (Sprint 2.5 P4 — the dedup lives in
//!    `rtp-core::transport::udp::UdpRtpTransport`).
//!
//! All packets share the audio stream's SSRC and the tone-start
//! timestamp, which lets the receiver correlate the DTMF event with
//! the audio it overlays. The audio cursor itself does NOT advance
//! during the tone — `RtpSession::send_packet_with_pt` accepts an
//! explicit timestamp, so no audio-vs-DTMF clock drift occurs.
//!
//! `send_digit` is fire-and-forget: it spawns a `tokio::task` that
//! runs the schedule and returns the `JoinHandle` immediately so a
//! softphone key-down handler doesn't block on the full tone
//! duration. Drop the handle to ignore completion; await it for
//! coordination.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::Mutex;
use tracing::{debug, warn};

use rvoip_rtp_core::RtpSession;

use crate::codec::audio::dtmf::{DtmfEvent, TelephoneEvent};
use crate::error::{Error, Result};

/// One audio tick = 20 ms (matches the audio frame cadence used for
/// PCMU / PCMA / Opus across the stack).
const TICK: Duration = Duration::from_millis(20);
/// The RTP clock rate a session falls back to when none is known.
///
/// RFC 4733 telephone events travel in the *audio* stream — same SSRC, same
/// timestamp clock — so both the timestamp cursor and the event's own duration
/// field are counted in the audio codec's rate, not in a fixed 8 kHz. AMR-WB
/// runs at 16 kHz, and a hard-coded 160 samples per 20 ms tick reports every
/// tone as half its real length to such a peer.
const DEFAULT_CLOCK_RATE: u32 = 8_000;

/// The payload type RFC 4733 events are sent on when the session negotiated
/// none, by convention.
const DEFAULT_PAYLOAD_TYPE: u8 = 101;

/// Samples in one [`TICK`] at `clock_rate`.
const fn samples_per_tick(clock_rate: u32) -> u16 {
    // 20 ms of any sane rate fits a u16; the saturation is for a nonsense
    // negotiated value rather than for any real one.
    let per_tick = clock_rate / 50;
    if per_tick > u16::MAX as u32 {
        u16::MAX
    } else {
        per_tick as u16
    }
}
/// RFC 4733 §2.5.1.3 — the sender emits up to three identical
/// end-of-event packets back-to-back for loss resilience. The
/// receive-side dedup at `rtp-core::transport::udp` collapses these
/// into one downstream `DtmfEvent`.
const END_OF_EVENT_RETRANSMITS: usize = 3;
/// Reasonable default volume for DTMF: -10 dBm0. Saturates to 63 (the
/// 6-bit field's max).
const DEFAULT_VOLUME: u8 = 10;

/// Smallest accepted telephone-event duration. Durations shorter than two
/// 20-ms RTP ticks are not interoperable with common gateways.
pub const MIN_DTMF_DURATION_MS: u32 = 40;
/// Largest accepted duration for one telephone event.
pub const MAX_DTMF_DURATION_MS: u32 = 6_000;
/// Maximum digits accepted by one atomic sequence request.
pub const MAX_DTMF_SEQUENCE_DIGITS: usize = 32;
/// Bound the complete sequence so an API request cannot monopolize its
/// connection control lane indefinitely.
pub const MAX_DTMF_SEQUENCE_MS: u64 = 30_000;
/// Default quiet interval between the final packet of one event and the first
/// packet of the next event.
pub const DEFAULT_DTMF_INTER_DIGIT_MS: u32 = 70;

/// Validate a complete RFC 4733 sequence before any packet is scheduled.
///
/// Returning the parsed digits lets upper layers preserve all-or-nothing
/// validation: an invalid suffix can never follow an already-scheduled prefix.
pub fn validate_dtmf_sequence(
    digits: &str,
    duration_ms: u32,
    inter_digit_ms: u32,
) -> Result<Vec<char>> {
    let digits: Vec<char> = digits.chars().collect();
    if digits.is_empty() {
        return Err(Error::config(
            "DTMF sequence must contain at least one digit",
        ));
    }
    if digits.len() > MAX_DTMF_SEQUENCE_DIGITS {
        return Err(Error::config("DTMF sequence exceeds the digit limit"));
    }
    if !(MIN_DTMF_DURATION_MS..=MAX_DTMF_DURATION_MS).contains(&duration_ms) {
        return Err(Error::config(
            "DTMF duration is outside the supported range",
        ));
    }
    if digits
        .iter()
        .any(|digit| DtmfEvent::from_digit(*digit).is_none())
    {
        return Err(Error::config("DTMF sequence contains an unsupported digit"));
    }

    let digit_count = u64::try_from(digits.len()).unwrap_or(u64::MAX);
    let total_ms = u64::from(duration_ms)
        .saturating_mul(digit_count)
        .saturating_add(u64::from(inter_digit_ms).saturating_mul(digit_count.saturating_sub(1)));
    if total_ms > MAX_DTMF_SEQUENCE_MS {
        return Err(Error::config("DTMF sequence exceeds the schedule limit"));
    }
    Ok(digits)
}

/// Multi-packet RFC 4733 DTMF sender. Owns no per-call state — each
/// `send_digit` spawns an independent task. Construct one per RTP
/// session.
pub struct DtmfTransmitter {
    rtp_session: Arc<Mutex<RtpSession>>,
    /// The audio stream's RTP clock rate, which the events share.
    clock_rate: u32,
    /// The telephone-event payload type the session negotiated.
    payload_type: u8,
}

impl DtmfTransmitter {
    /// A transmitter on a session whose clock rate is not known.
    ///
    /// Assumes the private `DEFAULT_CLOCK_RATE` constant. Prefer
    /// [`with_clock_rate`](Self::with_clock_rate) wherever the negotiated
    /// codec is in hand — for AMR-WB the assumption is wrong.
    pub fn new(rtp_session: Arc<Mutex<RtpSession>>) -> Self {
        Self {
            rtp_session,
            clock_rate: DEFAULT_CLOCK_RATE,
            payload_type: DEFAULT_PAYLOAD_TYPE,
        }
    }

    /// A transmitter on a session with a known RTP clock rate.
    pub fn with_clock_rate(rtp_session: Arc<Mutex<RtpSession>>, clock_rate: u32) -> Self {
        Self {
            rtp_session,
            clock_rate: if clock_rate == 0 {
                DEFAULT_CLOCK_RATE
            } else {
                clock_rate
            },
            payload_type: DEFAULT_PAYLOAD_TYPE,
        }
    }

    /// Send on `payload_type`, the telephone-event payload type the session
    /// negotiated (for example the `telephone-event/16000` format of a
    /// wideband call). Without it events go out on 101.
    #[must_use]
    pub fn with_payload_type(mut self, payload_type: u8) -> Self {
        self.payload_type = payload_type & 0x7f;
        self
    }

    /// Spawn the RFC 4733 §2.5.1.3 packet schedule for one digit.
    /// Returns immediately with a `JoinHandle` — the caller can drop
    /// it for fire-and-forget semantics or await it to know when the
    /// tone has fully drained onto the wire.
    pub fn send_digit(&self, digit: char, duration_ms: u32) -> tokio::task::JoinHandle<Result<()>> {
        let rtp_session = self.rtp_session.clone();
        let clock_rate = self.clock_rate;
        let payload_type = self.payload_type;
        tokio::spawn(async move {
            run_schedule(rtp_session, digit, duration_ms, clock_rate, payload_type).await
        })
    }

    /// Send a prevalidated sequence without overlapping telephone events.
    ///
    /// The complete sequence is validated before the first task is spawned.
    /// Each tone drains before the fixed quiet interval begins, so successive
    /// events never share wall-clock time even though the legacy single-digit
    /// API remains fire-and-forget.
    pub async fn send_sequence(
        &self,
        digits: &str,
        duration_ms: u32,
        inter_digit_ms: u32,
    ) -> Result<()> {
        let digits = validate_dtmf_sequence(digits, duration_ms, inter_digit_ms)?;
        let last = digits.len().saturating_sub(1);
        for (index, digit) in digits.into_iter().enumerate() {
            self.send_digit(digit, duration_ms)
                .await
                .map_err(|_| Error::config("DTMF transmitter task did not complete"))??;
            if index != last {
                tokio::time::sleep(Duration::from_millis(u64::from(inter_digit_ms))).await;
            }
        }
        Ok(())
    }
}

async fn run_schedule(
    rtp_session: Arc<Mutex<RtpSession>>,
    digit: char,
    duration_ms: u32,
    clock_rate: u32,
    payload_type: u8,
) -> Result<()> {
    let per_tick = samples_per_tick(clock_rate);
    let event_code = DtmfEvent::from_digit(digit)
        .ok_or_else(|| Error::config("unsupported RFC 4733 DTMF digit"))?
        .0;
    if !(MIN_DTMF_DURATION_MS..=MAX_DTMF_DURATION_MS).contains(&duration_ms) {
        return Err(Error::config(
            "DTMF duration is outside the supported range",
        ));
    }

    // Anchor the tone on the audio stream's current cursor (RFC 4733 §2.1).
    let start_timestamp = {
        let session = rtp_session.lock().await;
        session.current_timestamp()
    };

    // Total packet intervals to span. Round up so a non-20-ms requested
    // duration is never truncated; the final interval below may be shorter
    // than one full tick and carries the exact requested sample duration.
    let total_ticks = duration_ms.div_ceil(20).max(1);
    let final_duration_samples =
        u16::try_from(u64::from(duration_ms) * u64::from(clock_rate) / 1000)
            .map_err(|_| Error::config("DTMF duration exceeds the telephone-event clock range"))?;

    // Start packet: E=0, marker=1, duration = one tick.
    let mut duration_samples: u16 = per_tick;
    send_packet(
        &rtp_session,
        payload_type,
        event_code,
        false,
        DEFAULT_VOLUME,
        duration_samples,
        start_timestamp,
        true,
    )
    .await?;

    // Continuations: tick-spaced E=0 packets with monotonically
    // growing duration. We send one fewer than `total_ticks - 1` so
    // the last tick is reserved for the E=1 retransmits below.
    let continuation_count = total_ticks.saturating_sub(2);
    for _ in 0..continuation_count {
        tokio::time::sleep(TICK).await;
        duration_samples = duration_samples.saturating_add(per_tick);
        send_packet(
            &rtp_session,
            payload_type,
            event_code,
            false,
            DEFAULT_VOLUME,
            duration_samples,
            start_timestamp,
            false,
        )
        .await?;
    }

    // Final (possibly partial) tick → switch to E=1 and emit RFC 4733
    // §2.5.1.3 retransmits. The duration field is exact even when the caller's
    // requested duration is not divisible by the 20-ms packet cadence.
    let represented_ms = (continuation_count + 1).saturating_mul(20);
    let final_interval_ms = duration_ms.saturating_sub(represented_ms).max(1);
    tokio::time::sleep(Duration::from_millis(u64::from(final_interval_ms))).await;
    duration_samples = final_duration_samples;
    for _ in 0..END_OF_EVENT_RETRANSMITS {
        send_packet(
            &rtp_session,
            payload_type,
            event_code,
            true,
            DEFAULT_VOLUME,
            duration_samples,
            start_timestamp,
            false,
        )
        .await?;
    }

    debug!(
        "RFC 4733 DTMF '{}' transmitted: {} continuations + 3 end retransmits, ts={}, dur={}",
        digit, continuation_count, start_timestamp, duration_samples
    );
    Ok(())
}

async fn send_packet(
    rtp_session: &Arc<Mutex<RtpSession>>,
    payload_type: u8,
    event: u8,
    end_of_event: bool,
    volume: u8,
    duration: u16,
    timestamp: u32,
    marker: bool,
) -> Result<()> {
    let tele = TelephoneEvent {
        event,
        end_of_event,
        volume,
        duration,
    };
    let wire = tele.encode();
    let session = rtp_session.lock().await;
    session
        .send_packet_with_pt(
            timestamp,
            Bytes::copy_from_slice(&wire),
            marker,
            payload_type,
        )
        .await
        .map_err(|e| {
            warn!("DTMF send failed: {}", e);
            Error::config(format!("DTMF send failed: {}", e))
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvoip_rtp_core::session::{RtpSession, RtpSessionConfig};
    use rvoip_rtp_core::traits::RtpEvent;
    use rvoip_rtp_core::transport::{RtpTransport, RtpTransportConfig, UdpRtpTransport};
    use std::collections::HashSet;
    use std::time::Duration;

    /// Bind a sender `RtpSession` (PCMU, 8 kHz) and a passive receiver
    /// `UdpRtpTransport`. Wire the sender's remote to the receiver so
    /// every PT 101 packet the transmitter emits surfaces on the
    /// receiver's broadcast channel as `RtpEvent::DtmfEvent`. Returns
    /// `(sender_session, receiver_events)`.
    async fn pair() -> (
        Arc<Mutex<RtpSession>>,
        UdpRtpTransport,
        tokio::sync::broadcast::Receiver<RtpEvent>,
    ) {
        let receiver_cfg = RtpTransportConfig {
            local_rtp_addr: "127.0.0.1:0".parse().unwrap(),
            local_rtcp_addr: None,
            symmetric_rtp: true,
            rtcp_mux: true,
            session_id: Some("dtmf-tx-test-rx".to_string()),
            use_port_allocator: false,
            buffer_config: Default::default(),
        };
        let receiver = UdpRtpTransport::new(receiver_cfg).await.unwrap();
        let receiver_addr = receiver.local_rtp_addr().unwrap();
        let events = receiver.subscribe();

        // Sender RtpSession — bind to ephemeral port, target the
        // receiver. Fixed SSRC so the receive side sees a stable
        // identity across the test's packet stream.
        let session_cfg = RtpSessionConfig {
            local_addr: "127.0.0.1:0".parse().unwrap(),
            remote_addr: Some(receiver_addr),
            ssrc: Some(0xCAFE_BABE),
            payload_type: 0,
            clock_rate: 8000,
            ..RtpSessionConfig::default()
        };
        let rtp_session = RtpSession::new(session_cfg).await.expect("rtp session");

        (Arc::new(Mutex::new(rtp_session)), receiver, events)
    }

    /// Drain DTMF events from the receiver until a `timeout` elapses
    /// without further frames. Returns the collected events in arrival
    /// order.
    async fn drain_dtmf(
        rx: &mut tokio::sync::broadcast::Receiver<RtpEvent>,
        idle_timeout: Duration,
    ) -> Vec<RtpEvent> {
        let mut out = Vec::new();
        loop {
            match tokio::time::timeout(idle_timeout, rx.recv()).await {
                Ok(Ok(ev)) => out.push(ev),
                _ => break,
            }
        }
        out
    }

    #[tokio::test]
    async fn start_packet_carries_e0_and_initial_duration() {
        let (session, _receiver_transport, mut rx) = pair().await;
        let tx = DtmfTransmitter::new(session.clone());
        let _handle = tx.send_digit('5', /*duration*/ 100);

        // Grab just the first DtmfEvent — the start packet must have
        // E=0 and a single-tick duration. The receiver also dedups the
        // 3× E=1 retransmits, so subsequent events represent only the
        // continuations + the (collapsed) final E=1 frame.
        let first = tokio::time::timeout(Duration::from_millis(500), rx.recv())
            .await
            .expect("receive timeout")
            .expect("recv");
        match first {
            RtpEvent::DtmfEvent {
                event,
                end_of_event,
                duration,
                ..
            } => {
                assert_eq!(event, 5, "event code maps to digit '5'");
                assert!(!end_of_event, "start packet must have E=0");
                assert_eq!(
                    duration,
                    samples_per_tick(DEFAULT_CLOCK_RATE),
                    "start packet carries one tick"
                );
            }
            other => panic!("expected start DtmfEvent, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn continuation_packets_share_timestamp_increment_duration() {
        let (session, _receiver_transport, mut rx) = pair().await;
        let tx = DtmfTransmitter::new(session.clone());
        // 100 ms tone → 5 ticks: 1 start + 3 continuations + final E=1.
        let _handle = tx.send_digit('1', 100);

        // Collect every event: receive-side dedup means the three E=1
        // retransmits arrive as a single DtmfEvent, so we expect:
        // start (E=0) + 3 continuations (E=0) + 1 dedup'd end (E=1) = 5.
        let evs = drain_dtmf(&mut rx, Duration::from_millis(150)).await;
        assert!(
            evs.len() >= 4,
            "expected at least start + continuations, got {} events",
            evs.len()
        );

        // Pull timestamps + durations from each event, asserting the
        // monotone-by-160 duration progression while the timestamp
        // stays fixed.
        let mut timestamps = HashSet::new();
        let mut durations: Vec<u16> = Vec::new();
        for ev in &evs {
            if let RtpEvent::DtmfEvent {
                duration,
                timestamp,
                ..
            } = ev
            {
                timestamps.insert(*timestamp);
                durations.push(*duration);
            }
        }
        assert_eq!(
            timestamps.len(),
            1,
            "all DTMF packets in one tone must share start timestamp, got {:?}",
            timestamps
        );
        // Durations must be strictly increasing in 160-sample steps.
        for w in durations.windows(2) {
            assert_eq!(
                w[1].saturating_sub(w[0]),
                samples_per_tick(DEFAULT_CLOCK_RATE),
                "duration must grow by one tick (160 samples) per continuation"
            );
        }
    }

    #[tokio::test]
    async fn negotiated_payload_type_and_clock_reach_the_wire() {
        // A wideband call that negotiated `122 telephone-event/16000`: the
        // events go out on 122 with durations counted at 16 kHz. A receiver
        // decoding telephone-event on 122 only sees them; one still on 101
        // would see none.
        let (session, receiver, mut rx) = pair().await;
        receiver.set_telephone_event_payload_type(Some(122));
        let tx = DtmfTransmitter::with_clock_rate(session.clone(), 16_000).with_payload_type(122);
        tx.send_digit('7', 100).await.expect("send task").unwrap();

        let evs = drain_dtmf(&mut rx, Duration::from_millis(150)).await;
        let durations: Vec<(u16, bool)> = evs
            .iter()
            .filter_map(|ev| match ev {
                RtpEvent::DtmfEvent {
                    event: 7,
                    duration,
                    end_of_event,
                    ..
                } => Some((*duration, *end_of_event)),
                _ => None,
            })
            .collect();
        assert_eq!(durations.first(), Some(&(320, false)), "{durations:?}");
        assert_eq!(durations.last(), Some(&(1600, true)), "{durations:?}");
    }

    #[tokio::test]
    async fn three_end_of_event_packets_collapse_to_one() {
        let (session, _receiver_transport, mut rx) = pair().await;
        let tx = DtmfTransmitter::new(session.clone());
        let handle = tx.send_digit('#', 60);
        let _ = handle.await.expect("send task");

        let evs = drain_dtmf(&mut rx, Duration::from_millis(150)).await;
        let end_events: Vec<&RtpEvent> = evs
            .iter()
            .filter(|ev| {
                matches!(
                    ev,
                    RtpEvent::DtmfEvent {
                        end_of_event: true,
                        ..
                    }
                )
            })
            .collect();
        assert_eq!(
            end_events.len(),
            1,
            "RFC 4733 §2.5.1.3 retransmits must dedup to one event, got {}: {:?}",
            end_events.len(),
            end_events
        );
        if let Some(RtpEvent::DtmfEvent { event, .. }) = end_events.first() {
            assert_eq!(*event, 11, "digit '#' encodes as event 11");
        }
    }

    #[tokio::test]
    async fn invalid_suffix_rejects_the_complete_sequence_before_first_packet() {
        let (session, _receiver_transport, mut rx) = pair().await;
        let tx = DtmfTransmitter::new(session);

        tx.send_sequence("1X", 100, DEFAULT_DTMF_INTER_DIGIT_MS)
            .await
            .expect_err("invalid suffix must reject the complete sequence");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), rx.recv())
                .await
                .is_err(),
            "all-or-nothing validation must schedule no prefix packet"
        );
    }

    #[tokio::test]
    async fn sequence_uses_requested_duration_and_inter_digit_quiet_interval() {
        let (session, _receiver_transport, mut rx) = pair().await;
        let tx = DtmfTransmitter::new(session);
        let receive = tokio::spawn(async move {
            let mut first_final_at = None;
            let mut second_start_at = None;
            let mut first_final_duration = None;
            while second_start_at.is_none() {
                let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                    .await
                    .expect("sequence receive deadline")
                    .expect("sequence receiver open");
                if let RtpEvent::DtmfEvent {
                    event,
                    end_of_event,
                    duration,
                    ..
                } = event
                {
                    if event == 1 && end_of_event {
                        first_final_at = Some(tokio::time::Instant::now());
                        first_final_duration = Some(duration);
                    } else if event == 2 && !end_of_event {
                        second_start_at = Some(tokio::time::Instant::now());
                    }
                }
            }
            (
                first_final_at.expect("first final event"),
                second_start_at.expect("second start event"),
                first_final_duration.expect("first final duration"),
            )
        });

        tx.send_sequence("12", 100, DEFAULT_DTMF_INTER_DIGIT_MS)
            .await
            .expect("valid sequence");
        let (first_final_at, second_start_at, first_final_duration) =
            receive.await.expect("receiver task");
        assert_eq!(first_final_duration, 800, "100 ms at an 8 kHz event clock");
        assert!(
            second_start_at.duration_since(first_final_at)
                >= Duration::from_millis(u64::from(DEFAULT_DTMF_INTER_DIGIT_MS)),
            "the next event must start only after the configured quiet interval"
        );
    }

    #[tokio::test]
    async fn non_tick_duration_is_not_truncated() {
        let (session, _receiver_transport, mut rx) = pair().await;
        let tx = DtmfTransmitter::new(session);
        tx.send_digit('3', 95)
            .await
            .expect("DTMF task")
            .expect("valid DTMF schedule");

        let events = drain_dtmf(&mut rx, Duration::from_millis(150)).await;
        let final_duration = events.into_iter().find_map(|event| match event {
            RtpEvent::DtmfEvent {
                end_of_event: true,
                duration,
                ..
            } => Some(duration),
            _ => None,
        });
        assert_eq!(final_duration, Some(760), "95 ms at an 8 kHz event clock");
    }

    #[test]
    fn sequence_validation_bounds_duration_count_and_total_schedule() {
        assert!(validate_dtmf_sequence("12#ABcd", 100, 70).is_ok());
        assert!(validate_dtmf_sequence("", 100, 70).is_err());
        assert!(validate_dtmf_sequence("1", MIN_DTMF_DURATION_MS - 1, 70).is_err());
        assert!(validate_dtmf_sequence("1", MAX_DTMF_DURATION_MS + 1, 70).is_err());
        assert!(
            validate_dtmf_sequence(&"1".repeat(MAX_DTMF_SEQUENCE_DIGITS + 1), 100, 70).is_err()
        );
        assert!(validate_dtmf_sequence(&"1".repeat(MAX_DTMF_SEQUENCE_DIGITS), 1_000, 70).is_err());
    }
}
