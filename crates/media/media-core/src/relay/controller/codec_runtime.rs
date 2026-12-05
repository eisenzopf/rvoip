//! Per-dialog codec selection and state.
//!
//! RTP payload numbers are negotiated per dialog.  Keeping the complete codec
//! identity beside the encoder/decoder prevents dynamic payloads from silently
//! falling back to PCMU and lets a re-INVITE replace codec state atomically.

use tokio::sync::Mutex;

#[cfg(any(feature = "amr-nb", feature = "amr-wb"))]
use crate::codec::audio::amr::AmrAdapter;
use crate::codec::audio::common::AudioCodec;
use crate::codec::audio::G711Codec;
#[cfg(feature = "g729")]
use crate::codec::audio::{G729Annexes, G729Codec, G729Config};
#[cfg(feature = "opus")]
use crate::codec::audio::{OpusCodec, OpusConfig};
use crate::error::{CodecError, Error, Result};
use crate::types::AudioFrame;
#[cfg(any(feature = "g729", feature = "opus"))]
use crate::types::SampleRate;

use super::types::{
    MediaConfig, NegotiatedAudioCodec, AMR_AUTO_CMR_PARAMETER, AMR_DTX_PARAMETER,
    AUDIO_CHANNELS_PARAMETER, NEGOTIATED_FMTP_PARAMETER, RTP_CLOCK_RATE_PARAMETER,
    RTP_PAYLOAD_TYPE_PARAMETER,
};

fn parse_parameter<T>(config: &MediaConfig, key: &str) -> Result<Option<T>>
where
    T: std::str::FromStr,
{
    config
        .parameters
        .get(key)
        .map(|value| {
            value.parse::<T>().map_err(|_| {
                Error::Codec(CodecError::InvalidParameters {
                    details: format!("invalid {key} value: {value}"),
                })
            })
        })
        .transpose()
}

pub(super) fn normalized_codec_name(name: &str) -> String {
    name.chars()
        .filter(|character| !matches!(character, '.' | '-' | '_' | ' '))
        .map(|character| character.to_ascii_uppercase())
        .collect()
}

/// Resolve and validate the exact codec identity before any media state is
/// allocated or mutated.
pub(super) fn resolve_codec(config: &MediaConfig) -> Result<NegotiatedAudioCodec> {
    let requested = config.preferred_codec.as_deref().unwrap_or("PCMU");
    let normalized = normalized_codec_name(requested);
    let supplied_payload_type = parse_parameter::<u8>(config, RTP_PAYLOAD_TYPE_PARAMETER)?;
    let supplied_clock_rate = parse_parameter::<u32>(config, RTP_CLOCK_RATE_PARAMETER)?;
    let supplied_channels = parse_parameter::<u8>(config, AUDIO_CHANNELS_PARAMETER)?;

    let (name, default_payload_type, default_clock_rate, default_channels) =
        match normalized.as_str() {
            "PCMU" | "G711MU" | "G711U" => ("PCMU", 0, 8_000, 1),
            "PCMA" | "G711A" => ("PCMA", 8, 8_000, 1),
            "G722" => {
                return Err(Error::unsupported_codec(
                    "G.722 (encoder/decoder is not implemented)",
                ));
            }
            "G729" | "G729A" | "G729BA" | "G729AB" => {
                #[cfg(not(feature = "g729"))]
                return Err(Error::unsupported_codec(
                    "G.729 (enable the `g729` feature)",
                ));
                #[cfg(feature = "g729")]
                (requested, 18, 8_000, 1)
            }
            "OPUS" => {
                #[cfg(not(feature = "opus"))]
                return Err(Error::unsupported_codec("Opus (enable the `opus` feature)"));
                #[cfg(feature = "opus")]
                ("opus", 111, 48_000, 2)
            }
            // The canonical SDP names, which are what every layer below this
            // compares against -- not the normalised forms this match arm
            // reads. AMR has no static payload type, so the defaults here are
            // only a fallback for a caller that supplied none; a real session
            // always carries the negotiated one.
            "AMR" => {
                #[cfg(not(feature = "amr-nb"))]
                return Err(Error::unsupported_codec(
                    "AMR (enable the `amr-nb` feature)",
                ));
                #[cfg(feature = "amr-nb")]
                ("AMR", 96, 8_000, 1)
            }
            "AMRWB" => {
                #[cfg(not(feature = "amr-wb"))]
                return Err(Error::unsupported_codec(
                    "AMR-WB (enable the `amr-wb` feature)",
                ));
                #[cfg(feature = "amr-wb")]
                ("AMR-WB", 97, 16_000, 1)
            }
            _ => return Err(Error::unsupported_codec(requested)),
        };

    let codec = NegotiatedAudioCodec {
        name: name.to_string(),
        payload_type: supplied_payload_type.unwrap_or(default_payload_type),
        clock_rate: supplied_clock_rate.unwrap_or(default_clock_rate),
        channels: supplied_channels.unwrap_or(default_channels),
        fmtp: config.parameters.get(NEGOTIATED_FMTP_PARAMETER).cloned(),
        dtx: config
            .parameters
            .get(AMR_DTX_PARAMETER)
            .is_some_and(|value| value.eq_ignore_ascii_case("true")),
        auto_cmr: config
            .parameters
            .get(AMR_AUTO_CMR_PARAMETER)
            .is_some_and(|value| value.eq_ignore_ascii_case("true")),
    };
    validate_codec_shape(&codec)?;
    Ok(codec)
}

/// Frame-blocks between automatic codec mode requests: five seconds at the
/// 20 ms AMR frame-block. Long enough that a request is evidence about the
/// stream rather than about one packet.
#[cfg(any(feature = "amr-nb", feature = "amr-wb"))]
const AUTO_CMR_INTERVAL_FRAMES: u32 = 250;

/// Whether a canonical codec name is one of the two AMR encodings.
fn is_amr(name: &str) -> bool {
    name.eq_ignore_ascii_case("AMR") || name.eq_ignore_ascii_case("AMR-WB")
}

/// G.711 at 16 kHz on a dynamic payload type. The codec is the same per
/// sample; only the rate (and so the RTP clock) doubles.
fn is_wideband_g711(codec: &NegotiatedAudioCodec) -> bool {
    (codec.name.eq_ignore_ascii_case("PCMU") || codec.name.eq_ignore_ascii_case("PCMA"))
        && codec.clock_rate == 16_000
        && (96..=127).contains(&codec.payload_type)
}

