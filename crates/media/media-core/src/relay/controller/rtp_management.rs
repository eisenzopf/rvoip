//! RTP session management functionality
//!
//! This module handles all RTP-related operations including session management,
//! packet transmission, remote address updates, and media flow control.
//!
//! # Muting Behavior
//!
//! Audio muting is implemented by sending silence packets rather than stopping
//! RTP transmission. This approach:
//! - Maintains continuous RTP flow preventing NAT timeouts
//! - Preserves sequence numbers and timestamps
//! - Ensures compatibility with all SIP endpoints
//! - Provides instant mute/unmute without renegotiation
//!
//! When `set_audio_muted(true)` is called, subsequent audio frames are replaced
//! with silence (PCM zeros) before encoding and transmission.

use bytes::Bytes;
use std::net::SocketAddr;
use std::sync::Arc;
use tracing::{debug, info, trace, warn};

use crate::error::{Error, Result};
use crate::types::{AudioFrame, DialogId, MediaDirection};
use rvoip_rtp_core::RtpSession;

use super::{
    audio_generation::{AudioSource, AudioTransmitter, AudioTransmitterConfig},
    types::SecureKeyingState,
    DialogTxGate, MediaSessionController,
};

/// The G.711 law of an encoded payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum EncodedG711Format {
    /// μ-law (PCMU).
    MuLaw,
    /// A-law (PCMA).
    ALaw,
}

impl EncodedG711Format {
    /// The law of a negotiated codec name, if it is G.711.
    pub fn from_codec_name(name: &str) -> Option<Self> {
        if ["PCMU", "G.711-MU", "G711-MU", "G711-U"]
            .iter()
            .any(|value| name.eq_ignore_ascii_case(value))
        {
            Some(Self::MuLaw)
        } else if ["PCMA", "G.711-A", "G711-A"]
            .iter()
            .any(|value| name.eq_ignore_ascii_case(value))
        {
            Some(Self::ALaw)
        } else {
            None
        }
    }

    fn canonical_table(self) -> &'static [u8; 256] {
        use codec_core::codecs::g711::{alaw_compress, alaw_expand, ulaw_compress, ulaw_expand};
        static MU: std::sync::OnceLock<[u8; 256]> = std::sync::OnceLock::new();
        static A: std::sync::OnceLock<[u8; 256]> = std::sync::OnceLock::new();
        match self {
            Self::MuLaw => MU
                .get_or_init(|| std::array::from_fn(|byte| ulaw_compress(ulaw_expand(byte as u8)))),
            Self::ALaw => {
                A.get_or_init(|| std::array::from_fn(|byte| alaw_compress(alaw_expand(byte as u8))))
            }
        }
    }

    /// `payload` as the PCM path puts it on the wire: decoded to PCM and
    /// encoded again with this law. G.711 round-trips every code except the
    /// μ-law negative zero (0x7F, which becomes 0xFF), so this is `payload`
    /// itself unless it holds such a code, and only then a copy into
    /// `scratch`.
    pub fn canonical_payload<'a>(self, payload: &'a [u8], scratch: &'a mut Vec<u8>) -> &'a [u8] {
        let table = self.canonical_table();
        if payload
            .iter()
            .all(|byte| table[usize::from(*byte)] == *byte)
        {
            return payload;
        }
        scratch.clear();
        scratch.extend(payload.iter().map(|byte| table[usize::from(*byte)]));
        scratch
    }
}

/// An encoded G.711 sender resolved once for a dialog (codec generation,
/// RTP sender, mute and transmission state) and reused for every frame
/// while its generation fences hold.
///
/// [`Self::is_current`] is the per-frame check: the codec generation is
/// still live, the dialog's TX state has not changed since resolution
/// ([`DialogTxGate`] epoch), comfort noise is still off, and the frame's law
/// and payload type are the resolved ones. While it holds, a frame sent with
/// [`Self::try_send_now`] leaves exactly as
/// [`MediaSessionController::encode_and_send_audio`] would send the frame's
/// decoded PCM: same payload (see [`EncodedG711Format::canonical_payload`]),
/// timestamp, payload type, marker, sequence number and SRTP protection.
pub struct PreparedG711Sender {
    codec_generation: Arc<super::codec_runtime::DialogCodecRuntime>,
    gate: Arc<DialogTxGate>,
    epoch: u64,
    comfort_noise: Arc<std::sync::atomic::AtomicBool>,
    /// `None`: transmission is disabled and frames are dropped, as the PCM
    /// path drops them.
    sender: Option<rvoip_rtp_core::RtpSendHandle>,
    format: EncodedG711Format,
    payload_type: u8,
}

/// What [`PreparedG711Sender::try_send_now`] did. `None`: transmission is
/// disabled and every frame was dropped, as the PCM path drops it (and
/// returns `Ok`).
pub type G711SendNow = Option<rvoip_rtp_core::RtpSendNowReport>;

impl PreparedG711Sender {
    /// Every fence still holds for a frame of `format` and `payload_type`.
    #[inline]
    pub fn is_current(&self, format: EncodedG711Format, payload_type: u8) -> bool {
        self.gate.epoch() == self.epoch
            && self.format == format
            && self.payload_type == payload_type
            && !self
                .comfort_noise
                .load(std::sync::atomic::Ordering::Relaxed)
            && self
                .codec_generation
                .encoded_generation_live
                .load(std::sync::atomic::Ordering::Acquire)
    }

    /// The law this sender was resolved for.
    pub fn format(&self) -> EncodedG711Format {
        self.format
    }

    /// The runtime of the lane that owns the dialog's RTP socket, if any.
    pub fn media_runtime_handle(&self) -> Option<tokio::runtime::Handle> {
        self.sender.as_ref()?.media_runtime_handle()
    }