fn validate_codec_shape(codec: &NegotiatedAudioCodec) -> Result<()> {
    if codec.payload_type > 127 {
        return Err(CodecError::InvalidParameters {
            details: format!("RTP payload type {} is outside 0..=127", codec.payload_type),
        }
        .into());
    }
    if codec.channels == 0 {
        return Err(CodecError::InvalidParameters {
            details: "audio channel count must be at least one".to_string(),
        }
        .into());
    }

    if codec.name.eq_ignore_ascii_case("opus") {
        if codec.payload_type < 96 {
            return Err(CodecError::InvalidParameters {
                details: format!(
                    "Opus requires a negotiated dynamic RTP payload type, got {}",
                    codec.payload_type
                ),
            }
            .into());
        }
        if codec.clock_rate != 48_000 || !matches!(codec.channels, 1 | 2) {
            return Err(CodecError::InvalidParameters {
                details: format!(
                    "Opus RTP requires 48000Hz and one or two channels, got {}Hz/{}ch",
                    codec.clock_rate, codec.channels
                ),
            }
            .into());
        }
    } else if is_wideband_g711(codec) {
        // G.711 sampled at 16 kHz on a dynamic payload type (e.g.
        // `121 PCMU/16000`). Like AMR-WB, it must not reach the 8 kHz
        // catch-all below. Any dynamic payload type will do, 101 included.
        if codec.channels != 1 {
            return Err(CodecError::InvalidParameters {
                details: format!(
                    "wideband {} requires mono, got {}ch",
                    codec.name, codec.channels
                ),
            }
            .into());
        }
    } else if codec.name.eq_ignore_ascii_case("PCMU") && codec.payload_type != 0 {
        return Err(CodecError::InvalidParameters {
            details: format!(
                "PCMU requires static RTP payload type 0, got {}",
                codec.payload_type
            ),
        }
        .into());
    } else if codec.name.eq_ignore_ascii_case("PCMA") && codec.payload_type != 8 {
        return Err(CodecError::InvalidParameters {
            details: format!(
                "PCMA requires static RTP payload type 8, got {}",
                codec.payload_type
            ),
        }
        .into());
    } else if normalized_codec_name(&codec.name).starts_with("G729") && codec.payload_type != 18 {
        return Err(CodecError::InvalidParameters {
            details: format!(
                "G.729 requires static RTP payload type 18, got {}",
                codec.payload_type
            ),
        }
        .into());
    } else if is_amr(&codec.name) {
        // **This arm must stay immediately before the catch-all below.** That
        // catch-all demands 8000 Hz, and AMR-WB is 16000; reaching it refuses
        // every wideband session with a message about narrowband's rate.
        if codec.payload_type < 96 {
            return Err(CodecError::InvalidParameters {
                details: format!(
                    "{} requires a negotiated dynamic RTP payload type, got {}",
                    codec.name, codec.payload_type
                ),
            }
            .into());
        }
        let wanted = if codec.name.eq_ignore_ascii_case("AMR-WB") {
            16_000
        } else {
            8_000
        };
        if codec.clock_rate != wanted || codec.channels != 1 {
            return Err(CodecError::InvalidParameters {
                details: format!(
                    "{} RTP requires {wanted}Hz mono, got {}Hz/{}ch",
                    codec.name, codec.clock_rate, codec.channels
                ),
            }
            .into());
        }
    } else if codec.clock_rate != 8_000 || codec.channels != 1 {
        return Err(CodecError::InvalidParameters {
            details: format!(
                "{} RTP requires 8000Hz mono, got {}Hz/{}ch",
                codec.name, codec.clock_rate, codec.channels
            ),
        }
        .into());
    }
    Ok(())
}

enum StatefulCodec {
    Pcmu(G711Codec),
    Pcma(G711Codec),
    #[cfg(feature = "g729")]
    G729(G729Codec),
    #[cfg(feature = "opus")]
    Opus(OpusCodec),
    #[cfg(any(feature = "amr-nb", feature = "amr-wb"))]
    Amr(Box<AmrAdapter>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct EncodedAudioPacket {
    pub(super) payload: Vec<u8>,
    pub(super) timestamp: u32,
    pub(super) marker: bool,
}

impl StatefulCodec {
    fn new(codec: &NegotiatedAudioCodec) -> Result<Self> {
        if codec.name.eq_ignore_ascii_case("PCMU") {
            return Ok(Self::Pcmu(G711Codec::mu_law(
                codec.clock_rate,
                u16::from(codec.channels),
            )?));
        }
        if codec.name.eq_ignore_ascii_case("PCMA") {
            return Ok(Self::Pcma(G711Codec::a_law(
                codec.clock_rate,
                u16::from(codec.channels),
            )?));
        }

        #[cfg(feature = "g729")]
        if normalized_codec_name(&codec.name).starts_with("G729") {
            let annex_b = !matches!(normalized_codec_name(&codec.name).as_str(), "G729A");
            return Ok(Self::G729(G729Codec::new(
                SampleRate::Rate8000,
                1,
                G729Config {
                    annexes: G729Annexes {
                        annex_a: true,
                        annex_b,
                    },
                    frame_size_ms: 10.0,
                    enable_vad: annex_b,
                    enable_cng: annex_b,
                },
            )?));
        }

        #[cfg(feature = "opus")]
        if codec.name.eq_ignore_ascii_case("opus") {
            let sample_rate = SampleRate::from_hz(codec.clock_rate).ok_or_else(|| {
                Error::Codec(CodecError::InvalidParameters {
                    details: format!("invalid Opus sample rate: {}", codec.clock_rate),
                })
            })?;
            return Ok(Self::Opus(OpusCodec::new(
                sample_rate,
                codec.channels,
                OpusConfig::default(),
            )?));
        }

        #[cfg(any(feature = "amr-nb", feature = "amr-wb"))]
        if is_amr(&codec.name) {
            // The fmtp is the framing, so it is passed through rather than
            // defaulted: `octet-align` decides the payload's bit layout.
            let mut adapter =
                AmrAdapter::new(codec.payload_type, &codec.name, codec.fmtp.as_deref())?;
            adapter.set_allow_dtx(codec.dtx);
            // Five seconds at 20 ms per frame-block, the interval rtpengine
            // documents for the same policy.
            adapter.set_auto_cmr(codec.auto_cmr, AUTO_CMR_INTERVAL_FRAMES)?;
            return Ok(Self::Amr(Box::new(adapter)));
        }

        Err(Error::unsupported_codec(&codec.name))
    }

    #[cfg(test)]
    fn encode(&mut self, frame: &AudioFrame) -> Result<Vec<u8>> {
        match self {
            Self::Pcmu(codec) | Self::Pcma(codec) => codec.encode(frame),
            #[cfg(feature = "g729")]
            Self::G729(codec) => encode_g729(codec, frame),
            #[cfg(feature = "opus")]
            Self::Opus(codec) => codec.encode(frame),
            #[cfg(any(feature = "amr-nb", feature = "amr-wb"))]
            Self::Amr(codec) => codec.encode(frame),
        }
    }

    fn encode_packets(&mut self, frame: &AudioFrame) -> Result<Vec<EncodedAudioPacket>> {
        match self {
            #[cfg(feature = "g729")]
            Self::G729(codec) => codec.encode_rtp_packets(frame).map(|packets| {
                packets
                    .into_iter()
                    .map(|packet| EncodedAudioPacket {
                        payload: packet.payload,
                        timestamp: packet.timestamp,
                        marker: packet.marker,
                    })
                    .collect()
            }),
            Self::Pcmu(codec) | Self::Pcma(codec) => codec.encode(frame).map(|payload| {
                vec![EncodedAudioPacket {
                    payload,
                    timestamp: frame.timestamp,
                    marker: false,
                }]
            }),
            #[cfg(feature = "opus")]
            Self::Opus(codec) => codec.encode(frame).map(|payload| {
                vec![EncodedAudioPacket {
                    payload,
                    timestamp: frame.timestamp,
                    marker: false,
                }]
            }),
            #[cfg(any(feature = "amr-nb", feature = "amr-wb"))]
            Self::Amr(codec) => codec.encode(frame).map(|payload| {
                vec![EncodedAudioPacket {
                    payload,
                    timestamp: frame.timestamp,
                    marker: false,
                }]
            }),
        }
    }

    /// Any codec mode request the last decode observed.
    ///
    /// Only AMR has one; every other codec here returns `None`.
    fn take_mode_request(&mut self) -> Option<u8> {
        match self {
            #[cfg(any(feature = "amr-nb", feature = "amr-wb"))]
            Self::Amr(codec) => codec.take_mode_request(),
            _ => None,
        }
    }

    /// Apply a peer's codec mode request to this (encoding) side.
    #[cfg_attr(
        not(any(feature = "amr-nb", feature = "amr-wb")),
        allow(unused_variables)
    )]
    fn apply_mode_request(&mut self, cmr: u8) {
        match self {
            #[cfg(any(feature = "amr-nb", feature = "amr-wb"))]
            Self::Amr(codec) => codec.apply_mode_request(Some(cmr)),
            _ => {}
        }
    }

    /// Emit a CMR to the peer on the next packed payload. AMR only; other
    /// codecs have no such field, so this is a no-op for them.
    #[cfg_attr(
        not(any(feature = "amr-nb", feature = "amr-wb")),
        allow(unused_variables)
    )]
    fn request_peer_mode(&mut self, mode_index: u8) {
        match self {
            #[cfg(any(feature = "amr-nb", feature = "amr-wb"))]
            Self::Amr(codec) => codec.request_peer_mode(mode_index),
            _ => {}
        }
    }

    /// Take an automatic codec mode request the damper produced on the
    /// receive path, if any. AMR only.
    fn take_automatic_cmr(&mut self) -> Option<u8> {
        match self {
            #[cfg(any(feature = "amr-nb", feature = "amr-wb"))]
            Self::Amr(codec) => codec.take_automatic_cmr(),
            _ => None,
        }
    }

    /// Stage a CMR only if no request is already waiting to go out.
    ///
    /// The automatic damper uses this so it can never overwrite an explicit
    /// application request, which was made for a reason the damper cannot
    /// see. Explicit requests use [`Self::request_peer_mode`] and do
    /// overwrite.
    #[cfg_attr(
        not(any(feature = "amr-nb", feature = "amr-wb")),
        allow(unused_variables)
    )]
    fn request_peer_mode_if_idle(&mut self, mode_index: u8) {
        match self {
            #[cfg(any(feature = "amr-nb", feature = "amr-wb"))]
            Self::Amr(codec) => codec.request_peer_mode_if_idle(mode_index),
            _ => {}
        }
    }

    /// The mode of the last speech frame decoded from the peer, if this codec
    /// tracks one. AMR only.
    fn last_decoded_mode(&self) -> Option<u8> {
        match self {
            #[cfg(any(feature = "amr-nb", feature = "amr-wb"))]
            Self::Amr(codec) => Some(codec.last_decoded_mode()),
            #[allow(unreachable_patterns)]
            _ => None,
        }
    }

    fn decode(&mut self, payload: &[u8]) -> Result<AudioFrame> {
        match self {
            Self::Pcmu(codec) | Self::Pcma(codec) => codec.decode(payload),
            #[cfg(feature = "g729")]
            Self::G729(codec) => decode_g729(codec, payload),
            #[cfg(feature = "opus")]
            Self::Opus(codec) => codec.decode(payload),
            #[cfg(any(feature = "amr-nb", feature = "amr-wb"))]
            Self::Amr(codec) => codec.decode(payload),
        }
    }
}

#[cfg(feature = "g729")]
#[cfg(test)]
fn encode_g729(codec: &mut G729Codec, frame: &AudioFrame) -> Result<Vec<u8>> {
    let mut packets = codec.encode_rtp_packets(frame)?;
    if packets.len() != 1 || packets[0].timestamp != frame.timestamp {
        return Err(CodecError::EncodingFailed {
            reason: format!(
                "G.729 frame requires {} RTP packets; use the packet-aware encoder",
                packets.len()
            ),
        }
        .into());
    }
    Ok(packets.remove(0).payload)
}

#[cfg(feature = "g729")]
fn decode_g729(codec: &mut G729Codec, payload: &[u8]) -> Result<AudioFrame> {
    codec.decode_rtp_payload(payload)
}

/// Encoder and decoder state for one exact negotiated codec generation.
pub(super) struct DialogCodecRuntime {
    pub(super) format: NegotiatedAudioCodec,
    encoder: Mutex<StatefulCodec>,
    decoder: Mutex<StatefulCodec>,
    /// G.711 keeps no state between frames, so a PCMU/PCMA generation
    /// encodes and decodes through this shared codec without taking either
    /// async codec mutex on the per-frame path, and decodes synchronously on
    /// the inline receive path (media executor v2). `None` for codecs whose
    /// coders keep state behind the async locks; those dialogs always
    /// decode on their receive task.
    stateless_g711: Option<G711Codec>,
    /// Whether this is still the dialog's current codec generation. Cleared
    /// (never set again) when a re-INVITE replaces it or the dialog stops,
    /// so a TX path cached for this generation can check it with one load.
    pub(super) encoded_generation_live: std::sync::atomic::AtomicBool,
}

impl DialogCodecRuntime {
    pub(super) fn new(format: NegotiatedAudioCodec) -> Result<Self> {
        let encoder = StatefulCodec::new(&format)?;
        let decoder = StatefulCodec::new(&format)?;
        let stateless_g711 = match &decoder {
            StatefulCodec::Pcmu(_) => Some(G711Codec::mu_law(
                format.clock_rate,
                u16::from(format.channels),
            )?),
            StatefulCodec::Pcma(_) => Some(G711Codec::a_law(
                format.clock_rate,
                u16::from(format.channels),
            )?),
            #[allow(unreachable_patterns)]
            _ => None,
        };
        // One line per codec generation, naming what it was actually built
        // with. Every AMR field here has been silently wrong at some point on
        // this branch -- the framing from a dropped fmtp, DTX from a switch
        // that reached the configuration but not the codec -- and each cost
        // more to find than this log costs to carry.
        // `mode_set` is named rather than left inside `fmtp_present`, because
        // it is the one negotiated parameter whose effect is invisible in a
        // passing call: a cell pinned to one AMR rate and a cell that ignored
        // the pin both carry clean audio, and only this distinguishes them.
        // It is what makes a per-rate interop run self-attesting instead of
        // resting on the environment variable that was meant to cause it.
        let mode_set = format.fmtp.as_deref().and_then(|fmtp| {
            fmtp.split(';').find_map(|part| {
                let part = part.trim();
                part.strip_prefix("mode-set=")
                    .or_else(|| part.strip_prefix("mode-set ="))
                    .map(|value| value.trim().to_string())
            })
        });
        tracing::info!(
            codec = %format.name,
            payload_type = format.payload_type,
            clock_rate = format.clock_rate,
            channels = format.channels,
            fmtp_present = format.fmtp.is_some(),
            mode_set = mode_set.as_deref().unwrap_or("unrestricted"),
            dtx = format.dtx,
            "codec generation built"
        );
        Ok(Self {
            format,
            encoder: Mutex::new(encoder),
            decoder: Mutex::new(decoder),
            stateless_g711,
            encoded_generation_live: std::sync::atomic::AtomicBool::new(true),
        })
    }