    /// Send `frames` now (see `RtpSendHandle::try_send_now`); payloads must
    /// be canonical ([`EncodedG711Format::canonical_payload`]). Frames the
    /// report defers were not consumed and go through the PCM path. A retired
    /// codec generation fails first (nothing consumed), then the RTP
    /// sender's error before anything was consumed (closed, no
    /// destination). An error for a frame that consumed its sequence number
    /// is in the report.
    pub fn try_send_now(
        &self,
        frames: &[rvoip_rtp_core::RtpFrameNow<'_>],
        batch: bool,
    ) -> Result<G711SendNow> {
        if !self
            .codec_generation
            .encoded_generation_live
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(Error::config(
                "encoded audio belongs to a retired codec generation",
            ));
        }
        let Some(sender) = self.sender.as_ref() else {
            return Ok(None);
        };
        sender
            .try_send_now(frames, batch)
            .map(Some)
            .map_err(|error| Self::rtp_send_error(&error))
    }

    /// The error the PCM path returns for an RTP send error.
    pub fn rtp_send_error(error: &rvoip_rtp_core::Error) -> Error {
        Error::config(format!("Failed to send RTP packet: {error}"))
    }
}

impl MediaSessionController {
    /// Resolve an encoded G.711 sender for `dialog_id` once (see
    /// [`PreparedG711Sender`]). `Ok(None)` where the PCM path would transform
    /// the audio (comfort noise on, muted), while DTLS-SRTP keying is not
    /// ready, where the negotiated codec is not
    /// mono 8 kHz G.711 of `format` with `payload_type`, or when the session
    /// has no send handle; the caller then takes the PCM path.
    pub fn prepare_g711_sender(
        &self,
        dialog_id: &DialogId,
        format: EncodedG711Format,
        payload_type: u8,
    ) -> Result<Option<PreparedG711Sender>> {
        if self
            .comfort_noise_enabled
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Ok(None);
        }
        // The gate epoch is read before the state it guards, so any change
        // made after this point moves the epoch and invalidates the result.
        let (gate, epoch) = {
            let entry = self
                .rtp_sessions
                .get(dialog_id)
                .ok_or_else(|| Error::session_not_found(dialog_id.as_str()))?;
            let gate = Arc::clone(&entry.value().tx_gate);
            let epoch = gate.epoch();
            (gate, epoch)
        };
        if DialogTxGate::is_retired_epoch(epoch) {
            return Err(Error::session_not_found(dialog_id.as_str()));
        }
        let codec = self
            .codec_runtimes
            .get(dialog_id)
            .ok_or_else(|| Error::session_not_found(dialog_id.as_str()))?;
        let negotiated = &codec.format;
        if negotiated.payload_type != payload_type
            || negotiated.clock_rate != 8000
            || negotiated.channels != 1
            || EncodedG711Format::from_codec_name(&negotiated.name) != Some(format)
        {
            return Ok(None);
        }
        if !codec
            .encoded_generation_live
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok(None);
        }
        let codec_generation = Arc::clone(codec.value());
        // Never nest the codec and RTP shard guards: renegotiation may take
        // those maps in the opposite order.
        drop(codec);
        let entry = self
            .rtp_sessions
            .get(dialog_id)
            .ok_or_else(|| Error::session_not_found(dialog_id.as_str()))?;
        let session = entry.value();
        if !Arc::ptr_eq(&session.tx_gate, &gate) {
            // The wrapper was replaced between the two reads.
            return Ok(None);
        }
        if session.is_muted {
            return Ok(None);
        }
        // While DTLS-SRTP keys are pending or have failed, the PCM path's
        // keying gate drops or rejects the frame; the encoded path has none.
        if session.secure_keying != SecureKeyingState::Ready {
            return Ok(None);
        }
        let sender = if session.transmission_enabled {
            let Some(sender) = session.typed_send_handle.as_ref() else {
                return Ok(None);
            };
            Some(sender.clone())
        } else {
            None
        };
        Ok(Some(PreparedG711Sender {
            codec_generation,
            gate,
            epoch,
            comfort_noise: Arc::clone(&self.comfort_noise_enabled),
            sender,
            format,
            payload_type,
        }))
    }

    /// The runtime of the lane that owns `dialog_id`'s RTP socket, without
    /// awaiting the session lock. `None` for an unknown dialog or a
    /// transport without a lane.
    pub fn media_runtime_handle(&self, dialog_id: &DialogId) -> Option<tokio::runtime::Handle> {
        self.rtp_sessions
            .get(dialog_id)?
            .typed_send_handle
            .as_ref()?
            .media_runtime_handle()
    }

    /// Apply RTP/audio direction for SIP offer/answer changes.
    pub async fn set_media_direction(
        &self,
        dialog_id: &DialogId,
        direction: MediaDirection,
    ) -> Result<()> {
        // Extract the transmitter ref + session Arc + decide the new
        // transmission state while holding the shard guard, then drop
        // the guard before any `.await`. We can't hold `get_mut`
        // across await because the DashMap shard would block other
        // dialogs.
        enum Action {
            None,
            StopExisting(AudioTransmitter),
            StartReplacement {
                existing: AudioTransmitter,
                session: Arc<tokio::sync::Mutex<RtpSession>>,
            },
        }

        // SAFETY: AudioTransmitter is not Clone. The take/restore pattern below
        // momentarily removes it from the wrapper so we can call its async
        // methods without holding the DashMap guard, then puts it back (or its
        // replacement) once we re-acquire the guard.
        let action = {
            let mut entry = self
                .rtp_sessions
                .get_mut(dialog_id)
                .ok_or_else(|| Error::session_not_found(dialog_id.as_str()))?;
            let wrapper = entry.value_mut();

            wrapper.transmission_enabled = matches!(
                direction,
                MediaDirection::SendRecv | MediaDirection::SendOnly
            );
            wrapper.tx_gate.bump();

            if !wrapper.transmission_enabled {
                match wrapper.audio_transmitter.take() {
                    Some(t) => Action::StopExisting(t),
                    None => Action::None,
                }
            } else {
                match wrapper.audio_transmitter.take() {
                    Some(t) => Action::StartReplacement {
                        existing: t,
                        session: wrapper.session.clone(),
                    },
                    None => Action::None,
                }
            }
        };

        match action {
            Action::None => {}
            Action::StopExisting(transmitter) => {
                transmitter.stop().await;
                // Don't put it back — direction is now recv-only.
            }
            Action::StartReplacement { existing, session } => {
                if existing.is_active().await {
                    // Still running — put it back.
                    if let Some(mut entry) = self.rtp_sessions.get_mut(dialog_id) {
                        entry.value_mut().audio_transmitter = Some(existing);
                    }
                } else {
                    // Replace with a freshly-started transmitter.
                    let config = AudioTransmitterConfig::default();
                    let runtime = self
                        .codec_runtimes
                        .get(dialog_id)
                        .map(|entry| Arc::clone(entry.value()))
                        .ok_or_else(|| Error::session_not_found(dialog_id.as_str()))?;
                    let mut replacement =
                        AudioTransmitter::new_with_config(session, config, runtime);
                    replacement.start().await;
                    if let Some(mut entry) = self.rtp_sessions.get_mut(dialog_id) {
                        entry.value_mut().audio_transmitter = Some(replacement);
                    }
                }
            }
        }

        self.media_directions.insert(dialog_id.clone(), direction);
        self.resync_inline_lease(dialog_id);
        info!(
            "🎚️ Applied media direction for dialog {}: {}",
            dialog_id, direction
        );
        Ok(())
    }

    /// Get RTP session for a dialog (for packet transmission). Clones
    /// the per-session Arc out of the DashMap shard; the shard guard
    /// is dropped at the end of the `map` closure.
    pub async fn get_rtp_session(
        &self,
        dialog_id: &DialogId,
    ) -> Option<Arc<tokio::sync::Mutex<RtpSession>>> {
        self.rtp_sessions
            .get(dialog_id)
            .map(|wrapper| wrapper.session.clone())
    }

    /// The transport beneath a dialog's RTP session, for an ICE pump:
    /// STUN datagrams arrive on its event bus and checks leave through
    /// [`RtpTransport::send_stun_bytes`](rvoip_rtp_core::RtpTransport::send_stun_bytes).
    /// Snapshotted under a brief lock so
    /// the pump never holds the session mutex.
    pub async fn ice_transport(
        &self,
        dialog_id: &DialogId,
    ) -> Option<std::sync::Arc<dyn rvoip_rtp_core::transport::RtpTransport>> {
        let session = self.get_rtp_session(dialog_id).await?;
        let transport = session.lock().await.transport();
        Some(transport)
    }

    /// Send RTP packet for a dialog.
    ///
    /// The default-payload path snapshots the session's lock-free
    /// `RtpSendHandle` under a brief session lock, then sends through it.
    /// Sends with an explicit payload type (every encoded audio frame) use
    /// the handle the wrapper captured at creation and never take the
    /// session mutex. Neither path holds a map shard across an await.
    pub async fn send_rtp_packet(
        &self,
        dialog_id: &DialogId,
        payload: Vec<u8>,
        timestamp: u32,
    ) -> Result<()> {
        self.send_rtp_packet_inner(dialog_id, payload, timestamp, None, false)
            .await
    }

    /// Send an RTP packet with an explicit payload type from the same codec
    /// generation that produced the encoded bytes.
    ///
    /// This prevents an in-flight frame from being relabeled if a concurrent
    /// renegotiation changes the session's default payload type between encode
    /// and enqueue.
    pub async fn send_rtp_packet_with_payload_type(
        &self,
        dialog_id: &DialogId,
        payload: Vec<u8>,
        timestamp: u32,
        payload_type: u8,
    ) -> Result<()> {
        self.send_rtp_packet_inner(dialog_id, payload, timestamp, Some(payload_type), false)
            .await
    }

    async fn send_rtp_packet_with_payload_type_and_marker(
        &self,
        dialog_id: &DialogId,
        payload: Vec<u8>,
        timestamp: u32,
        payload_type: u8,
        marker: bool,
    ) -> Result<()> {
        self.send_rtp_packet_inner(dialog_id, payload, timestamp, Some(payload_type), marker)
            .await
    }

    async fn send_rtp_packet_inner(
        &self,
        dialog_id: &DialogId,
        payload: Vec<u8>,
        timestamp: u32,
        payload_type: Option<u8>,
        marker: bool,
    ) -> Result<()> {
        let payload_len = payload.len();
        let (mut send_handle, rtp_session) = {
            let wrapper = self
                .rtp_sessions
                .get(dialog_id)
                .ok_or_else(|| Error::session_not_found(dialog_id.as_str()))?;
            match (payload_type, wrapper.typed_send_handle.as_ref()) {
                (Some(_), Some(handle)) => (Some(handle.clone()), None),
                // The default payload type can change through the public RTP
                // session API, so resolve it from the session itself rather
                // than from the handle's construction-time snapshot.
                _ => (None, Some(wrapper.session.clone())),
            }
        };
        if let Some(rtp_session) = rtp_session.as_ref() {
            send_handle = rtp_session.lock().await.send_handle();
        }

        let payload_bytes = Bytes::from(payload);
        if let Some(handle) = send_handle {
            let result = if let Some(payload_type) = payload_type {
                handle
                    .send_packet_with_pt(timestamp, payload_bytes, marker, payload_type)
                    .await
            } else {
                handle.send_packet(timestamp, payload_bytes, marker).await
            };
            result.map_err(|e| Error::config(format!("Failed to send RTP packet: {}", e)))?;
        } else {
            // Fallback: session has no scheduler (shouldn't happen in
            // production; see RtpSession::new). Lock and call send_packet
            // through the legacy path.
            let rtp_session = rtp_session
                .as_ref()
                .ok_or_else(|| Error::session_not_found(dialog_id.as_str()))?;
            let session = rtp_session.lock().await;
            let result = if let Some(payload_type) = payload_type {
                session
                    .send_packet_with_pt(timestamp, payload_bytes, marker, payload_type)
                    .await
            } else {
                session.send_packet(timestamp, payload_bytes, marker).await
            };
            result.map_err(|e| Error::config(format!("Failed to send RTP packet: {}", e)))?;
        }

        trace!(
            "📤 Sent RTP packet for dialog: {} (timestamp: {}, payload: {} bytes)",
            dialog_id,
            timestamp,
            payload_len
        );
        Ok(())
    }

    /// Send a DTMF digit per RFC 4733 §2.5.
    ///
    /// Spawns a `DtmfTransmitter` task that emits the full packet
    /// schedule — start (E=0, marker=1) + 20 ms continuations
    /// (incrementing duration, fixed timestamp) + three E=1
    /// retransmits (RFC 4733 §2.5.1.3). The receive-side dedup at
    /// `rtp-core::transport::udp` collapses the three retransmits
    /// into one logical digit downstream.
    ///
    /// Fire-and-forget: the spawned task is dropped, so the caller
    /// returns as soon as the schedule is armed — critical for
    /// softphone UX where a key-down handler should not block on the
    /// full tone duration.
    ///
    /// Invalid digits and out-of-range durations are rejected before the RTP
    /// session is resolved or a transmitter task is spawned.
    pub async fn send_dtmf_packet(
        &self,
        dialog_id: &DialogId,
        digit: char,
        duration_ms: u32,
    ) -> Result<()> {
        use super::dtmf_transmitter::{validate_dtmf_sequence, DtmfTransmitter};

        let mut encoded = [0u8; 4];
        let encoded_digit = digit.encode_utf8(&mut encoded);
        validate_dtmf_sequence(encoded_digit, duration_ms, 0)?;

        let rtp_session = self
            .get_rtp_session(dialog_id)
            .await
            .ok_or_else(|| Error::session_not_found(dialog_id.as_str()))?;

        let transmitter =
            DtmfTransmitter::with_clock_rate(rtp_session, self.negotiated_clock_rate(dialog_id))
                .with_payload_type(self.telephone_event_send_payload_type(dialog_id));
        let _handle = transmitter.send_digit(digit, duration_ms);
        // Drop the handle — fire-and-forget. The schedule runs to
        // completion in the background and logs any wire-level send
        // failures via the transmitter's tracing instrumentation.
        info!(
            "☎️  RFC 4733 DTMF '{}' scheduled (duration={}ms) for dialog {}",
            digit, duration_ms, dialog_id
        );
        Ok(())
    }

    /// The RTP clock rate this dialog negotiated, or 8000 if it has none.
    ///
    /// RFC 4733 events share the audio stream's SSRC and therefore its
    /// timestamp clock, so a wideband session's tone durations are counted at
    /// 16 kHz. Reading it from the codec runtime rather than assuming keeps
    /// AMR-WB's tones the length they claim to be.
    fn negotiated_clock_rate(&self, dialog_id: &DialogId) -> u32 {
        self.codec_runtimes
            .get(dialog_id)
            .map_or(8_000, |entry| entry.value().format.clock_rate)
    }

    /// The payload type this dialog sends RFC 4733 events on: the negotiated
    /// telephone-event format's ([`MediaConfig::with_telephone_event`]),
    /// else 101 by convention.
    ///
    /// [`MediaConfig::with_telephone_event`]: super::MediaConfig::with_telephone_event
    fn telephone_event_send_payload_type(&self, dialog_id: &DialogId) -> u8 {
        self.sessions
            .get(dialog_id)
            .and_then(|entry| entry.value().config.telephone_event())
            .map_or(101, |format| format.payload_type)
    }

    /// Send a bounded RFC 4733 sequence with non-overlapping tones.
    ///
    /// Validation covers the complete sequence before the RTP session is
    /// resolved or any transmitter task is started. The returned future
    /// completes only after every tone and inter-digit quiet interval has
    /// drained, giving call-control code an exact success/failure boundary.
    pub async fn send_dtmf_sequence_packets(
        &self,
        dialog_id: &DialogId,
        digits: &str,
        duration_ms: u32,
        inter_digit_ms: u32,
    ) -> Result<()> {
        use super::dtmf_transmitter::{validate_dtmf_sequence, DtmfTransmitter};

        validate_dtmf_sequence(digits, duration_ms, inter_digit_ms)?;
        let rtp_session = self
            .get_rtp_session(dialog_id)
            .await
            .ok_or_else(|| Error::session_not_found(dialog_id.as_str()))?;
        DtmfTransmitter::with_clock_rate(rtp_session, self.negotiated_clock_rate(dialog_id))
            .with_payload_type(self.telephone_event_send_payload_type(dialog_id))
            .send_sequence(digits, duration_ms, inter_digit_ms)
            .await
    }

    /// Update remote address for RTP session
    pub async fn update_rtp_remote_addr(
        &self,
        dialog_id: &DialogId,
        remote_addr: SocketAddr,
    ) -> Result<()> {
        let rtp_session = self
            .get_rtp_session(dialog_id)
            .await
            .ok_or_else(|| Error::session_not_found(dialog_id.as_str()))?;

        let mut session = rtp_session.lock().await;
        session.set_remote_addr(remote_addr).await;

        // Update wrapper info (DashMap shard guard is synchronous,
        // no .await held).
        if let Some(mut entry) = self.rtp_sessions.get_mut(dialog_id) {
            entry.value_mut().remote_addr = Some(remote_addr);
        }

        info!(
            "✅ Updated RTP remote address for dialog: {} -> {}",
            dialog_id, remote_addr
        );
        Ok(())
    }

    /// Set remote address and start audio transmission (called when call is established)
    pub async fn establish_media_flow(
        &self,
        dialog_id: &DialogId,
        remote_addr: SocketAddr,
    ) -> Result<()> {
        info!(
            "🔗 Establishing media flow for dialog: {} -> {}",
            dialog_id, remote_addr
        );

        // Update remote address
        self.update_rtp_remote_addr(dialog_id, remote_addr).await?;

        // Start audio transmission in pass-through mode by default
        self.start_audio_transmission(dialog_id).await?;

        info!("✅ Media flow established for dialog: {}", dialog_id);
        Ok(())
    }

    /// Terminate media flow (called when call ends)
    pub async fn terminate_media_flow(&self, dialog_id: &DialogId) -> Result<()> {
        info!("🛑 Terminating media flow for dialog: {}", dialog_id);

        // Stop audio transmission
        self.stop_audio_transmission(dialog_id).await?;

        // Clean up advanced processors if they exist
        if self.advanced_processors.remove(dialog_id).is_some() {
            info!(
                "🧹 Cleaned up advanced processors for dialog: {}",
                dialog_id
            );
        }

        info!("✅ Media flow terminated for dialog: {}", dialog_id);
        Ok(())
    }

    /// Start audio transmission for a dialog with default configuration (pass-through mode)
    pub async fn start_audio_transmission(&self, dialog_id: &DialogId) -> Result<()> {
        self.enable_pass_through_transmission(dialog_id).await
    }

    /// Start audio transmission for a dialog with tone generation (for backward compatibility)
    pub async fn start_audio_transmission_with_tone(&self, dialog_id: &DialogId) -> Result<()> {
        let config = AudioTransmitterConfig {
            source: AudioSource::Tone {
                frequency: 440.0,
                amplitude: 0.5,
            },
            ..Default::default()
        };
        self.start_audio_transmission_with_config(dialog_id, config)
            .await
    }

    /// Start audio transmission for a dialog with custom configuration
    pub async fn start_audio_transmission_with_config(
        &self,
        dialog_id: &DialogId,
        config: AudioTransmitterConfig,
    ) -> Result<()> {
        info!("🎵 Starting audio transmission for dialog: {}", dialog_id);

        if matches!(config.source, AudioSource::PassThrough) {
            return self.enable_pass_through_transmission(dialog_id).await;
        }

        // Snapshot the per-session Arc + check the already-started
        // guard inside the shard guard, drop the guard, then build &
        // start the transmitter outside the lock.
        let (session_arc, codec_runtime) = {
            let entry = self
                .rtp_sessions
                .get(dialog_id)
                .ok_or_else(|| Error::session_not_found(dialog_id.as_str()))?;
            let wrapper = entry.value();
            if wrapper.transmission_enabled && wrapper.audio_transmitter.is_some() {
                return Ok(()); // Already started
            }
            let runtime = self
                .codec_runtimes
                .get(dialog_id)
                .map(|entry| Arc::clone(entry.value()))
                .ok_or_else(|| Error::session_not_found(dialog_id.as_str()))?;
            (wrapper.session.clone(), runtime)
        };

        let mut audio_transmitter =
            AudioTransmitter::new_with_config(session_arc, config, codec_runtime);
        audio_transmitter.start().await;

        // Re-acquire the shard guard to install the transmitter.
        if let Some(mut entry) = self.rtp_sessions.get_mut(dialog_id) {
            let wrapper = entry.value_mut();
            wrapper.audio_transmitter = Some(audio_transmitter);
            wrapper.transmission_enabled = true;
            wrapper.tx_gate.bump();
        }

        info!("✅ Audio transmission started for dialog: {}", dialog_id);
        Ok(())
    }

    /// Enable pass-through mode without starting a background audio generation task.
    ///
    /// Pass-through means the RTP session is ready for externally supplied frames,
    /// not that media-core should synthesize periodic silence. Creating a 20ms
    /// timer task for every default pass-through call was a major high-CPS
    /// bottleneck.
    async fn enable_pass_through_transmission(&self, dialog_id: &DialogId) -> Result<()> {
        let existing = {
            let mut entry = self
                .rtp_sessions
                .get_mut(dialog_id)
                .ok_or_else(|| Error::session_not_found(dialog_id.as_str()))?;
            let wrapper = entry.value_mut();
            wrapper.transmission_enabled = true;
            wrapper.tx_gate.bump();
            wrapper.audio_transmitter.take()
        };

        if let Some(transmitter) = existing {
            transmitter.stop().await;
        }

        debug!(
            "✅ Pass-through enabled for dialog {} without background TX task",
            dialog_id
        );
        Ok(())
    }

    /// Stop audio transmission for a dialog
    pub async fn stop_audio_transmission(&self, dialog_id: &DialogId) -> Result<()> {
        info!("🛑 Stopping audio transmission for dialog: {}", dialog_id);

        // Take the transmitter out of the wrapper while we hold the
        // shard guard; stop it outside the lock so the async stop
        // doesn't serialise other dialogs.
        let transmitter = {
            let mut entry = self
                .rtp_sessions
                .get_mut(dialog_id)
                .ok_or_else(|| Error::session_not_found(dialog_id.as_str()))?;
            let wrapper = entry.value_mut();
            wrapper.transmission_enabled = false;
            wrapper.tx_gate.bump();
            wrapper.audio_transmitter.take()
        };

        if let Some(transmitter) = transmitter {
            transmitter.stop().await;
        }

        info!("✅ Audio transmission stopped for dialog: {}", dialog_id);
        Ok(())
    }

    /// Set audio muted state for a dialog (send silence when muted)
    ///
    /// When muted, the RTP stream continues but audio frames are replaced with
    /// silence before encoding. This maintains RTP flow and prevents issues with
    /// NAT traversal, session timers, and remote endpoint timeout detection.
    ///
    /// # Arguments
    ///
    /// * `dialog_id` - The dialog/session to mute or unmute
    /// * `muted` - `true` to mute (send silence), `false` to unmute (send actual audio)
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` if the mute state was successfully updated, or an error if
    /// the dialog was not found.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use rvoip_media_core::relay::controller::MediaSessionController;
    /// # use rvoip_media_core::types::DialogId;
    /// # async fn example(controller: &MediaSessionController) -> Result<(), Box<dyn std::error::Error>> {
    /// let dialog_id = DialogId::new("call-123");
    ///
    /// // Mute the microphone (start sending silence)
    /// controller.set_audio_muted(&dialog_id, true).await?;
    ///
    /// // Later, unmute to resume normal audio
    /// controller.set_audio_muted(&dialog_id, false).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn set_audio_muted(&self, dialog_id: &DialogId, muted: bool) -> Result<()> {
        info!("🔇 Setting audio muted={} for dialog: {}", muted, dialog_id);

        let mut entry = self
            .rtp_sessions
            .get_mut(dialog_id)
            .ok_or_else(|| Error::session_not_found(dialog_id.as_str()))?;
        entry.value_mut().is_muted = muted;
        entry.value().tx_gate.bump();
        drop(entry);

        info!("✅ Audio muted={} set for dialog: {}", muted, dialog_id);
        Ok(())
    }

    /// Check if audio transmission is active for a dialog. AudioTransmitter
    /// is not Clone, so we can't extract it; instead we check
    /// `transmission_enabled` (a cheap bool) while holding the shard
    /// guard, then drop the guard before awaiting `is_active`. The
    /// `is_active` query goes through the transmitter's own internal
    /// atomic, so we approximate via the wrapper flag — which is the
    /// authoritative session-level signal anyway.
    pub async fn is_audio_transmission_active(&self, dialog_id: &DialogId) -> bool {
        self.rtp_sessions
            .get(dialog_id)
            .map(|r| {
                let w = r.value();
                w.transmission_enabled && w.audio_transmitter.is_some()
            })
            .unwrap_or(false)
    }

    /// Ask the peer of this dialog to change the codec mode it sends.
    ///
    /// For AMR this stamps a CMR on the next outgoing payload; for codecs with
    /// no such mechanism it is a no-op. Returns `false` when the dialog has no
    /// codec runtime (no media negotiated yet).
    pub async fn request_peer_codec_mode(&self, dialog_id: &DialogId, mode_index: u8) -> bool {
        let Some(runtime) = self
            .codec_runtimes
            .get(dialog_id)
            .map(|entry| Arc::clone(entry.value()))
        else {
            return false;
        };
        runtime.request_peer_mode(mode_index).await;
        true
    }

    /// The codec mode of the last speech frame decoded from this dialog's
    /// peer — how a caller confirms a requested change took effect on the
    /// wire. `None` when the dialog has no codec runtime or the codec does not
    /// track a mode (everything but AMR).
    pub async fn peer_codec_mode(&self, dialog_id: &DialogId) -> Option<u8> {
        let runtime = self
            .codec_runtimes
            .get(dialog_id)
            .map(|entry| Arc::clone(entry.value()))?;
        runtime.last_decoded_mode().await
    }

    /// Set custom audio samples for transmission. The transmitter is
    /// not Clone; we take it out of the wrapper, drop the shard
    /// guard, run the async setter, then put it back.
    pub async fn set_custom_audio(
        &self,
        dialog_id: &DialogId,
        samples: Vec<u8>,
        repeat: bool,
    ) -> Result<()> {
        info!(
            "🎵 Setting custom audio for dialog: {} ({} samples, repeat: {})",
            dialog_id,
            samples.len(),
            repeat
        );

        let transmitter = {
            let mut entry = self
                .rtp_sessions
                .get_mut(dialog_id)
                .ok_or_else(|| Error::session_not_found(dialog_id.as_str()))?;
            entry.value_mut().audio_transmitter.take()
        };

        match transmitter {
            Some(t) => {
                t.set_custom_audio(samples, repeat).await;
                if let Some(mut entry) = self.rtp_sessions.get_mut(dialog_id) {
                    entry.value_mut().audio_transmitter = Some(t);
                }
                info!("✅ Custom audio set for dialog: {}", dialog_id);
                Ok(())
            }
            None => {
                self.start_audio_transmission_with_custom_audio(dialog_id, samples, repeat)
                    .await
            }
        }
    }

    /// Set tone generation parameters for a dialog
    pub async fn set_tone_generation(
        &self,
        dialog_id: &DialogId,
        frequency: f64,
        amplitude: f64,
    ) -> Result<()> {
        info!(
            "🎵 Setting tone generation for dialog: {} ({}Hz, amplitude: {})",
            dialog_id, frequency, amplitude
        );

        let transmitter = {
            let mut entry = self
                .rtp_sessions
                .get_mut(dialog_id)
                .ok_or_else(|| Error::session_not_found(dialog_id.as_str()))?;
            entry.value_mut().audio_transmitter.take()
        };

        match transmitter {
            Some(t) => {
                t.set_tone(frequency, amplitude).await;
                if let Some(mut entry) = self.rtp_sessions.get_mut(dialog_id) {
                    entry.value_mut().audio_transmitter = Some(t);
                }
                info!("✅ Tone generation set for dialog: {}", dialog_id);
                Ok(())
            }
            None => {
                let config = AudioTransmitterConfig {
                    source: AudioSource::Tone {
                        frequency,
                        amplitude,
                    },
                    ..Default::default()
                };
                self.start_audio_transmission_with_config(dialog_id, config)
                    .await
            }
        }
    }

    /// Set an arbitrary [`AudioSource`] on the running transmitter for this
    /// dialog. Used by session-core early-media flows to swap silence
    /// for a caller-chosen ringback tone / hold announcement after
    /// `start_audio_transmission_with_config` has already established the
    /// transmitter.
    ///
    /// Errors if no transmitter is active for the dialog — call
    /// [`start_audio_transmission`](Self::start_audio_transmission) or
    /// [`establish_media_flow`](Self::establish_media_flow) first.
    pub async fn set_audio_source(&self, dialog_id: &DialogId, source: AudioSource) -> Result<()> {
        info!("🎵 Setting audio source for dialog: {}", dialog_id);

        if matches!(source, AudioSource::PassThrough) {
            return self.enable_pass_through_transmission(dialog_id).await;
        }

        let transmitter = {
            let mut entry = self
                .rtp_sessions
                .get_mut(dialog_id)
                .ok_or_else(|| Error::session_not_found(dialog_id.as_str()))?;
            entry.value_mut().audio_transmitter.take()
        };

        match transmitter {
            Some(t) => {
                t.set_audio_source(source).await;
                if let Some(mut entry) = self.rtp_sessions.get_mut(dialog_id) {
                    entry.value_mut().audio_transmitter = Some(t);
                }
                debug!("✅ Audio source updated for dialog: {}", dialog_id);
                Ok(())
            }
            None => {
                let config = AudioTransmitterConfig {
                    source,
                    ..Default::default()
                };
                self.start_audio_transmission_with_config(dialog_id, config)
                    .await
            }
        }
    }

    /// Enable pass-through mode for a dialog (no audio generation)
    pub async fn set_pass_through_mode(&self, dialog_id: &DialogId) -> Result<()> {
        info!("🔄 Setting pass-through mode for dialog: {}", dialog_id);
        self.enable_pass_through_transmission(dialog_id).await?;
        info!("✅ Pass-through mode enabled for dialog: {}", dialog_id);
        Ok(())
    }

    /// Start audio transmission with custom audio samples
    pub async fn start_audio_transmission_with_custom_audio(
        &self,
        dialog_id: &DialogId,
        samples: Vec<u8>,
        repeat: bool,
    ) -> Result<()> {
        let config = AudioTransmitterConfig {
            source: AudioSource::CustomSamples { samples, repeat },
            ..Default::default()
        };
        self.start_audio_transmission_with_config(dialog_id, config)
            .await
    }

    /// Encode and send audio frame (for session-core to delegate encoding)
    ///
    /// This method accepts raw PCM audio, encodes it using the configured codec,
    /// and sends it via RTP. If the session is muted, the audio samples are replaced
    /// with silence before encoding to maintain continuous RTP flow.
    ///
    /// # Arguments
    ///
    /// * `dialog_id` - The dialog/session to send audio for
    /// * `pcm_samples` - Raw 16-bit PCM audio samples
    /// * `timestamp` - RTP timestamp for the audio frame
    ///
    /// # Behavior
    ///
    /// - If `transmission_enabled` is false, the frame is dropped entirely
    /// - If `is_muted` is true, the PCM samples are replaced with zeros (silence)
    /// - The (possibly silenced) audio is then encoded according to the session's codec
    /// - The encoded packet is sent via RTP
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use rvoip_media_core::relay::controller::MediaSessionController;
    /// # use rvoip_media_core::types::DialogId;
    /// # async fn example(controller: &MediaSessionController) -> Result<(), Box<dyn std::error::Error>> {
    /// let dialog_id = DialogId::new("call-123");
    /// let audio_samples = vec![0i16; 160]; // 20ms of audio at 8kHz
    /// let timestamp = 12345u32;
    ///
    /// // This will send silence if muted, or the actual audio if not muted
    /// controller.encode_and_send_audio_frame(&dialog_id, audio_samples, timestamp).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn encode_and_send_audio_frame(
        &self,
        dialog_id: &DialogId,
        pcm_samples: Vec<i16>,
        timestamp: u32,
    ) -> Result<()> {
        let runtime = self
            .codec_runtimes
            .get(dialog_id)
            .map(|entry| entry.value().clone())
            .ok_or_else(|| Error::session_not_found(dialog_id.as_str()))?;
        self.encode_and_send_audio(
            dialog_id,
            AudioFrame::new(
                pcm_samples,
                runtime.format.clock_rate,
                runtime.format.channels,
                timestamp,
            ),
        )
        .await
    }

    /// Encode and send a PCM frame without discarding its negotiated sample
    /// rate or channel shape.
    pub async fn encode_and_send_audio(
        &self,
        dialog_id: &DialogId,
        audio_frame: AudioFrame,
    ) -> Result<()> {
        info!(
            "🎯 encode_and_send_audio_frame called for dialog: {} with {} samples",
            dialog_id,
            audio_frame.samples.len()
        );

        // Check if transmission is enabled and if audio is muted.
        // DashMap shard guard is held only for the synchronous bool
        // reads + dropped via the `map` closure.
        let (is_muted, is_enabled, keying) = self
            .rtp_sessions
            .get(dialog_id)
            .map(|r| {
                let w = r.value();
                info!(
                    "✅ Found RTP session for dialog: {}, muted={}, enabled={}",
                    dialog_id, w.is_muted, w.transmission_enabled
                );
                (w.is_muted, w.transmission_enabled, w.secure_keying.clone())
            })
            .unwrap_or_else(|| {
                warn!(
                    "⚠️ No RTP session found for dialog: {} - using defaults",
                    dialog_id
                );
                (false, true, SecureKeyingState::Ready)
            });

        match keying {
            SecureKeyingState::Ready => {}
            SecureKeyingState::Pending => {
                // DTLS-SRTP keys are still being agreed. The transport would
                // refuse the packet; a real-time frame is worthless by the
                // time keys exist, so drop it and keep the caller running.
                trace!(
                    "Dropping outbound audio for dialog {} until its DTLS-SRTP keys are installed",
                    dialog_id
                );
                return Ok(());
            }
            SecureKeyingState::Failed(reason) => {
                return Err(Error::config(format!(
                    "media keying failed for dialog {dialog_id}; no audio can be sent: {reason}"
                )));
            }
        }

        if !is_enabled {
            // Transmission is disabled, don't send anything
            info!(
                "🔇 Audio transmission disabled for dialog: {}, dropping frame",
                dialog_id
            );
            return Ok(());
        }

        // Replace with silence if muted
        let audio_frame = if is_muted {
            debug!("🔇 Audio muted for dialog: {}, sending silence", dialog_id);
            AudioFrame::new(
                vec![0i16; audio_frame.samples.len()],
                audio_frame.sample_rate,
                audio_frame.channels,
                audio_frame.timestamp,
            )
        } else {
            audio_frame
        };

        let codec_runtime = self
            .codec_runtimes
            .get(dialog_id)
            .map(|entry| entry.value().clone())
            .ok_or_else(|| Error::session_not_found(dialog_id.as_str()))?;

        // Sprint 3.6 C1 follow-up — RFC 3389 Comfort Noise gating.
        // When CN is enabled at the controller level and the codec can
        // carry a foreign payload type at all, run the per-dialog VAD
        // over the outgoing PCM frame and decide whether to send the
        // audio normally, suppress it (a recent CN packet already
        // covers this silence run), or emit one PT 13 CN packet now
        // and then suppress.
        if crate::relay::controller::cn_gate::supports_rfc3389_comfort_noise(
            &codec_runtime.format.name,
        ) && self
            .comfort_noise_enabled
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            // Build (or retrieve) the per-dialog gate. The gate's
            // CnTransmitter shares this dialog's RtpSession arc so PT
            // 13 packets ride the existing SSRC + timestamp cursor.
            let gate_arc = if let Some(existing) = self.cn_gate_state.get(dialog_id) {
                existing.value().clone()
            } else {
                let session_arc = self
                    .rtp_sessions
                    .get(dialog_id)
                    .map(|w| w.value().session.clone())
                    .ok_or_else(|| Error::session_not_found(dialog_id.as_str()))?;
                let gate = crate::relay::controller::cn_gate::CnGate::new(session_arc)?;
                let gate_arc = Arc::new(tokio::sync::Mutex::new(gate));
                self.cn_gate_state
                    .insert(dialog_id.clone(), gate_arc.clone());
                gate_arc
            };

            let decision = {
                let mut gate = gate_arc.lock().await;
                gate.process_frame(&audio_frame)
            };
            use crate::relay::controller::cn_gate::CnGateDecision;
            match decision {
                CnGateDecision::SendAudio => {
                    // Fall through to normal encode-and-send.
                }
                CnGateDecision::SuppressAudio => {
                    debug!(
                        "RFC 3389 CN gate: suppressing audio for dialog {} (silence ongoing)",
                        dialog_id
                    );
                    return Ok(());
                }
                CnGateDecision::EmitCnThenSuppress { level } => {
                    debug!(
                        "RFC 3389 CN gate: emitting CN packet for dialog {} (level={} -dBov)",
                        dialog_id, level
                    );
                    let gate = gate_arc.lock().await;
                    if let Err(e) = gate.emit_cn_now(level).await {
                        warn!(
                            "RFC 3389 CN gate: emit_cn_now failed for dialog {}: {}",
                            dialog_id, e
                        );
                    }
                    return Ok(());
                }
            }
        }

        let codec_payload_type = codec_runtime.format.payload_type;
        let encoded_packets = codec_runtime.encode_packets(&audio_frame).await?;

        // G.729 Annex-B may suppress no-data intervals or split one PCM block
        // at a SID/talkspurt boundary. Each emitted packet already carries the
        // timestamp of its oldest codec frame; an empty list means DTX and
        // intentionally sends no empty RTP payload.
        for packet in encoded_packets {
            let marker = packet.marker;
            let timestamp = packet.timestamp;
            info!(
                "📡 About to send RTP packet for dialog: {} with {} bytes payload",
                dialog_id,
                packet.payload.len()
            );
            self.send_rtp_packet_with_payload_type_and_marker(
                dialog_id,
                packet.payload,
                timestamp,
                codec_payload_type,
                marker,
            )
            .await?;

            info!(
                "✅ Encoded and sent audio frame for dialog: {} (codec PT: {}, timestamp: {})",
                dialog_id, codec_payload_type, timestamp
            );
        }
        Ok(())
    }
}