    /// Whether this generation decodes synchronously on the inline receive
    /// path, i.e. stateless G.711.
    pub(super) fn decodes_inline(&self) -> bool {
        self.stateless_g711.is_some()
    }

    /// The synchronous twin of [`Self::decode_source`] for stateless G.711:
    /// the same samples, format, timestamp and errors, decoded into a PCM
    /// buffer from the per-thread pool. A source change needs no work here:
    /// a fresh G.711 decoder is the decoder in use, and G.711 carries no
    /// codec mode requests. `None` for codecs whose decoder keeps state
    /// behind the async lock.
    pub(super) fn decode_g711_now(
        &self,
        payload: &[u8],
        timestamp: u32,
    ) -> Option<Result<AudioFrame>> {
        let codec = self.stateless_g711.as_ref()?;
        Some(codec.decode_pooled(payload).map(|mut frame| {
            frame.timestamp = timestamp;
            frame
        }))
    }

    #[cfg(test)]
    pub(super) async fn encode(&self, frame: &AudioFrame) -> Result<Vec<u8>> {
        if frame.sample_rate != self.format.clock_rate || frame.channels != self.format.channels {
            return Err(CodecError::InvalidParameters {
                details: format!(
                    "{} frame is {}Hz/{}ch, negotiated format is {}Hz/{}ch",
                    self.format.name,
                    frame.sample_rate,
                    frame.channels,
                    self.format.clock_rate,
                    self.format.channels
                ),
            }
            .into());
        }
        if let Some(codec) = &self.stateless_g711 {
            return codec.encode_read_only(frame);
        }
        self.encoder.lock().await.encode(frame)
    }

    /// Encode PCM into one or more non-empty RTP payloads with timestamps in
    /// the negotiated clock. G.729 Annex-B may suppress no-data intervals or
    /// split at SID/talkspurt boundaries; other codecs produce one packet.
    pub(super) async fn encode_packets(
        &self,
        frame: &AudioFrame,
    ) -> Result<Vec<EncodedAudioPacket>> {
        if frame.sample_rate != self.format.clock_rate || frame.channels != self.format.channels {
            return Err(CodecError::InvalidParameters {
                details: format!(
                    "{} frame is {}Hz/{}ch, negotiated format is {}Hz/{}ch",
                    self.format.name,
                    frame.sample_rate,
                    frame.channels,
                    self.format.clock_rate,
                    self.format.channels
                ),
            }
            .into());
        }
        if let Some(codec) = &self.stateless_g711 {
            return codec.encode_read_only(frame).map(|payload| {
                vec![EncodedAudioPacket {
                    payload,
                    timestamp: frame.timestamp,
                    marker: false,
                }]
            });
        }
        self.encoder.lock().await.encode_packets(frame)
    }

    #[cfg(test)]
    pub(super) async fn decode(&self, payload: &[u8], timestamp: u32) -> Result<AudioFrame> {
        self.decode_source(payload, timestamp, false).await
    }

    /// Install a fresh receive decoder only after a replacement source decodes.
    /// Preserve the independent transmit encoder and its negotiated state.
    pub(super) async fn decode_source(
        &self,
        payload: &[u8],
        timestamp: u32,
        source_changed: bool,
    ) -> Result<AudioFrame> {
        // With no decoder state there is nothing to replace on a source
        // change, and no mode request to hand to the encoder.
        if let Some(codec) = &self.stateless_g711 {
            let mut frame = codec.decode_read_only(payload)?;
            frame.timestamp = timestamp;
            return Ok(frame);
        }
        let (mut frame, mode_request, automatic_cmr) = {
            let mut decoder = self.decoder.lock().await;
            let frame = if source_changed {
                let mut replacement = StatefulCodec::new(&self.format)?;
                let frame = replacement.decode(payload)?;
                *decoder = replacement;
                frame
            } else {
                decoder.decode(payload)?
            };
            (
                frame,
                decoder.take_mode_request(),
                decoder.take_automatic_cmr(),
            )
        };
        frame.timestamp = timestamp;

        // A codec mode request arrives on the *receive* path and constrains
        // the *transmit* one, and those are separate objects behind separate
        // locks. Hand it across here, after the decoder's lock is released so
        // the two are never held at once.
        if let Some(cmr) = mode_request {
            self.encoder.lock().await.apply_mode_request(cmr);
        }

        // The damper watches the receive path and its output is a transmit
        // action, so it crosses the same seam. An explicit application
        // request already staged on the encoder wins: it was made for a
        // reason neither this object nor the damper can see.
        if let Some(cmr) = automatic_cmr {
            self.encoder.lock().await.request_peer_mode_if_idle(cmr);
        }

        Ok(frame)
    }

    /// Ask the peer to change the mode it sends us: the encoder stamps the CMR
    /// on its next payload. The request rides the *transmit* side, which is
    /// why it goes to the encoder lock.
    pub(super) async fn request_peer_mode(&self, mode_index: u8) {
        self.encoder.lock().await.request_peer_mode(mode_index);
    }

    /// The mode of the last speech frame we decoded from the peer — how a
    /// caller confirms a requested change actually took effect on the wire.
    pub(super) async fn last_decoded_mode(&self) -> Option<u8> {
        self.decoder.lock().await.last_decoded_mode()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::net::SocketAddr;

    #[cfg(feature = "opus")]
    #[tokio::test]
    async fn source_handoff_resets_opus_decoder_without_resetting_encoder() {
        let format = resolve_codec(&config("opus")).unwrap();
        let runtime = DialogCodecRuntime::new(format.clone()).unwrap();
        let reference = DialogCodecRuntime::new(format.clone()).unwrap();
        let source_b = DialogCodecRuntime::new(format).unwrap();
        let tone = |hz: f64| {
            AudioFrame::new(
                (0..960)
                    .flat_map(|i| {
                        let sample = (8000.0
                            * (i as f64 * hz * std::f64::consts::TAU / 48000.0).sin())
                            as i16;
                        [sample, sample]
                    })
                    .collect(),
                48_000,
                2,
                0,
            )
        };
        for _ in 0..5 {
            // Keep both transmit encoders in identical states. Only runtime's
            // receive decoder is primed with the previous speaker's audio.
            let payload = runtime.encode(&tone(440.0)).await.unwrap();
            assert_eq!(payload, reference.encode(&tone(440.0)).await.unwrap());
            runtime.decode(&payload, 0).await.unwrap();
        }
        let b = source_b.encode(&tone(880.0)).await.unwrap();
        let expected = reference.decode(&b, 960).await.unwrap();
        let actual = runtime.decode_source(&b, 960, true).await.unwrap();
        assert_eq!(
            actual.samples, expected.samples,
            "replacement uses fresh decoder state"
        );
        assert_eq!(
            runtime.encode(&tone(440.0)).await.unwrap(),
            reference.encode(&tone(440.0)).await.unwrap(),
            "receive handoff must not reset the transmit encoder"
        );

        // An invalid replacement cannot discard the current decoder state.
        assert!(runtime.decode_source(&[0xff], 1920, true).await.is_err());
        let b_next = source_b.encode(&tone(880.0)).await.unwrap();
        assert_eq!(
            runtime.decode(&b_next, 1920).await.unwrap().samples,
            reference.decode(&b_next, 1920).await.unwrap().samples
        );
    }

    /// The inline G.711 decode is the async decode, frame for frame, for
    /// both laws, with and without a source change, including its error.
    #[tokio::test]
    async fn inline_g711_decode_matches_the_async_decoder() {
        for name in ["PCMU", "PCMA"] {
            let runtime = DialogCodecRuntime::new(resolve_codec(&config(name)).unwrap()).unwrap();
            assert!(runtime.decodes_inline(), "{name}");
            let payload: Vec<u8> = (0..=u8::MAX).collect();
            for (timestamp, source_changed) in [(160, false), (320, true), (u32::MAX, false)] {
                let expected = runtime
                    .decode_source(&payload, timestamp, source_changed)
                    .await
                    .unwrap();
                let inline = runtime
                    .decode_g711_now(&payload, timestamp)
                    .expect("G.711 decodes inline")
                    .unwrap();
                assert_eq!(inline.samples, expected.samples, "{name}");
                assert_eq!(inline.timestamp, timestamp);
                assert_eq!(
                    (inline.sample_rate, inline.channels, inline.duration),
                    (expected.sample_rate, expected.channels, expected.duration)
                );
            }
            assert_eq!(
                runtime
                    .decode_g711_now(&[], 0)
                    .expect("G.711")
                    .unwrap_err()
                    .to_string(),
                runtime
                    .decode_source(&[], 0, false)
                    .await
                    .unwrap_err()
                    .to_string()
            );
        }
    }

    /// PCMU/PCMA generations encode and decode without either codec mutex
    /// (the test holds both) and give the same packets, samples, timestamps
    /// and errors as the stateful codec path.
    #[tokio::test]
    async fn stateless_g711_matches_the_codec_without_taking_codec_locks() {
        for name in ["PCMU", "PCMA"] {
            let runtime = DialogCodecRuntime::new(resolve_codec(&config(name)).unwrap()).unwrap();
            let _encoder_guard = runtime.encoder.lock().await;
            let _decoder_guard = runtime.decoder.lock().await;
            let mut reference = if name == "PCMU" {
                G711Codec::mu_law(8_000, 1).unwrap()
            } else {
                G711Codec::a_law(8_000, 1).unwrap()
            };
            let input =
                AudioFrame::new(vec![-30_000, -2_000, -1, 0, 2_000, 30_000], 8_000, 1, 1234);
            let expected = reference.encode(&input).unwrap();
            let wait = std::time::Duration::from_millis(100);
            let packets = tokio::time::timeout(wait, runtime.encode_packets(&input))
                .await
                .expect("encode must not wait for the codec mutex")
                .unwrap();
            assert_eq!(
                packets,
                vec![EncodedAudioPacket {
                    payload: expected.clone(),
                    timestamp: 1234,
                    marker: false,
                }]
            );
            for source_changed in [false, true] {
                let decoded = tokio::time::timeout(
                    wait,
                    runtime.decode_source(&expected, 4321, source_changed),
                )
                .await
                .expect("decode must not wait for the codec mutex")
                .unwrap();
                assert_eq!(
                    decoded.samples,
                    reference.decode(&expected).unwrap().samples
                );
                assert_eq!(decoded.timestamp, 4321);
            }
            assert!(runtime.decode(&[], 0).await.is_err());
            assert!(reference.decode(&[]).is_err());
            assert!(runtime
                .encode_packets(&AudioFrame::new(vec![0], 16_000, 1, 0))
                .await
                .is_err());
        }
    }

    fn g711_config(codec: &str, payload_type: u8, clock_rate: u32) -> MediaConfig {
        let mut config = config(codec);
        config.parameters.insert(
            RTP_PAYLOAD_TYPE_PARAMETER.to_string(),
            payload_type.to_string(),
        );
        config
            .parameters
            .insert(RTP_CLOCK_RATE_PARAMETER.to_string(), clock_rate.to_string());
        config
    }

    /// Wideband G.711 (16 kHz on a dynamic payload type) resolves; 16 kHz on
    /// the static numbers, and 8 kHz G.711 on a dynamic one, do not.
    #[test]
    fn wideband_g711_requires_a_dynamic_payload_type() {
        for (name, payload_type) in [("PCMU", 121), ("PCMA", 120)] {
            let codec = resolve_codec(&g711_config(name, payload_type, 16_000)).expect(name);
            assert_eq!(codec.name, name);
            assert_eq!(codec.payload_type, payload_type);
            assert_eq!(codec.clock_rate, 16_000);
        }
        assert!(resolve_codec(&g711_config("PCMU", 0, 16_000)).is_err());
        assert!(resolve_codec(&g711_config("PCMA", 8, 16_000)).is_err());
        assert!(resolve_codec(&g711_config("PCMU", 121, 8_000)).is_err());
        // 101 is a dynamic payload type like any other.
        assert!(resolve_codec(&g711_config("PCMU", 101, 16_000)).is_ok());
    }

    /// 20 ms of wideband G.711 is 320 samples and 320 bytes, and the decoded
    /// frame comes back at 16 kHz.
    #[tokio::test]
    async fn wideband_g711_round_trips_320_samples_per_packet() {
        let codec = resolve_codec(&g711_config("PCMU", 121, 16_000)).unwrap();
        let runtime = DialogCodecRuntime::new(codec).unwrap();
        let pcm: Vec<i16> = (0..320)
            .map(|i| {
                ((i as f64 * std::f64::consts::TAU * 5_000.0 / 16_000.0).sin() * 8_000.0) as i16
            })
            .collect();
        let payload = runtime
            .encode(&AudioFrame::new(pcm.clone(), 16_000, 1, 0))
            .await
            .unwrap();
        assert_eq!(payload.len(), 320);
        let decoded = runtime.decode(&payload, 0).await.unwrap();
        assert_eq!(decoded.sample_rate, 16_000);
        assert_eq!(decoded.samples.len(), 320);
        // A 5 kHz tone only exists above the 8 kHz rate's Nyquist limit:
        // μ-law is lossy, but the waveform must survive.
        let error: f64 = pcm
            .iter()
            .zip(&decoded.samples)
            .map(|(a, b)| f64::from(a - b).abs())
            .sum::<f64>()
            / 320.0;
        assert!(error < 400.0, "mean error {error}");
        // An 8 kHz frame is refused rather than sent at the wrong rate.
        assert!(runtime
            .encode(&AudioFrame::new(vec![0; 160], 8_000, 1, 0))
            .await
            .is_err());
    }

    fn config(codec: &str) -> MediaConfig {
        MediaConfig {
            local_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            remote_addr: None,
            preferred_codec: Some(codec.to_string()),
            parameters: HashMap::new(),
        }
    }

    /// A config with an AMR codec, its dynamic payload type and its fmtp.
    #[cfg(any(feature = "amr-nb", feature = "amr-wb"))]
    fn amr_config(codec: &str, payload_type: u8, clock_rate: u32, fmtp: &str) -> MediaConfig {
        let mut config = config(codec);
        config.parameters.insert(
            RTP_PAYLOAD_TYPE_PARAMETER.to_string(),
            payload_type.to_string(),
        );
        config
            .parameters
            .insert(RTP_CLOCK_RATE_PARAMETER.to_string(), clock_rate.to_string());
        config
            .parameters
            .insert(NEGOTIATED_FMTP_PARAMETER.to_string(), fmtp.to_string());
        config
    }

    /// Both variants resolve, and the fmtp reaches the resolved codec.
    ///
    /// The fmtp is the part that matters: `octet-align` selects the payload's
    /// bit layout, so a session that resolved without it would build a framing
    /// the peer cannot parse — audible as nothing at all, and indistinguishable
    /// from a network fault.
    #[test]
    #[cfg(all(feature = "amr-nb", feature = "amr-wb"))]
    fn both_amr_variants_resolve_with_their_framing() {
        let nb = resolve_codec(&amr_config("AMR", 96, 8_000, "octet-align=1")).expect("AMR");
        assert_eq!(nb.name, "AMR");
        assert_eq!(nb.clock_rate, 8_000);
        assert_eq!(nb.fmtp.as_deref(), Some("octet-align=1"));

        let wb = resolve_codec(&amr_config(
            "AMR-WB",
            97,
            16_000,
            "octet-align=1;mode-set=0,2",
        ))
        .expect("AMR-WB");
        assert_eq!(wb.name, "AMR-WB");
        assert_eq!(wb.clock_rate, 16_000, "AMR-WB is a 16 kHz codec");
        assert_eq!(wb.fmtp.as_deref(), Some("octet-align=1;mode-set=0,2"));

        // The SDP spellings a peer may actually send.
        for spelling in ["amr", "AMR-wb", "amrwb", "AMR_WB"] {
            let resolved = resolve_codec(&amr_config(spelling, 96, 0, ""));
            // Wrong clock rates are refused; what matters here is that the
            // name was *recognised* rather than falling through to
            // `unsupported_codec`.
            assert!(
                !matches!(
                    resolved,
                    Err(Error::Codec(CodecError::UnsupportedCodec { .. }))
                ),
                "`{spelling}` was not recognised as AMR"
            );
        }
    }

    /// AMR-WB's 16 kHz survives the shape check.
    ///
    /// The catch-all in `validate_codec_shape` demands 8000 Hz, so an AMR arm
    /// placed after it refuses every wideband session — with a message about
    /// narrowband's rate, which is the kind of error that gets diagnosed as a
    /// negotiation bug somewhere else entirely.
    #[test]
    #[cfg(feature = "amr-wb")]
    fn wideband_is_not_refused_by_the_narrowband_catch_all() {
        assert!(resolve_codec(&amr_config("AMR-WB", 97, 16_000, "")).is_ok());
        // And the rate is still checked: 8000 is wrong for wideband.
        let err = resolve_codec(&amr_config("AMR-WB", 97, 8_000, "")).unwrap_err();
        assert!(err.to_string().contains("16000Hz"), "{err}");
    }

    /// AMR has no static payload type, and a static one is refused.
    #[test]
    #[cfg(feature = "amr-nb")]
    fn amr_requires_a_dynamic_payload_type() {
        for payload_type in [0u8, 8, 18, 95] {
            let err = resolve_codec(&amr_config("AMR", payload_type, 8_000, ""))
                .expect_err("a non-dynamic payload type must be refused");
            assert!(err.to_string().contains("dynamic"), "{payload_type}: {err}");
        }
        assert!(resolve_codec(&amr_config("AMR", 96, 8_000, "")).is_ok());
        // 101 is a dynamic payload type like any other.
        assert!(resolve_codec(&amr_config("AMR", 101, 8_000, "")).is_ok());
        assert!(resolve_codec(&amr_config("AMR", 127, 8_000, "")).is_ok());
    }

    /// A resolved AMR codec encodes and decodes through the runtime.
    ///
    /// The whole point of the wiring: `resolve_codec` to `StatefulCodec` to a
    /// payload and back. Asserted for both variants because they differ in
    /// frame size, clock rate and payload length, and a wiring that hard-coded
    /// narrowband's would pass a narrowband-only test.
    #[test]
    #[cfg(all(feature = "amr-nb", feature = "amr-wb"))]
    fn a_resolved_amr_codec_round_trips_through_the_runtime() {
        for (name, payload_type, clock_rate, samples) in [
            ("AMR", 96u8, 8_000u32, 160usize),
            ("AMR-WB", 97, 16_000, 320),
        ] {
            let resolved =
                resolve_codec(&amr_config(name, payload_type, clock_rate, "octet-align=1"))
                    .expect("resolves");
            let mut codec = StatefulCodec::new(&resolved).expect("constructs");

            let pcm: Vec<i16> = (0..samples)
                .map(|i| (((i as f32) * 0.05).sin() * 5000.0) as i16)
                .collect();
            let frame = AudioFrame::new(pcm, clock_rate, 1, 0);

            let payload = codec.encode(&frame).expect("encodes");
            assert!(!payload.is_empty(), "{name}: empty payload");

            let decoded = codec.decode(&payload).expect("decodes");
            assert_eq!(
                decoded.samples.len(),
                samples,
                "{name}: decoded frame length"
            );
            assert!(
                decoded.samples.iter().any(|&s| s != 0),
                "{name}: the round trip produced silence"
            );
        }
    }

    /// A mis-framed buffer is refused rather than silently mis-encoded.
    ///
    /// It has to be an error the caller sees at the boundary: `audio_generation`
    /// treats an encode failure as fatal and stops sending for the rest of the
    /// call, so a codec that quietly accepted 80 samples would be worse than
    /// one that refuses them.
    #[test]
    #[cfg(feature = "amr-nb")]
    fn a_misframed_amr_buffer_is_refused() {
        let resolved = resolve_codec(&amr_config("AMR", 96, 8_000, "")).expect("resolves");
        let mut codec = StatefulCodec::new(&resolved).expect("constructs");
        for length in [80usize, 159, 161, 320] {
            let frame = AudioFrame::new(vec![0i16; length], 8_000, 1, 0);
            assert!(
                codec.encode(&frame).is_err(),
                "{length} samples should be refused"
            );
        }
    }

    /// A peer's codec mode request has to reach the *encoder*.
    ///
    /// `DialogCodecRuntime` holds the encoder and the decoder as two separate
    /// `StatefulCodec` allocations, so a CMR applied inside the decoding
    /// object changes nothing about what this end transmits. The unit test in
    /// the adapter passed because it called `apply_mode_request` on the same
    /// object it then encoded with; production never does.
    ///
    /// A CMR is the one flow-control lever a peer has over our bitrate. On a
    /// congested link a handset asks us to drop rate and, before this, we
    /// carried on at the negotiated maximum indefinitely.
    #[tokio::test]
    #[cfg(feature = "amr-nb")]
    async fn a_peers_mode_request_reaches_the_encoder() {
        use codec_core::codecs::amr::mode::AmrVariant;
        use codec_core::codecs::amr::payload::{AmrPayloadCodec, AmrPayloadConfig};

        // mode-set 0 and 7 only, so the request below is satisfiable and the
        // two modes have plainly different frame sizes.
        let resolved = resolve_codec(&amr_config("AMR", 96, 8_000, "octet-align=1; mode-set=0,7"))
            .expect("resolves");
        let runtime = DialogCodecRuntime::new(resolved).expect("constructs");

        let pcm: Vec<i16> = (0..160)
            .map(|i| ((f64::from(i) * 0.05).sin() * 5000.0) as i16)
            .collect();
        let frame = AudioFrame::new(pcm, 8_000, 1, 0);

        let before = runtime.encode(&frame).await.expect("encodes").len();

        // A payload from the peer carrying CMR = 0 (request 4.75 kbit/s).
        // Its speech frame is whatever we just produced, so the packet is
        // well-formed and the only thing under test is the request.
        let packer = AmrPayloadCodec::new(AmrPayloadConfig {
            variant: AmrVariant::NarrowBand,
            octet_aligned: true,
            crc: false,
            robust_sorting: false,
            interleaving: false,
        })
        .expect("packer");
        // Unpack one of our own payloads and re-pack it with the request
        // set, so the speech frame is genuinely well-formed and the only
        // difference from an ordinary packet is the CMR nibble.
        let speech = runtime.encode(&frame).await.expect("encodes");
        let mut packet = packer.unpack(&speech).expect("our own payload unpacks");
        packet.cmr = Some(0);
        let inbound = packer.pack(&packet).expect("packs");

        runtime.decode(&inbound, 0).await.expect("decodes");

        let after = runtime.encode(&frame).await.expect("encodes").len();
        assert_ne!(
            before, after,
            "the peer asked for 4.75 kbit/s and the encoder kept sending {before}-byte frames"
        );
        assert!(
            after < before,
            "the request was for a lower rate, so frames should have shrunk: {before} -> {after}"
        );
    }

    /// A session can ask its peer to change rate on its own, and does not by
    /// default.
    ///
    /// `CmrDamper` existed with full unit tests and **zero callers** — the
    /// rate-adaptation policy was written, tested, and then never given a
    /// stream to watch. This pins the whole loop: the peer's frames arrive,
    /// the damper observes their modes, and after its interval the request it
    /// names is stamped on the next outgoing payload through the same field
    /// an explicit `request_peer_mode` uses.
    ///
    /// The policy is the up-shift one the damper implements (rtpengine's
    /// shape): it asks for a mode the peer is *not* using. It is not
    /// loss-driven — asking a peer to slow down when our receive path is
    /// losing packets needs receiver statistics the codec object never sees.
    #[tokio::test]
    #[cfg(feature = "amr-nb")]
    async fn automatic_mode_requests_reach_the_wire_only_when_enabled() {
        // A peer sending mode 0 (4.75 kbit/s) octet-aligned: CMR 15 (none),
        // ToC for FT 0 with Q=1, then the frame itself — 95 bits, so 12
        // octets.
        let mut peer_frame = vec![0xf0u8, 0x04];
        peer_frame.extend(std::iter::repeat_n(0x41u8, 12));

        async fn run(auto: bool, peer_frame: &[u8]) -> Option<u8> {
            let mut config = amr_config("AMR", 96, 8_000, "octet-align=1");
            if auto {
                config
                    .parameters
                    .insert(AMR_AUTO_CMR_PARAMETER.to_string(), "true".to_string());
            }
            let resolved = resolve_codec(&config).expect("resolves");
            assert_eq!(
                resolved.auto_cmr, auto,
                "the parameter did not reach the format"
            );
            let runtime = DialogCodecRuntime::new(resolved).expect("constructs");

            // One interval's worth of the peer's frames, plus one so the
            // interval closes.
            for index in 0..=AUTO_CMR_INTERVAL_FRAMES {
                runtime
                    .decode(peer_frame, index * 160)
                    .await
                    .expect("the peer's mode 0 frame decodes");
            }

            // Whatever the damper decided rides out on the next payload's CMR
            // nibble. Encoding one frame is how it gets there.
            let speech = AudioFrame::new(vec![1_000i16; 160], 8_000, 1, 0);
            let payload = runtime.encode(&speech).await.expect("encodes");
            let cmr = payload[0] >> 4;
            (cmr != 15).then_some(cmr)
        }

        let requested = run(true, &peer_frame).await;
        assert!(
            requested.is_some(),
            "the damper watched a full interval of mode-0 frames and asked for nothing"
        );
        let requested = requested.expect("checked above");
        assert!(
            requested > 0,
            "a request to stay at the mode the peer already uses is not a request"
        );

        assert_eq!(
            run(false, &peer_frame).await,
            None,
            "automatic requests must stay off unless a deployment asks: a badly              damped requester oscillates the peer's rate"
        );
    }

    /// An explicit request outranks the automatic one.
    ///
    /// Both write the same single-slot CMR field, so ordering matters: an
    /// application that asked for a specific mode — because it knows
    /// something about the call that a frame-counting damper cannot — must
    /// not have that silently replaced by the damper's own idea.
    #[tokio::test]
    #[cfg(feature = "amr-nb")]
    async fn an_explicit_request_outranks_the_damper() {
        let mut peer_frame = vec![0xf0u8, 0x04];
        peer_frame.extend(std::iter::repeat_n(0x41u8, 12));

        let mut config = amr_config("AMR", 96, 8_000, "octet-align=1");
        config
            .parameters
            .insert(AMR_AUTO_CMR_PARAMETER.to_string(), "true".to_string());
        let runtime =
            DialogCodecRuntime::new(resolve_codec(&config).expect("resolves")).expect("constructs");

        // The application asks for mode 2 first; then a full damper interval
        // elapses, which would otherwise stage a request of its own.
        runtime.request_peer_mode(2).await;
        for index in 0..=AUTO_CMR_INTERVAL_FRAMES {
            runtime
                .decode(&peer_frame, index * 160)
                .await
                .expect("decodes");
        }

        let speech = AudioFrame::new(vec![1_000i16; 160], 8_000, 1, 0);
        let payload = runtime.encode(&speech).await.expect("encodes");
        assert_eq!(
            payload[0] >> 4,
            2,
            "the damper overwrote an explicit application request"
        );
    }

    /// A session can actually turn DTX on, and does not by default.
    ///
    /// All the DTX bit-exactness work lives in codec-core and every test there
    /// sets `parameters.amr.dtx` by hand. Nothing in the production path ever
    /// did, and there was no config surface that could — so the encoder ran
    /// 200 frames of digital silence and emitted 200 identical full-rate
    /// frames.
    ///
    /// Both halves are asserted. Off by default matters because DTX changes
    /// what goes on the wire and a deployment should opt in; on-when-asked
    /// matters because otherwise the switch is decorative.
    #[tokio::test]
    #[cfg(feature = "amr-nb")]
    async fn a_session_can_enable_dtx_and_does_not_by_default() {
        // Digital silence is what DTX exists for. Not a homing frame: an
        // all-0x0008 frame would trip the encoder's own homing test.
        let silence = AudioFrame::new(vec![0i16; 160], 8_000, 1, 0);

        async fn run(dtx: bool, silence: &AudioFrame) -> std::collections::BTreeSet<usize> {
            let mut config = amr_config("AMR", 96, 8_000, "octet-align=1");
            if dtx {
                config
                    .parameters
                    .insert(AMR_DTX_PARAMETER.to_string(), "true".to_string());
            }
            let resolved = resolve_codec(&config).expect("resolves");
            assert_eq!(resolved.dtx, dtx, "the parameter did not reach the format");
            let runtime = DialogCodecRuntime::new(resolved).expect("constructs");

            let mut sizes = std::collections::BTreeSet::new();
            for _ in 0..200 {
                sizes.insert(runtime.encode(silence).await.expect("encodes").len());
            }
            sizes
        }

        let without = run(false, &silence).await;
        assert_eq!(
            without.len(),
            1,
            "DTX is off by default, so every frame should be full-rate: {without:?}"
        );

        let with = run(true, &silence).await;
        assert!(
            with.len() > 1,
            "200 frames of silence with DTX on produced one payload size: {with:?}"
        );
        // A SID is 5 octets of payload plus framing, and a NO_DATA carries
        // none — both are far shorter than a speech frame, so the smallest
        // size seen must have dropped well below the no-DTX one.
        let speech = *without.iter().next().expect("one size");
        assert!(
            *with.iter().next().expect("at least one") < speech,
            "nothing shorter than a speech frame was emitted: {with:?} vs {speech}"
        );
    }

    #[cfg(feature = "g729")]
    fn g729_speech_payload(frame_count: usize) -> Vec<u8> {
        let mut encoder = G729Codec::new(
            SampleRate::Rate8000,
            1,
            G729Config {
                annexes: G729Annexes {
                    annex_a: true,
                    annex_b: false,
                },
                frame_size_ms: 10.0,
                enable_vad: false,
                enable_cng: false,
            },
        )
        .expect("G.729A encoder");
        let mut payload = Vec::with_capacity(frame_count * 10);
        for frame_index in 0..frame_count {
            let samples = (0..80)
                .map(|sample_index| {
                    let index = frame_index * 80 + sample_index;
                    let phase = index as f64 * 2.0 * std::f64::consts::PI * 440.0 / 8_000.0;
                    (phase.sin() * 6_000.0) as i16
                })
                .collect();
            payload.extend(
                encoder
                    .encode(&AudioFrame::new(samples, 8_000, 1, 0))
                    .expect("G.729 speech frame"),
            );
        }
        payload
    }

    #[cfg(feature = "g729")]
    #[tokio::test]
    async fn g729_runtime_decodes_bundled_annex_b_and_rejects_invalid_shapes() {
        for (speech_frames, expected_samples) in [(1, 160), (2, 240)] {
            let runtime =
                DialogCodecRuntime::new(resolve_codec(&config("G729BA")).unwrap()).unwrap();
            let mut payload = g729_speech_payload(speech_frames);
            payload.extend([0, 0]);
            let decoded = runtime.decode(&payload, 9_000).await.expect("decodes");
            assert_eq!(decoded.timestamp, 9_000);
            assert_eq!(decoded.samples.len(), expected_samples);
        }

        for payload_len in [1, 3, 4, 8, 11, 13, 21, 23] {
            let runtime =
                DialogCodecRuntime::new(resolve_codec(&config("G729BA")).unwrap()).unwrap();
            assert!(
                runtime.decode(&vec![0; payload_len], 0).await.is_err(),
                "{payload_len}-byte payload must be rejected"
            );
        }

        let annex_a = DialogCodecRuntime::new(resolve_codec(&config("G729A")).unwrap()).unwrap();
        assert!(annex_a.decode(&[0, 0], 0).await.is_err());
        let mut speech_and_sid = g729_speech_payload(1);
        speech_and_sid.extend([0, 0]);
        assert!(annex_a.decode(&speech_and_sid, 0).await.is_err());
    }

    #[cfg(feature = "g729")]
    #[tokio::test]
    async fn g729_runtime_packet_encoder_suppresses_no_data_without_losing_timestamps() {
        let runtime = DialogCodecRuntime::new(resolve_codec(&config("G729BA")).unwrap()).unwrap();
        let mut saw_suppressed_interval = false;
        for index in 0..200u32 {
            let timestamp = index * 160;
            let packets = runtime
                .encode_packets(&AudioFrame::new(vec![0; 160], 8_000, 1, timestamp))
                .await
                .expect("silence packetization");
            saw_suppressed_interval |= packets.is_empty();
            for packet in packets {
                assert!(!packet.payload.is_empty());
                assert!(packet.timestamp >= timestamp);
                assert!(packet.timestamp < timestamp + 160);
                assert!(matches!(packet.payload.len() % 10, 0 | 2));
            }
        }
        assert!(
            saw_suppressed_interval,
            "Annex-B silence never reached a no-data interval"
        );

        let timestamp = 40_000;
        let speech = (0..160)
            .map(|index| {
                let phase = f64::from(index) * 2.0 * std::f64::consts::PI * 440.0 / 8_000.0;
                (phase.sin() * 6_000.0) as i16
            })
            .collect();
        let packets = runtime
            .encode_packets(&AudioFrame::new(speech, 8_000, 1, timestamp))
            .await
            .expect("speech after DTX");
        assert!(!packets.is_empty());
        assert_eq!(packets[0].timestamp, timestamp);
        assert!(
            packets[0].marker,
            "first speech packet after Annex-B no-data must start a talkspurt"
        );
        assert!(packets.iter().all(|packet| !packet.payload.is_empty()));
    }

    #[test]
    fn unsupported_codecs_fail_with_typed_error() {
        for name in ["G722", "not-a-codec"] {
            assert!(matches!(
                resolve_codec(&config(name)),
                Err(Error::Codec(CodecError::UnsupportedCodec { .. }))
            ));
        }
    }

    #[test]
    fn static_codec_payload_identity_is_enforced() {
        for invalid in [
            config("PCMU").with_negotiated_audio_codec("PCMU", 8, 8_000, 1),
            config("PCMA").with_negotiated_audio_codec("PCMA", 0, 8_000, 1),
        ] {
            assert!(matches!(
                resolve_codec(&invalid),
                Err(Error::Codec(CodecError::InvalidParameters { .. }))
            ));
        }
    }

    #[cfg(feature = "opus")]
    #[test]
    fn opus_requires_a_dynamic_payload() {
        for payload_type in [0, 8, 18, 95] {
            let invalid =
                config("opus").with_negotiated_audio_codec("opus", payload_type, 48_000, 2);
            assert!(matches!(
                resolve_codec(&invalid),
                Err(Error::Codec(CodecError::InvalidParameters { .. }))
            ));
        }
        // 101 is a dynamic payload type like any other.
        let on_101 = config("opus").with_negotiated_audio_codec("opus", 101, 48_000, 2);
        assert_eq!(resolve_codec(&on_101).unwrap().payload_type, 101);
    }

    #[cfg(not(feature = "opus"))]
    #[test]
    fn opus_fails_closed_without_backend() {
        assert!(matches!(
            resolve_codec(&config("OpUs")),
            Err(Error::Codec(CodecError::UnsupportedCodec { .. }))
        ));
    }

    #[cfg(feature = "opus")]
    #[tokio::test]
    async fn opus_runtime_preserves_negotiated_shape() {
        let config = config("OPUS").with_negotiated_audio_codec("OPUS", 96, 48_000, 1);
        let runtime = DialogCodecRuntime::new(resolve_codec(&config).unwrap()).unwrap();
        let input = AudioFrame::new(vec![0; 960], 48_000, 1, 7);
        let payload = runtime.encode(&input).await.unwrap();
        let output = runtime.decode(&payload, 23).await.unwrap();
        assert_eq!(runtime.format.payload_type, 96);
        assert_eq!(output.sample_rate, 48_000);
        assert_eq!(output.channels, 1);
        assert_eq!(output.timestamp, 23);
    }
}
