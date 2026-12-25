//! `RvoipPeerConnection` — offer/answer lifecycle on webrtc-rs 0.20.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex as SyncMutex;
use rtc::media_stream::MediaStreamTrack;
use rtc::rtp_transceiver::rtp_sender::RtpCodecKind;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters,
};
use rvoip_core::capability::CodecInfo;
use rvoip_core::ids::StreamId;
use tokio::sync::{mpsc, Mutex as AsyncMutex};
use webrtc::data_channel::{DataChannel, DataChannelEvent, RTCDataChannelState};
use webrtc::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_remote::TrackRemote;
use webrtc::media_stream::Track;
use webrtc::peer_connection::PeerConnection;
use webrtc::peer_connection::{RTCIceCandidate, RTCIceCandidateInit, RTCSdpType};
use webrtc::rtp_transceiver::{RTCRtpTransceiverDirection, RTCRtpTransceiverInit};

use crate::config::WebRtcConfig;
use crate::errors::{Result, WebRtcError};
use crate::media::dtmf::{OutboundDtmfNegotiation, TelephoneEventCodec};
use crate::media::outbound::OutboundAudioRtpWriter;
use crate::peer::builder::{
    self, audio_track_rtcp_feedback, video_track_rtcp_feedback, MIME_TYPE_OPUS, MIME_TYPE_VP8,
    TELEPHONE_EVENT_MAPPINGS,
};
use crate::peer::handler::{
    ConnectionHandler, HandlerChannels, HandlerDropCounters, LocalIceEvent,
};
use crate::peer::ice::IceCandidateLog;
use crate::sdp::inspect::{
    negotiated_sdes_mid_for_outbound_audio, negotiated_telephone_event_codec,
    preferred_telephone_event_codec_in_sdp, sdp_has_media_line, NegotiatedAudioMid,
};
use crate::sdp::session::{parse_sdp, sdp_to_string};

fn audio_encoding_codec(codec: &CodecInfo) -> Result<RTCRtpCodec> {
    let name = match codec.name.to_ascii_lowercase().as_str() {
        "pcmu" => "g.711-mu".to_owned(),
        "pcma" => "g.711-a".to_owned(),
        name => name.to_owned(),
    };
    let mime = crate::sdp::codec_to_mime(&name).ok_or(WebRtcError::IncompatibleCapabilities)?;
    let (clock_rate, channels) = if mime == MIME_TYPE_OPUS {
        (48_000, 2)
    } else {
        (8_000, 1)
    };
    if codec.clock_rate_hz != clock_rate || (mime != MIME_TYPE_OPUS && codec.channels != channels) {
        return Err(WebRtcError::IncompatibleCapabilities);
    }
    Ok(RTCRtpCodec {
        mime_type: mime.to_owned(),
        clock_rate,
        channels: u16::from(channels),
        sdp_fmtp_line: codec.fmtp.clone().unwrap_or_default(),
        rtcp_feedback: audio_track_rtcp_feedback(),
    })
}

fn encoding_matches(encoding: &RTCRtpCodec, codec: &CodecInfo) -> bool {
    audio_encoding_codec(codec).is_ok_and(|expected| {
        encoding.mime_type.eq_ignore_ascii_case(&expected.mime_type)
            && encoding.clock_rate == expected.clock_rate
            && encoding.channels == expected.channels
    })
}

fn same_audio_codec(local: &CodecInfo, remote: &CodecInfo) -> bool {
    match (audio_encoding_codec(local), audio_encoding_codec(remote)) {
        (Ok(a), Ok(b)) => {
            a.mime_type.eq_ignore_ascii_case(&b.mime_type)
                && a.clock_rate == b.clock_rate
                && a.channels == b.channels
        }
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PeerRole {
    Offerer,
    Answerer,
}

impl PeerRole {
    fn name(self) -> &'static str {
        match self {
            PeerRole::Offerer => "offerer",
            PeerRole::Answerer => "answerer",
        }
    }
}

/// An additional local audio sender added with
/// [`RvoipPeerConnection::add_local_audio_track_with_id`].
///
/// Each one is its own `m=audio` section with its own SSRC. The primary audio
/// track ([`RvoipPeerConnection::local_audio_track`]) is not one of these.
#[derive(Clone)]
#[non_exhaustive]
pub struct LocalAudioTrack {
    /// The caller's id for this track. It is also the track's
    /// `a=msid` stream id, so the remote side sees it as
    /// `TrackRemote::stream_id`.
    pub stream_id: String,
    /// The local RTP track. Pass it to [`crate::media::from_tracks`] with
    /// [`Self::ssrc`] to get a media stream that writes into it.
    pub track: Arc<TrackLocalStaticRTP>,
    /// The SSRC this track sends with.
    pub ssrc: u32,
    /// The codec the track was created for.
    pub codec: CodecInfo,
}

impl std::fmt::Debug for LocalAudioTrack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalAudioTrack")
            .field("stream_id", &self.stream_id)
            .field("ssrc", &self.ssrc)
            .field("codec", &self.codec)
            .finish_non_exhaustive()
    }
}

struct AdditionalAudioSender {
    info: LocalAudioTrack,
    track_id: String,
    // Kept alive so `from_tracks` on this track and SSRC reuses one RTP
    // sequence/timestamp owner.
    _writer: Arc<OutboundAudioRtpWriter>,
}

/// One Participant's WebRTC attach — wraps `Arc<dyn PeerConnection>` plus
/// signaling state and handler channels.
pub struct RvoipPeerConnection {
    pc: Arc<dyn PeerConnection>,
    role: PeerRole,
    /// Stream id of the primary audio and the video track. It is also their CNAME, by which the
    /// remote side synchronizes them.
    local_stream_id: String,
    gather_rx: Arc<AsyncMutex<mpsc::Receiver<()>>>,
    connected_rx: Arc<AsyncMutex<mpsc::Receiver<()>>>,
    connected_flag: Arc<AtomicBool>,
    /// Set by a local [`close`](Self::close), which is final.
    closed: AtomicBool,
    failed_rx: Arc<AsyncMutex<mpsc::Receiver<()>>>,
    failed_flag: Arc<AtomicBool>,
    ice_candidates: IceCandidateLog,
    remote_track_rx: Arc<AsyncMutex<mpsc::Receiver<Arc<dyn TrackRemote>>>>,
    data_channel_rx: Arc<AsyncMutex<mpsc::Receiver<Arc<dyn DataChannel>>>>,
    data_channels_seen: Arc<SyncMutex<Vec<Arc<dyn DataChannel>>>>,
    local_ice_rx: Arc<AsyncMutex<mpsc::Receiver<LocalIceEvent>>>,
    local_ice_complete_pending: Arc<AtomicBool>,
    local_ice_overflowed: Arc<AtomicBool>,
    local_ice_overflow_reported: AtomicBool,
    local_audio: SyncMutex<Option<Arc<TrackLocalStaticRTP>>>,
    local_audio_ssrc: SyncMutex<Option<u32>>,
    outbound_audio_writer: SyncMutex<Option<Arc<OutboundAudioRtpWriter>>>,
    local_dtmf: SyncMutex<Option<Arc<TrackLocalStaticRTP>>>,
    local_dtmf_ssrcs_by_clock: SyncMutex<HashMap<u32, u32>>,
    local_dtmf_codec: SyncMutex<Option<TelephoneEventCodec>>,
    outbound_dtmf_negotiation: SyncMutex<OutboundDtmfNegotiation>,
    outbound_audio_mid: SyncMutex<Option<NegotiatedAudioMid>>,
    outbound_dtmf_send_capable: AtomicBool,
    local_video: SyncMutex<Option<Arc<TrackLocalStaticRTP>>>,
    local_video_ssrc: SyncMutex<Option<u32>>,
    gather_timeout: Duration,
    trickle_ice: bool,
    drops: Arc<HandlerDropCounters>,
    audio_capabilities: Vec<CodecInfo>,
    local_audio_codec: SyncMutex<Option<CodecInfo>>,
    additional_audio: SyncMutex<Vec<AdditionalAudioSender>>,
    /// `mid`s of sections whose additional audio track was removed. A later
    /// additional track reuses one of them instead of adding a section, so
    /// the SDP does not grow as tracks come and go.
    freed_audio_mids: SyncMutex<Vec<String>>,
    audio_media_started: AtomicBool,
    audio_send_enabled: AtomicBool,
}

impl RvoipPeerConnection {
    /// Address-free snapshot of the nominated ICE path, suitable for operational evidence.
    pub async fn selected_candidate_pair(&self) -> Option<crate::media::CandidatePairStats> {
        let stats = crate::media::InboundStats::default();
        let report = self
            .peer_connection()
            .get_stats(
                std::time::Instant::now(),
                rtc::statistics::StatsSelector::None,
            )
            .await;
        stats.merge_webrtc_report(&report);
        stats.webrtc_snapshot().selected_pair
    }

    pub async fn new(config: &WebRtcConfig, role: PeerRole) -> Result<Arc<Self>> {
        Self::new_inner(config, role, None).await
    }

    pub(crate) async fn new_with_allocated_udp_socket_counter(
        config: &WebRtcConfig,
        role: PeerRole,
        allocated_udp_sockets: Arc<AtomicUsize>,
    ) -> Result<Arc<Self>> {
        Self::new_inner(config, role, Some(allocated_udp_sockets)).await
    }

    async fn new_inner(
        config: &WebRtcConfig,
        role: PeerRole,
        allocated_udp_sockets: Option<Arc<AtomicUsize>>,
    ) -> Result<Arc<Self>> {
        let (channels, receivers, connected_flag, failed_flag, ice_candidates, drops) =
            HandlerChannels::pair(config.handler_channel_capacity);
        let handler = ConnectionHandler::new(channels);
        let pc = match allocated_udp_sockets {
            Some(counter) => {
                builder::build_peer_connection_with_allocated_udp_socket_counter(
                    config, handler, counter,
                )
                .await?
            }
            None => builder::build_peer_connection(config, handler).await?,
        };
        let gather_timeout = Duration::from_secs(config.gather_timeout_secs);

        Ok(Arc::new(Self {
            pc,
            role,
            local_stream_id: format!("rvoip-stream-{}", StreamId::new()),
            gather_rx: Arc::new(AsyncMutex::new(receivers.gather_complete)),
            connected_rx: Arc::new(AsyncMutex::new(receivers.connected)),
            connected_flag,
            closed: AtomicBool::new(false),
            failed_rx: Arc::new(AsyncMutex::new(receivers.failed)),
            failed_flag,
            ice_candidates,
            remote_track_rx: Arc::new(AsyncMutex::new(receivers.remote_track)),
            data_channel_rx: Arc::new(AsyncMutex::new(receivers.data_channel)),
            data_channels_seen: receivers.data_channels_seen,
            local_ice_rx: Arc::new(AsyncMutex::new(receivers.local_ice)),
            local_ice_complete_pending: receivers.local_ice_complete_pending,
            local_ice_overflowed: receivers.local_ice_overflowed,
            local_ice_overflow_reported: AtomicBool::new(false),
            local_audio: SyncMutex::new(None),
            local_audio_ssrc: SyncMutex::new(None),
            outbound_audio_writer: SyncMutex::new(None),
            local_dtmf: SyncMutex::new(None),
            local_dtmf_ssrcs_by_clock: SyncMutex::new(HashMap::new()),
            local_dtmf_codec: SyncMutex::new(None),
            outbound_dtmf_negotiation: SyncMutex::new(OutboundDtmfNegotiation::Pending),
            outbound_audio_mid: SyncMutex::new(None),
            outbound_dtmf_send_capable: AtomicBool::new(true),
            local_video: SyncMutex::new(None),
            local_video_ssrc: SyncMutex::new(None),
            gather_timeout,
            trickle_ice: config.trickle_ice,
            drops,
            audio_capabilities: config.capabilities.audio_codecs.clone(),
            local_audio_codec: SyncMutex::new(None),
            additional_audio: SyncMutex::new(Vec::new()),
            freed_audio_mids: SyncMutex::new(Vec::new()),
            audio_media_started: AtomicBool::new(false),
            audio_send_enabled: AtomicBool::new(true),
        }))
    }

    pub fn role(&self) -> PeerRole {
        self.role
    }

    /// Drop counters for handler event channels (remote_track, data_channel, state).
    pub fn handler_drop_counters(&self) -> &HandlerDropCounters {
        &self.drops
    }

    fn require_role(&self, expected: PeerRole) -> Result<()> {
        if self.role != expected {
            return Err(WebRtcError::WrongRole {
                expected: expected.name(),
                actual: self.role.name(),
            });
        }
        Ok(())
    }

    /// Blocking receive of the next remote track. Returns `None` when the
    /// underlying channel is closed (peer dropped).
    pub async fn recv_remote_track(&self) -> Option<Arc<dyn TrackRemote>> {
        self.remote_track_rx.lock().await.recv().await
    }

    pub fn peer_connection(&self) -> &Arc<dyn PeerConnection> {
        &self.pc
    }

    /// ICE candidates observed during local gathering (full SDP embeds these inline).
    pub fn gathered_ice_candidates(&self) -> Vec<String> {
        self.ice_candidates.candidates()
    }

    /// Add local tracks on an answerer to mirror the remote offer's `m=` sections.
    ///
    /// Also attaches a supplemental RFC 4733 encoding on the same negotiated
    /// audio sender using the remote offer's preferred telephone-event clock
    /// rate. The dynamic payload type is not
    /// committed until it appears unchanged in the completed answer. When the
    /// offer has no telephone-event mapping, no DTMF track is attached and
    /// outbound DTMF fails closed after negotiation.
    pub async fn prepare_answerer_media_for_offer(
        self: &Arc<Self>,
        remote_sdp: &str,
    ) -> Result<()> {
        let offered_dtmf = preferred_telephone_event_codec_in_sdp(remote_sdp);
        if sdp_has_media_line(remote_sdp, "audio") {
            // The local track's encoding must be a codec the offer carries.
            // A re-offer that still carries the existing track's codec keeps
            // it; otherwise the first local capability the offer carries is
            // used (and an existing track with another codec is refused).
            let offered = crate::sdp::session::primary_audio_codecs(remote_sdp)?;
            let existing = self.local_audio_codec.lock().clone();
            let selected = existing
                .filter(|current| {
                    offered
                        .iter()
                        .any(|remote| same_audio_codec(current, remote))
                })
                .or_else(|| {
                    self.audio_capabilities
                        .iter()
                        .find(|local| offered.iter().any(|remote| same_audio_codec(local, remote)))
                        .cloned()
                })
                .ok_or(WebRtcError::IncompatibleCapabilities)?;
            self.add_local_audio_track_for_codec(selected, offered_dtmf.into_iter().collect())
                .await?;
        }
        if sdp_has_media_line(remote_sdp, "video") {
            self.add_local_video_track().await?;
        }
        Ok(())
    }

    /// Apply a remote trickle ICE candidate.
    pub async fn add_remote_ice_candidate(
        self: &Arc<Self>,
        candidate: RTCIceCandidateInit,
    ) -> Result<()> {
        self.pc
            .add_ice_candidate(candidate)
            .await
            .map_err(|e| WebRtcError::Webrtc(format!("add_ice_candidate: {e}")))
    }

    /// Try to receive the next route-owned local ICE event without blocking.
    pub async fn try_recv_local_ice_event(&self) -> Option<LocalIceEvent> {
        if self.local_ice_overflowed.load(Ordering::Acquire)
            && !self
                .local_ice_overflow_reported
                .swap(true, Ordering::AcqRel)
        {
            return Some(LocalIceEvent::Overflow);
        }
        let event = self.local_ice_rx.lock().await.try_recv().ok();
        if event.is_some() {
            return event;
        }
        self.local_ice_complete_pending
            .swap(false, Ordering::AcqRel)
            .then_some(LocalIceEvent::Complete)
    }

    /// Receive the next route-owned local ICE event. Completion and overflow
    /// remain observable even when the bounded candidate channel was full.
    pub async fn recv_local_ice_event(&self) -> Option<LocalIceEvent> {
        loop {
            if self.local_ice_overflowed.load(Ordering::Acquire)
                && !self
                    .local_ice_overflow_reported
                    .swap(true, Ordering::AcqRel)
            {
                return Some(LocalIceEvent::Overflow);
            }
            let mut receiver = self.local_ice_rx.lock().await;
            if let Ok(event) = receiver.try_recv() {
                return Some(event);
            }
            if self
                .local_ice_complete_pending
                .swap(false, Ordering::AcqRel)
            {
                return Some(LocalIceEvent::Complete);
            }
            let event = receiver.recv().await;
            drop(receiver);
            if event.is_some() {
                return event;
            }
            if !(self.local_ice_overflowed.load(Ordering::Acquire)
                && !self.local_ice_overflow_reported.load(Ordering::Acquire))
                && !self.local_ice_complete_pending.load(Ordering::Acquire)
            {
                return None;
            }
        }
    }

    /// Drain all currently-buffered local ICE events without blocking.
    pub async fn drain_local_ice_events(&self) -> Vec<LocalIceEvent> {
        let mut out = Vec::new();
        if self.local_ice_overflowed.load(Ordering::Acquire)
            && !self
                .local_ice_overflow_reported
                .swap(true, Ordering::AcqRel)
        {
            out.push(LocalIceEvent::Overflow);
        }
        let mut rx = self.local_ice_rx.lock().await;
        while let Ok(event) = rx.try_recv() {
            out.push(event);
        }
        if self
            .local_ice_complete_pending
            .swap(false, Ordering::AcqRel)
        {
            out.push(LocalIceEvent::Complete);
        }
        out
    }

    /// Compatibility wrapper returning candidates only. New signalers should
    /// consume [`Self::recv_local_ice_event`] so completion/overflow cannot be
    /// lost.
    pub async fn recv_local_ice(&self) -> Option<RTCIceCandidate> {
        match self.recv_local_ice_event().await? {
            LocalIceEvent::Candidate(candidate) => Some(candidate),
            LocalIceEvent::Complete | LocalIceEvent::Overflow => None,
        }
    }

    /// Compatibility wrapper returning currently buffered candidates only.
    pub async fn drain_local_ice(&self) -> Vec<RTCIceCandidate> {
        self.drain_local_ice_events()
            .await
            .into_iter()
            .filter_map(|event| match event {
                LocalIceEvent::Candidate(candidate) => Some(candidate),
                LocalIceEvent::Complete | LocalIceEvent::Overflow => None,
            })
            .collect()
    }

    /// Ask webrtc-rs to restart ICE (fresh ufrag/pwd on the next offer).
    pub async fn restart_ice(self: &Arc<Self>) -> Result<()> {
        self.pc
            .restart_ice()
            .await
            .map_err(|e| WebRtcError::Webrtc(format!("restart_ice: {e}")))
    }

    async fn wait_gather(&self) -> Result<()> {
        if self.trickle_ice {
            // Trickle mode: return immediately; candidates will arrive via
            // [`Self::recv_local_ice_event`] for the signaler to forward.
            return Ok(());
        }
        let mut rx = self.gather_rx.lock().await;
        tokio::time::timeout(self.gather_timeout, rx.recv())
            .await
            .map_err(|_| WebRtcError::Timeout("ICE gathering"))?
            .ok_or_else(|| WebRtcError::Webrtc("gather channel closed".into()))?;
        Ok(())
    }

    /// Returns true if this peer is in trickle mode.
    pub fn is_trickle(&self) -> bool {
        self.trickle_ice
    }

    /// Add one local audio sender with configured audio and RFC 4733 capability when
    /// outbound DTMF is allowed.
    ///
    /// RFC 4733 is an alternate payload on the regular audio source. It must
    /// use that source's SSRC and sequence/timestamp base, not a second track
    /// or supplemental SSRC that browser SDP never advertises.
    pub async fn add_local_audio_track(self: &Arc<Self>) -> Result<()> {
        let dtmf_codecs = if self.outbound_dtmf_send_capable.load(Ordering::Acquire) {
            unique_telephone_event_clock_mappings()
        } else {
            Vec::new()
        };
        self.add_local_audio_track_with_dtmf(dtmf_codecs).await
    }

    async fn add_local_audio_track_with_dtmf(
        self: &Arc<Self>,
        dtmf_codecs: Vec<TelephoneEventCodec>,
    ) -> Result<()> {
        let codec = self
            .audio_capabilities
            .first()
            .cloned()
            .ok_or(WebRtcError::IncompatibleCapabilities)?;
        self.add_local_audio_track_for_codec(codec, dtmf_codecs)
            .await
    }

    async fn add_local_audio_track_for_codec(
        self: &Arc<Self>,
        codec: CodecInfo,
        dtmf_codecs: Vec<TelephoneEventCodec>,
    ) -> Result<()> {
        if self.local_audio_track().is_some() {
            let existing = self
                .local_audio_codec
                .lock()
                .as_ref()
                .map(audio_encoding_codec)
                .transpose()?
                .ok_or_else(|| WebRtcError::Adapter("missing audio encoding codec".into()))?;
            if !encoding_matches(&existing, &codec) {
                return Err(WebRtcError::Sdp(
                    "renegotiation changed the local audio encoding codec".into(),
                ));
            }
            return dtmf_codecs
                .into_iter()
                .try_for_each(|codec| self.validate_existing_dtmf_clock(codec));
        }
        let encoding_codec = audio_encoding_codec(&codec)?;
        let clock_rate = encoding_codec.clock_rate;
        let ssrc = rand_ssrc();
        let encodings = vec![RTCRtpEncodingParameters {
            rtp_coding_parameters: RTCRtpCodingParameters {
                ssrc: Some(ssrc),
                ..Default::default()
            },
            codec: encoding_codec,
            ..Default::default()
        }];
        let mut dtmf_ssrcs_by_clock = HashMap::new();
        for codec in dtmf_codecs.iter().copied() {
            if codec.clock_rate_hz == 0 {
                return Err(WebRtcError::Sdp(
                    "telephone-event clock rate must be non-zero".into(),
                ));
            }
            if dtmf_ssrcs_by_clock.contains_key(&codec.clock_rate_hz) {
                continue;
            }
            dtmf_ssrcs_by_clock.insert(codec.clock_rate_hz, ssrc);
        }
        let track = Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
            self.local_stream_id.clone(),
            format!("rvoip-track-{ssrc}"),
            "rvoip-audio".into(),
            RtpCodecKind::Audio,
            encodings,
        )));

        self.pc
            .add_track(track.clone() as Arc<dyn TrackLocal>)
            .await?;

        *self.local_audio_codec.lock() = Some(codec);
        *self.local_audio.lock() = Some(Arc::clone(&track));
        *self.local_audio_ssrc.lock() = Some(ssrc);
        *self.outbound_audio_writer.lock() = Some(OutboundAudioRtpWriter::new(
            Arc::clone(&track),
            ssrc,
            clock_rate,
        ));
        if let Some(codec) = dtmf_codecs.first().copied() {
            // Both handles deliberately point at the same TrackLocal and SSRC.
            *self.local_dtmf.lock() = Some(track);
            *self.local_dtmf_ssrcs_by_clock.lock() = dtmf_ssrcs_by_clock;
            *self.local_dtmf_codec.lock() = Some(codec);
        }
        Ok(())
    }

    /// Add another local audio sender, identified by `stream_id`, next to
    /// the primary audio track.
    ///
    /// Each call adds one more `sendonly` `m=audio` section with its own
    /// SSRC; the remote side sees it as a new remote track whose stream
    /// id is `stream_id`. Use it to send several audio sources to one peer,
    /// for example one track per publisher in a multi-party call. The new
    /// section is announced by the next offer, so after the session is up,
    /// follow this with a renegotiation: [`Self::renegotiate_as_offerer`],
    /// or [`Self::create_renegotiation_offer`] on either side.
    ///
    /// The primary audio track must already exist, so it keeps the first
    /// audio section and existing single-track behaviour does not change.
    /// `codec` must be one of the configured audio codecs. Additional tracks
    /// carry no RFC 4733 DTMF. A `stream_id` already in use is refused.
    pub async fn add_local_audio_track_with_id(
        self: &Arc<Self>,
        stream_id: impl Into<String>,
        codec: CodecInfo,
    ) -> Result<LocalAudioTrack> {
        let stream_id = stream_id.into();
        if stream_id.is_empty() {
            return Err(WebRtcError::Adapter(
                "additional audio track needs a non-empty stream id".into(),
            ));
        }
        let primary = self.local_audio_track().ok_or_else(|| {
            WebRtcError::Adapter(
                "add the primary audio track before additional audio tracks".into(),
            )
        })?;
        let encoding_codec = audio_encoding_codec(&codec)?;
        if !self.audio_capabilities.iter().any(|cap| {
            audio_encoding_codec(cap).is_ok_and(|cap| {
                cap.mime_type
                    .eq_ignore_ascii_case(&encoding_codec.mime_type)
                    && cap.clock_rate == encoding_codec.clock_rate
            })
        }) {
            return Err(WebRtcError::IncompatibleCapabilities);
        }
        let primary_stream_id = primary.track().await.stream_id().to_string();
        let primary_ssrc = self.local_audio_ssrc();
        let clock_rate = encoding_codec.clock_rate;
        // Reserve the stream id and SSRC before any await: the entry is
        // listed from here on, so a concurrent call cannot pick either.
        let (info, track_id) = {
            let mut extra = self.additional_audio.lock();
            if stream_id == primary_stream_id
                || extra.iter().any(|entry| entry.info.stream_id == stream_id)
            {
                return Err(WebRtcError::Adapter(format!(
                    "audio stream id {stream_id} is already in use"
                )));
            }
            let mut ssrc = rand_ssrc();
            while Some(ssrc) == primary_ssrc
                || self.local_video_ssrc() == Some(ssrc)
                || extra.iter().any(|entry| entry.info.ssrc == ssrc)
            {
                ssrc = ssrc.wrapping_add(2) | 1;
            }
            let track_id = format!("rvoip-track-{ssrc}");
            let track = Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
                stream_id.clone(),
                track_id.clone(),
                "rvoip-audio".into(),
                RtpCodecKind::Audio,
                vec![RTCRtpEncodingParameters {
                    rtp_coding_parameters: RTCRtpCodingParameters {
                        ssrc: Some(ssrc),
                        ..Default::default()
                    },
                    codec: encoding_codec,
                    ..Default::default()
                }],
            )));
            let info = LocalAudioTrack {
                stream_id,
                track: Arc::clone(&track),
                ssrc,
                codec,
            };
            extra.push(AdditionalAudioSender {
                info: info.clone(),
                track_id: track_id.clone(),
                _writer: OutboundAudioRtpWriter::new(track, ssrc, clock_rate),
            });
            (info, track_id)
        };
        if let Err(error) = self.attach_additional_audio_sender(&info).await {
            self.additional_audio
                .lock()
                .retain(|entry| entry.track_id != track_id);
            return Err(error);
        }
        // A concurrent remove may have dropped the reservation while the
        // sender was being attached; detach the orphaned sender.
        let still_listed = self
            .additional_audio
            .lock()
            .iter()
            .any(|entry| entry.track_id == track_id);
        if !still_listed {
            self.detach_audio_sender(&track_id).await?;
            return Err(WebRtcError::Adapter(format!(
                "audio stream id {} was removed while it was being added",
                info.stream_id
            )));
        }
        Ok(info)
    }

    /// Attach `info`'s track as a send-only sender: on a section a removed
    /// additional track freed, else on a new section.
    async fn attach_additional_audio_sender(&self, info: &LocalAudioTrack) -> Result<()> {
        let track = Arc::clone(&info.track) as Arc<dyn TrackLocal>;
        if self.only_freed_audio_sections_are_idle().await {
            // `add_track` reuses the first idle audio section; every idle
            // one is a section this connection freed, so the new track
            // cannot land on a section the remote peer sends on.
            let sender = self.pc.add_track(track).await?;
            let track_id = sender.track().track().await.track_id().to_string();
            for transceiver in self.pc.get_transceivers().await {
                let Ok(Some(sender)) = transceiver.sender().await else {
                    continue;
                };
                if sender.track().track().await.track_id().as_str() != track_id {
                    continue;
                }
                transceiver
                    .set_direction(RTCRtpTransceiverDirection::Sendonly)
                    .await?;
                if let Ok(Some(mid)) = transceiver.mid().await {
                    self.freed_audio_mids.lock().retain(|freed| *freed != mid);
                }
                break;
            }
            return Ok(());
        }
        // A send-only section: an additional track is a source the peer
        // only receives, so its section offers no receive direction.
        self.pc
            .add_transceiver_from_track(
                track,
                Some(RTCRtpTransceiverInit {
                    direction: RTCRtpTransceiverDirection::Sendonly,
                    streams: vec![info.stream_id.clone()],
                    send_encodings: Vec::new(),
                }),
            )
            .await?;
        Ok(())
    }

    /// True when at least one audio section has no sender and every such
    /// section is one a removed additional track freed.
    async fn only_freed_audio_sections_are_idle(&self) -> bool {
        let freed = self.freed_audio_mids.lock().clone();
        if freed.is_empty() {
            return false;
        }
        let mut idle = 0usize;
        for transceiver in self.pc.get_transceivers().await {
            if matches!(transceiver.sender().await, Ok(Some(_))) {
                continue;
            }
            if matches!(transceiver.mid().await, Ok(Some(mid)) if freed.contains(&mid)) {
                idle += 1;
                continue;
            }
            // Any other idle section must be video, which `add_track` with
            // an audio track never picks.
            let video = match transceiver.receiver().await {
                Ok(Some(receiver)) => receiver.track().kind().await == RtpCodecKind::Video,
                _ => false,
            };
            if !video {
                return false;
            }
        }
        idle > 0
    }

    /// Remove the sender whose track is `track_id`; record its section's
    /// `mid` as free for a later additional track.
    async fn detach_audio_sender(&self, track_id: &str) -> Result<()> {
        for transceiver in self.pc.get_transceivers().await {
            let Ok(Some(sender)) = transceiver.sender().await else {
                continue;
            };
            if sender.track().track().await.track_id().as_str() != track_id {
                continue;
            }
            self.pc.remove_track(&sender).await?;
            if let Ok(Some(mid)) = transceiver.mid().await {
                let mut freed = self.freed_audio_mids.lock();
                if !freed.contains(&mid) {
                    freed.push(mid);
                }
            }
            break;
        }
        Ok(())
    }

    /// The additional audio track added with `stream_id`, if any.
    #[must_use]
    pub fn local_audio_track_with_id(&self, stream_id: &str) -> Option<LocalAudioTrack> {
        self.additional_audio
            .lock()
            .iter()
            .find(|entry| entry.info.stream_id == stream_id)
            .map(|entry| entry.info.clone())
    }

    /// Every additional audio track, in the order they were added. The
    /// primary audio track is not included.
    #[must_use]
    pub fn local_audio_tracks(&self) -> Vec<LocalAudioTrack> {
        self.additional_audio
            .lock()
            .iter()
            .map(|entry| entry.info.clone())
            .collect()
    }

    /// The negotiated SDP `mid` of the additional audio track `stream_id`.
    ///
    /// `None` until a local description has assigned the section a mid, or
    /// when there is no such track.
    pub async fn local_audio_mid_with_id(&self, stream_id: &str) -> Option<String> {
        let track_id = self
            .additional_audio
            .lock()
            .iter()
            .find(|entry| entry.info.stream_id == stream_id)
            .map(|entry| entry.track_id.clone())?;
        for transceiver in self.pc.get_transceivers().await {
            let Ok(Some(sender)) = transceiver.sender().await else {
                continue;
            };
            if sender.track().track().await.track_id().as_str() == track_id {
                return transceiver.mid().await.ok().flatten();
            }
        }
        None
    }

    /// Remove the additional audio track `stream_id`.
    ///
    /// The sender is detached and its section stops sending at the next
    /// renegotiation. Returns `false` when there was no such track.
    pub async fn remove_local_audio_track_with_id(&self, stream_id: &str) -> Result<bool> {
        let removed = {
            let mut extra = self.additional_audio.lock();
            extra
                .iter()
                .position(|entry| entry.info.stream_id == stream_id)
                .map(|index| extra.remove(index))
        };
        let Some(removed) = removed else {
            return Ok(false);
        };
        self.detach_audio_sender(&removed.track_id).await?;
        Ok(true)
    }

    pub(crate) fn selected_audio_payload(
        &self,
        offer: &str,
        answer: &str,
    ) -> Result<crate::sdp::session::NegotiatedAudioPayload> {
        crate::sdp::session::selected_audio_payload(offer, answer, &self.audio_capabilities)
    }

    /// Bind the local audio sender and RTP writer to the codec/PT the
    /// completed offer/answer selected.
    ///
    /// Before media starts, the sender's encoding is switched to the selected
    /// codec and the writer is rebuilt with its RTP clock. Afterwards, a
    /// renegotiation that would change the codec is refused. A transceiver
    /// without a send direction has no usable sender in the RTC core, so it
    /// is skipped rather than required.
    async fn bind_negotiated_audio(&self, offer: &str, answer: &str) -> Result<()> {
        if self.local_audio_track().is_none() {
            return Ok(());
        }
        let audio =
            crate::sdp::session::selected_audio_payload(offer, answer, &self.audio_capabilities)?;
        if self.audio_media_started.load(Ordering::Acquire)
            && self
                .local_audio_codec
                .lock()
                .as_ref()
                .is_none_or(|old| !same_audio_codec(old, &audio.codec))
        {
            return Err(WebRtcError::Sdp(
                "live renegotiation changed the audio encoding codec".into(),
            ));
        }
        let ssrc = self
            .local_audio_ssrc()
            .ok_or_else(|| WebRtcError::Adapter("no local audio SSRC".into()))?;
        let mut found = false;
        let mut send_enabled = false;
        for transceiver in self.pc.get_transceivers().await {
            let Some(sender) = transceiver.sender().await? else {
                continue;
            };
            if sender.track().kind().await != RtpCodecKind::Audio {
                continue;
            }
            // The locked RTC core deliberately makes rtp_sender inaccessible
            // when the desired direction has no send component. The async
            // wrapper can retain its old handle, so inspect direction first.
            let direction = transceiver.direction().await?;
            let current = transceiver.current_direction().await?;
            if !matches!(
                direction,
                RTCRtpTransceiverDirection::Sendrecv | RTCRtpTransceiverDirection::Sendonly
            ) || !matches!(
                current,
                RTCRtpTransceiverDirection::Sendrecv | RTCRtpTransceiverDirection::Sendonly
            ) {
                continue;
            }
            send_enabled = true;
            {
                let mut params = sender.get_parameters().await?;
                if let Some(encoding) = params
                    .encodings
                    .iter_mut()
                    .find(|entry| entry.rtp_coding_parameters.ssrc == Some(ssrc))
                {
                    let selected = audio_encoding_codec(&audio.codec)?;
                    if self.audio_media_started.load(Ordering::Acquire)
                        && !encoding_matches(&encoding.codec, &audio.codec)
                    {
                        return Err(WebRtcError::Sdp(
                            "live renegotiation changed the audio encoding codec".into(),
                        ));
                    }
                    if !params.rtp_parameters.codecs.iter().any(|entry| {
                        entry.payload_type == audio.payload_type
                            && encoding_matches(&entry.rtp_codec, &audio.codec)
                    }) {
                        return Err(WebRtcError::Sdp(
                            "selected audio codec has no negotiated sender binding".into(),
                        ));
                    }
                    encoding.codec = selected;
                    sender.set_parameters(params, None).await?;
                    found = true;
                    break;
                }
            }
        }
        if send_enabled && !found {
            return Err(WebRtcError::Sdp(
                "no audio sender for the negotiated SSRC".into(),
            ));
        }
        if !self.audio_media_started.load(Ordering::Acquire) {
            let track = self
                .local_audio_track()
                .ok_or_else(|| WebRtcError::Adapter("no local audio track".into()))?;
            // No stream may own the old writer before first media activation.
            drop(self.outbound_audio_writer.lock().take());
            let writer = OutboundAudioRtpWriter::new(track, ssrc, audio.codec.clock_rate_hz);
            if writer.clock_rate_hz() != audio.codec.clock_rate_hz {
                return Err(WebRtcError::Sdp(
                    "audio writer clock was already retained by another owner".into(),
                ));
            }
            // A route negotiated without a send direction (a WHEP player)
            // refuses outgoing frames at the writer instead of handing them
            // to a sender that does not exist. Once media is flowing, a
            // direction change (hold/resume renegotiation) leaves the writer
            // alone, so the outbound pump survives a hold.
            writer.set_send_enabled(send_enabled);
            *self.outbound_audio_writer.lock() = Some(writer);
            self.audio_send_enabled
                .store(send_enabled, Ordering::Release);
        }
        *self.local_audio_codec.lock() = Some(audio.codec);
        Ok(())
    }

    /// Check, before a media stream is created, that the bound audio sender's
    /// encoding, negotiated payload type and RTP writer clock all match the
    /// route's codec, and mark audio media as started. A route negotiated
    /// without a send direction has nothing to check.
    pub(crate) async fn validate_outbound_audio_codec(
        &self,
        codec: &CodecInfo,
        payload_type: u8,
    ) -> Result<()> {
        if !self.audio_send_enabled.load(Ordering::Acquire) {
            return Ok(());
        }
        let ssrc = self
            .local_audio_ssrc()
            .ok_or_else(|| WebRtcError::Adapter("no local audio SSRC".into()))?;
        for sender in self.pc.get_senders().await {
            // A sender whose transceiver has no send direction has no
            // parameters; it cannot be the bound audio sender.
            let Ok(params) = sender.get_parameters().await else {
                continue;
            };
            if let Some(encoding) = params
                .encodings
                .iter()
                .find(|entry| entry.rtp_coding_parameters.ssrc == Some(ssrc))
            {
                if !encoding_matches(&encoding.codec, codec)
                    || !params.rtp_parameters.codecs.iter().any(|entry| {
                        entry.payload_type == payload_type
                            && encoding_matches(&entry.rtp_codec, codec)
                    })
                {
                    return Err(WebRtcError::Sdp(
                        "audio sender does not match negotiated media codec or payload".into(),
                    ));
                }
                if self
                    .outbound_audio_writer()
                    .is_none_or(|writer| writer.clock_rate_hz() != codec.clock_rate_hz)
                {
                    return Err(WebRtcError::Sdp(
                        "audio writer clock does not match negotiated codec".into(),
                    ));
                }
                self.audio_media_started.store(true, Ordering::Release);
                return Ok(());
            }
        }
        Err(WebRtcError::Sdp("audio sender is not bound".into()))
    }

    /// Attach one RFC 4733 encoding per unique clock that an offer may
    /// advertise (currently 8 kHz and 48 kHz).
    ///
    /// This compatibility entry point is used by offerers before remote SDP
    /// exists. Answerers use [`Self::add_local_dtmf_track_for_codec`] so the
    /// sender binding has the clock rate selected from the remote offer.
    ///
    /// Idempotent — safe to call multiple times.
    pub async fn add_local_dtmf_track(self: &Arc<Self>) -> Result<()> {
        if self.local_dtmf.lock().is_some() {
            return unique_telephone_event_clock_mappings()
                .into_iter()
                .try_for_each(|codec| self.validate_existing_dtmf_clock(codec));
        }
        if self.local_audio.lock().is_some() {
            return Err(WebRtcError::InvalidState(
                "telephone-event must be configured before adding the audio sender",
            ));
        }
        self.add_local_audio_track_with_dtmf(unique_telephone_event_clock_mappings())
            .await
    }

    /// Attach an RFC 4733 encoding whose codec clock matches the negotiated
    /// remote telephone-event mapping.
    ///
    /// Dynamic payload type is written per RTP packet; sender encoding carries
    /// MIME type and clock rate. Reusing an encoding across a payload-type remap
    /// at the same rate is safe, while silently retaining a differently
    /// clocked track would make SRTP/transceiver filtering nondeterministic.
    pub async fn add_local_dtmf_track_for_codec(
        self: &Arc<Self>,
        codec: TelephoneEventCodec,
    ) -> Result<()> {
        if codec.clock_rate_hz == 0 {
            return Err(WebRtcError::Sdp(
                "telephone-event clock rate must be non-zero".into(),
            ));
        }
        if self.local_dtmf.lock().is_some() {
            return self.validate_existing_dtmf_clock(codec);
        }
        if self.local_audio.lock().is_some() {
            return Err(WebRtcError::InvalidState(
                "telephone-event must be configured before adding the audio sender",
            ));
        }
        self.add_local_audio_track_with_dtmf(vec![codec]).await
    }

    fn validate_existing_dtmf_clock(&self, codec: TelephoneEventCodec) -> Result<()> {
        let clocks = self.local_dtmf_ssrcs_by_clock.lock();
        if clocks.contains_key(&codec.clock_rate_hz) {
            return Ok(());
        }
        let mut bound = clocks.keys().copied().collect::<Vec<_>>();
        bound.sort_unstable();
        Err(WebRtcError::Sdp(format!(
            "telephone-event encoding for {} Hz is unavailable; bound clocks: {bound:?}",
            codec.clock_rate_hz,
        )))
    }

    pub fn local_audio_track(&self) -> Option<Arc<TrackLocalStaticRTP>> {
        self.local_audio.lock().clone()
    }

    /// SSRC of the local audio encoding (for RFC 4733 DTMF).
    pub fn local_audio_ssrc(&self) -> Option<u32> {
        *self.local_audio_ssrc.lock()
    }

    pub(crate) fn outbound_audio_writer(&self) -> Option<Arc<OutboundAudioRtpWriter>> {
        self.outbound_audio_writer.lock().clone()
    }

    /// The shared audio track capable of carrying RFC 4733 payloads.
    /// Returns `None` when telephone-event was not enabled.
    pub fn local_dtmf_track(&self) -> Option<Arc<TrackLocalStaticRTP>> {
        self.local_dtmf.lock().clone()
    }

    /// SSRC of the primary audio source used for RFC 4733 payloads.
    pub fn local_dtmf_ssrc(&self) -> Option<u32> {
        self.local_dtmf_codec()
            .and_then(|codec| self.local_dtmf_ssrc_for_codec(codec))
    }

    pub(crate) fn local_dtmf_ssrc_for_codec(&self, codec: TelephoneEventCodec) -> Option<u32> {
        self.local_dtmf_ssrcs_by_clock
            .lock()
            .get(&codec.clock_rate_hz)
            .copied()
    }

    /// Codec descriptor selected for DTMF diagnostics and sending.
    ///
    /// This is a binding diagnostic, not proof that the current final SDP
    /// negotiated outbound DTMF. Call [`Self::negotiated_outbound_dtmf_codec`]
    /// for the active mapping; it returns `None` after a rejected remap even
    /// though the shared audio source remains attached.
    #[must_use]
    pub fn local_dtmf_codec(&self) -> Option<TelephoneEventCodec> {
        *self.local_dtmf_codec.lock()
    }

    /// Exact outbound telephone-event mapping selected from remote SDP.
    ///
    /// `None` means final SDP is either pending or explicitly unsupported.
    /// Use [`Self::outbound_dtmf_negotiation`] when that distinction matters.
    #[must_use]
    pub fn negotiated_outbound_dtmf_codec(&self) -> Option<TelephoneEventCodec> {
        match self.outbound_dtmf_negotiation() {
            OutboundDtmfNegotiation::Negotiated(codec) => Some(codec),
            OutboundDtmfNegotiation::Pending | OutboundDtmfNegotiation::Unsupported => None,
        }
    }

    /// Final-SDP state used by the outbound DTMF sender.
    #[must_use]
    pub fn outbound_dtmf_negotiation(&self) -> OutboundDtmfNegotiation {
        *self.outbound_dtmf_negotiation.lock()
    }

    /// Exact SDES MID value negotiated for locally-originated audio RTP.
    ///
    /// Primary audio and RFC 4733 telephone events share one SSRC, so this
    /// value is a BUNDLE demux optimization rather than a correctness
    /// requirement. `None` means negotiation is pending, absent, or ambiguous;
    /// outbound RTP is then written without the header extension, exactly as
    /// primary audio is. Whether DTMF may be written at all is decided by
    /// [`Self::outbound_dtmf_negotiation`], not by this value.
    #[must_use]
    pub fn negotiated_outbound_audio_mid(&self) -> Option<String> {
        self.outbound_audio_mid
            .lock()
            .as_ref()
            .map(|binding| binding.value.clone())
    }

    /// Negotiated RFC 8285 one-byte extension ID for the outbound audio MID.
    #[must_use]
    pub fn negotiated_outbound_audio_mid_extension_id(&self) -> Option<u8> {
        self.outbound_audio_mid
            .lock()
            .as_ref()
            .map(|binding| binding.extension_id)
    }

    fn disable_outbound_dtmf(&self) {
        self.outbound_dtmf_send_capable
            .store(false, Ordering::Release);
        *self.outbound_dtmf_negotiation.lock() = OutboundDtmfNegotiation::Unsupported;
        *self.outbound_audio_mid.lock() = None;
        if let Some(writer) = self.outbound_audio_writer() {
            writer.set_mid(None);
        }
    }

    fn begin_outbound_dtmf_renegotiation(&self) {
        if self.outbound_dtmf_send_capable.load(Ordering::Acquire) {
            *self.outbound_dtmf_negotiation.lock() = OutboundDtmfNegotiation::Pending;
            *self.outbound_audio_mid.lock() = None;
            if let Some(writer) = self.outbound_audio_writer() {
                writer.set_mid(None);
            }
        }
    }

    fn final_outbound_dtmf_state(
        &self,
        offer_sdp: &str,
        answer_sdp: &str,
    ) -> Result<OutboundDtmfNegotiation> {
        if !self.outbound_dtmf_send_capable.load(Ordering::Acquire) {
            return Ok(OutboundDtmfNegotiation::Unsupported);
        }
        let Some(codec) = negotiated_telephone_event_codec(offer_sdp, answer_sdp) else {
            return Ok(OutboundDtmfNegotiation::Unsupported);
        };
        if self.local_dtmf.lock().is_none() || self.local_dtmf_ssrc_for_codec(codec).is_none() {
            return Err(WebRtcError::IncompatibleCapabilities);
        }
        Ok(OutboundDtmfNegotiation::Negotiated(codec))
    }

    fn commit_outbound_dtmf_state(
        &self,
        state: OutboundDtmfNegotiation,
        audio_mid: Option<NegotiatedAudioMid>,
    ) {
        if let OutboundDtmfNegotiation::Negotiated(codec) = state {
            // Payload type is a final SDP result, not part of the alpha
            // track's codec binding. Update diagnostics only at this commit
            // boundary; a failed same-clock PT remap retains the old value.
            *self.local_dtmf_codec.lock() = Some(codec);
        }
        if let Some(writer) = self.outbound_audio_writer() {
            writer.set_mid(audio_mid.as_ref().map(|binding| binding.value.clone()));
        }
        *self.outbound_dtmf_negotiation.lock() = state;
        *self.outbound_audio_mid.lock() = audio_mid;
    }

    async fn prepare_send_capable_dtmf_for_offer(self: &Arc<Self>) -> Result<()> {
        // A shared audio source must be marked DTMF-capable for every clock
        // advertised by a send-capable offer. This also covers callers that
        // attached primary audio directly.
        if self.outbound_dtmf_send_capable.load(Ordering::Acquire)
            && self.local_audio.lock().is_some()
            && self.local_dtmf.lock().is_none()
        {
            self.add_local_dtmf_track().await?;
        }
        Ok(())
    }

    /// Add a local VP8 video track (call before offer/answer when video is requested).
    pub async fn add_local_video_track(self: &Arc<Self>) -> Result<()> {
        if self.local_video.lock().is_some() {
            return Ok(());
        }

        let vp8 = RTCRtpCodec {
            mime_type: MIME_TYPE_VP8.to_owned(),
            clock_rate: 90000,
            channels: 0,
            sdp_fmtp_line: String::new(),
            rtcp_feedback: video_track_rtcp_feedback(),
        };
        let ssrc = rand_ssrc();
        let track = Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
            self.local_stream_id.clone(),
            format!("rvoip-vtrack-{ssrc}"),
            "rvoip-video".into(),
            RtpCodecKind::Video,
            vec![RTCRtpEncodingParameters {
                rtp_coding_parameters: RTCRtpCodingParameters {
                    ssrc: Some(ssrc),
                    ..Default::default()
                },
                codec: vp8,
                ..Default::default()
            }],
        )));

        self.pc
            .add_track(track.clone() as Arc<dyn TrackLocal>)
            .await?;

        *self.local_video.lock() = Some(track);
        *self.local_video_ssrc.lock() = Some(ssrc);
        Ok(())
    }

    pub fn local_video_track(&self) -> Option<Arc<TrackLocalStaticRTP>> {
        self.local_video.lock().clone()
    }

    pub fn local_video_ssrc(&self) -> Option<u32> {
        *self.local_video_ssrc.lock()
    }

    /// Create a labeled SCTP data channel (must be called before offer for offerer).
    ///
    /// `opts` controls reliability/ordering/protocol per RFC 8832 §5.1 — see
    /// [`DataChannelOptions`](crate::peer::DataChannelOptions) for the
    /// available knobs (use `DataChannelOptions::reliable()` to match the
    /// previous default behavior).
    pub async fn create_data_channel(
        self: &Arc<Self>,
        label: &str,
        opts: crate::peer::DataChannelOptions,
    ) -> Result<Arc<dyn DataChannel>> {
        opts.validate()?;
        self.pc
            .create_data_channel(label, Some(opts.to_rtc_init()))
            .await
            .map_err(|e| WebRtcError::Webrtc(format!("create_data_channel: {e}")))
    }

    /// Create a labeled SCTP data channel and return the typed
    /// [`RvoipDataChannel`](crate::peer::RvoipDataChannel) wrapper. Use this
    /// in new code; the raw [`Self::create_data_channel`] is preserved for
    /// callers that need the bare trait object.
    pub async fn create_data_channel_typed(
        self: &Arc<Self>,
        label: &str,
        opts: crate::peer::DataChannelOptions,
    ) -> Result<crate::peer::RvoipDataChannel> {
        let dc = self.create_data_channel(label, opts).await?;
        Ok(crate::peer::RvoipDataChannel::new(dc, label.to_string()))
    }

    pub async fn try_recv_data_channel(&self) -> Option<Arc<dyn DataChannel>> {
        self.data_channel_rx.lock().await.try_recv().ok()
    }

    /// Snapshot every remotely-created DataChannel observed by the peer
    /// handler. Adapter-level pumps use this non-consuming view so no channel
    /// is lost when the compatibility receiver is full or another caller has
    /// already drained it.
    pub(crate) fn seen_data_channels(&self) -> Vec<Arc<dyn DataChannel>> {
        self.data_channels_seen.lock().clone()
    }

    /// Remove a closed/rejected channel from the bounded non-consuming
    /// registry so adapter scans cannot resurrect it and a replacement can
    /// use the released slot.
    pub(crate) fn forget_seen_data_channel(&self, target: &Arc<dyn DataChannel>) {
        self.data_channels_seen
            .lock()
            .retain(|channel| !Arc::ptr_eq(channel, target));
    }

    pub async fn wait_data_channel(&self, timeout: Duration) -> Option<Arc<dyn DataChannel>> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(dc) = self.try_recv_data_channel().await {
                return Some(dc);
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Find a remote data channel by label without consuming the legacy
    /// `wait_data_channel` receiver. The handler records every inbound
    /// DataChannel before forwarding it through the older mpsc surface so
    /// adapter observers can coexist with tests and applications that still
    /// receive channels directly.
    pub async fn find_seen_data_channel_by_label(
        &self,
        label: &str,
        timeout: Duration,
    ) -> Option<Arc<dyn DataChannel>> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let snapshot = self.data_channels_seen.lock().clone();
            for dc in snapshot {
                match dc.label().await {
                    Ok(dc_label) if dc_label == label => return Some(dc),
                    Ok(_) => {}
                    Err(err) => {
                        tracing::debug!(error = %err, "failed to read WebRTC data-channel label");
                    }
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Poll for the next data-channel event with a bounded wait.
    ///
    /// webrtc-rs `DataChannel::poll` blocks on an internal channel; use this
    /// helper so callers can enforce deadlines.
    pub async fn poll_data_channel(
        dc: &Arc<dyn DataChannel>,
        timeout: Duration,
    ) -> Option<DataChannelEvent> {
        tokio::time::timeout(timeout, dc.poll())
            .await
            .ok()
            .flatten()
    }

    /// Wait until a data channel reports `OnOpen`.
    pub async fn wait_data_channel_open(
        dc: &Arc<dyn DataChannel>,
        timeout: Duration,
    ) -> Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let state = dc
                .ready_state()
                .await
                .map_err(|e| WebRtcError::Webrtc(format!("data channel ready_state: {e}")))?;
            if state == RTCDataChannelState::Open {
                return Ok(());
            }
            if matches!(
                state,
                RTCDataChannelState::Closing | RTCDataChannelState::Closed
            ) {
                return Err(WebRtcError::Webrtc(
                    "data channel closed before open".into(),
                ));
            }

            if tokio::time::Instant::now() >= deadline {
                return Err(WebRtcError::Timeout("data channel open"));
            }
            let remaining = deadline - tokio::time::Instant::now();
            if let Some(event) =
                Self::poll_data_channel(dc, remaining.min(Duration::from_millis(50))).await
            {
                match event {
                    DataChannelEvent::OnOpen => return Ok(()),
                    DataChannelEvent::OnError => {
                        return Err(WebRtcError::Webrtc("data channel error".into()));
                    }
                    DataChannelEvent::OnClose => {
                        return Err(WebRtcError::Webrtc(
                            "data channel closed before open".into(),
                        ));
                    }
                    _ => {}
                }
            }
        }
    }

    /// Receive the next text message on a data channel.
    pub async fn recv_data_channel_text(
        dc: &Arc<dyn DataChannel>,
        timeout: Duration,
    ) -> Result<String> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if tokio::time::Instant::now() >= deadline {
                return Err(WebRtcError::Timeout("data channel message"));
            }
            let remaining = deadline - tokio::time::Instant::now();
            if let Some(event) =
                Self::poll_data_channel(dc, remaining.min(Duration::from_millis(100))).await
            {
                if let DataChannelEvent::OnMessage(msg) = event {
                    if msg.is_string {
                        return Ok(String::from_utf8_lossy(&msg.data).into_owned());
                    }
                }
            }
        }
    }

    /// Offerer: create offer, set local description, wait for ICE, return SDP string.
    pub async fn create_offer_and_gather(self: &Arc<Self>) -> Result<String> {
        self.require_role(PeerRole::Offerer)?;

        if self.local_audio.lock().is_none() && self.local_video.lock().is_none() {
            self.add_local_audio_track().await?;
        }
        // Any send-capable offerer with audio must prepare its primary source
        // for RFC 4733 before SDP generation. This also covers clients/video
        // routes that pre-attached audio.
        self.prepare_send_capable_dtmf_for_offer().await?;

        let offer = self.pc.create_offer(None).await?;
        self.pc.set_local_description(offer).await?;
        // Setting a new local offer invalidates the final payload mapping until
        // an answer accepts both telephone-event and SDES MID. Do not write
        // using the previous exchange's binding while this offer is pending.
        self.begin_outbound_dtmf_renegotiation();
        self.wait_gather().await?;

        let desc = self
            .pc
            .local_description()
            .await
            .ok_or_else(|| WebRtcError::Sdp("no local description after gather".into()))?;

        sdp_to_string(&desc)
    }

    /// Prepare an offerer for a playback-only exchange such as WHEP.
    ///
    /// A local audio track is retained so the alpha WebRTC engine creates the
    /// corresponding transceiver, but every audio/video transceiver is marked
    /// `recvonly` before SDP generation. The track therefore never authorizes
    /// outbound media while the peer can still receive RTP from the origin.
    pub async fn prepare_receive_only_offer(self: &Arc<Self>) -> Result<()> {
        self.require_role(PeerRole::Offerer)?;
        self.disable_outbound_dtmf();
        if self.local_audio.lock().is_none() {
            self.add_local_audio_track().await?;
        }
        self.set_media_direction(RTCRtpTransceiverDirection::Recvonly, None)
            .await
    }

    /// Prepare an offerer for the WHEP draft-04 server counter-offer path.
    ///
    /// The retained local track is the media source and every media
    /// transceiver is constrained to `sendonly` before the offer is created.
    /// This is deliberately separate from the player-side `recvonly` helper
    /// so signaling role never gets inferred from an application's media
    /// direction.
    pub async fn prepare_send_only_offer(self: &Arc<Self>) -> Result<()> {
        self.require_role(PeerRole::Offerer)?;
        // This path is reserved for WHEP counter-offer playback. Although its
        // media direction is sendonly, application DTMF is not part of WHEP's
        // playback contract and must fail closed.
        self.disable_outbound_dtmf();
        if self.local_audio.lock().is_none() {
            self.add_local_audio_track().await?;
        }
        self.set_media_direction(RTCRtpTransceiverDirection::Sendonly, None)
            .await
    }

    /// Answerer: apply remote offer SDP without creating the answer yet.
    pub async fn apply_remote_offer(self: &Arc<Self>, remote_sdp: &str) -> Result<()> {
        self.require_role(PeerRole::Answerer)?;

        self.prepare_answerer_media_for_offer(remote_sdp).await?;

        let remote = parse_sdp(remote_sdp, RTCSdpType::Offer)?;
        self.pc.set_remote_description(remote).await?;
        Ok(())
    }

    /// Answerer: create answer, gather ICE, return SDP (after [`Self::apply_remote_offer`]).
    pub async fn create_answer_and_gather(self: &Arc<Self>) -> Result<String> {
        self.require_role(PeerRole::Answerer)?;
        self.answer_current_offer().await
    }

    async fn answer_current_offer(self: &Arc<Self>) -> Result<String> {
        let remote = self
            .pc
            .remote_description()
            .await
            .ok_or_else(|| WebRtcError::Sdp("no remote offer before answer".into()))?;
        let offer_sdp = sdp_to_string(&remote)?;
        let answer = self.pc.create_answer(None).await?;
        let provisional_answer_sdp = sdp_to_string(&answer)?;
        // Validate track binding against the actual offer/answer intersection
        // before mutating local signaling state.
        self.final_outbound_dtmf_state(&offer_sdp, &provisional_answer_sdp)?;
        self.pc.set_local_description(answer).await?;
        self.wait_gather().await?;

        let desc = self
            .pc
            .local_description()
            .await
            .ok_or_else(|| WebRtcError::Sdp("no local description after gather".into()))?;
        let answer_sdp = sdp_to_string(&desc)?;
        let final_dtmf = self.final_outbound_dtmf_state(&offer_sdp, &answer_sdp)?;
        let audio_mid = negotiated_sdes_mid_for_outbound_audio(&offer_sdp, &answer_sdp, false);
        self.bind_negotiated_audio(&offer_sdp, &answer_sdp).await?;
        self.commit_outbound_dtmf_state(final_dtmf, audio_mid);
        Ok(answer_sdp)
    }

    /// Answerer: apply remote offer, create answer, gather, return local SDP.
    pub async fn accept_offer_and_gather(self: &Arc<Self>, remote_sdp: &str) -> Result<String> {
        self.apply_remote_offer(remote_sdp).await?;
        self.create_answer_and_gather().await
    }

    /// Answerer: ICE restart / renegotiation — new remote offer → fresh answer SDP.
    pub async fn renegotiate_as_answerer(self: &Arc<Self>, remote_sdp: &str) -> Result<String> {
        self.require_role(PeerRole::Answerer)?;

        self.prepare_answerer_media_for_offer(remote_sdp).await?;
        let remote = parse_sdp(remote_sdp, RTCSdpType::Offer)?;
        self.pc.set_remote_description(remote).await?;
        self.create_answer_and_gather().await
    }

    /// Create a new offer on an established connection, whichever side
    /// made the first offer.
    ///
    /// Use it when this side has a change to announce, for example a track
    /// added with [`Self::add_local_audio_track_with_id`] on the side that
    /// answered the first offer. Signaling must be stable. Apply the peer's
    /// answer with [`Self::set_remote_answer`], or undo the offer with
    /// [`Self::rollback_local`] when the peer does not answer.
    pub async fn create_renegotiation_offer(self: &Arc<Self>) -> Result<String> {
        if !self.signaling_is_stable().await {
            return Err(WebRtcError::InvalidState(
                "renegotiation offer needs stable signaling",
            ));
        }
        if self.local_description_sdp().await.is_none() {
            return Err(WebRtcError::InvalidState(
                "renegotiation offer needs a completed first negotiation",
            ));
        }
        self.prepare_send_capable_dtmf_for_offer().await?;
        let offer = self.pc.create_offer(None).await?;
        self.pc.set_local_description(offer).await?;
        self.begin_outbound_dtmf_renegotiation();
        self.wait_gather().await?;
        let desc = self
            .pc
            .local_description()
            .await
            .ok_or_else(|| WebRtcError::Sdp("no local description after gather".into()))?;
        sdp_to_string(&desc)
    }

    /// Answer a new offer from the peer on an established connection,
    /// whichever side made the first offer, and return the answer SDP.
    ///
    /// The counterpart of [`Self::create_renegotiation_offer`]: a browser
    /// that made the first offer uses it to accept the server's re-offer.
    /// Signaling must be stable (a polite peer rolls back its own pending
    /// offer first with [`Self::rollback_local`]).
    pub async fn answer_renegotiation_offer(self: &Arc<Self>, remote_sdp: &str) -> Result<String> {
        if !self.signaling_is_stable().await {
            return Err(WebRtcError::InvalidState(
                "answering a renegotiation offer needs stable signaling",
            ));
        }
        self.prepare_answerer_media_for_offer(remote_sdp).await?;
        let remote = parse_sdp(remote_sdp, RTCSdpType::Offer)?;
        self.pc.set_remote_description(remote).await?;
        self.answer_current_offer().await
    }

    async fn local_description_sdp(&self) -> Option<String> {
        let desc = self.pc.current_local_description().await?;
        sdp_to_string(&desc).ok()
    }

    /// Offerer: ICE restart — create a fresh offer SDP after the session is up.
    pub async fn renegotiate_as_offerer(self: &Arc<Self>) -> Result<String> {
        self.require_role(PeerRole::Offerer)?;
        self.prepare_send_capable_dtmf_for_offer().await?;

        let offer = self.pc.create_offer(None).await?;
        self.pc.set_local_description(offer).await?;
        self.begin_outbound_dtmf_renegotiation();
        self.wait_gather().await?;

        let desc = self
            .pc
            .local_description()
            .await
            .ok_or_else(|| WebRtcError::Sdp("no local description after gather".into()))?;

        sdp_to_string(&desc)
    }

    /// Offerer: apply remote answer after signaling exchange.
    pub async fn set_remote_answer(self: &Arc<Self>, remote_sdp: &str) -> Result<()> {
        let local = self
            .pc
            .local_description()
            .await
            .ok_or_else(|| WebRtcError::Sdp("no local offer before remote answer".into()))?;
        let offer_sdp = sdp_to_string(&local)?;
        let final_dtmf = self.final_outbound_dtmf_state(&offer_sdp, remote_sdp)?;
        let audio_mid = negotiated_sdes_mid_for_outbound_audio(&offer_sdp, remote_sdp, true);
        let remote = parse_sdp(remote_sdp, RTCSdpType::Answer)?;
        self.pc.set_remote_description(remote).await?;
        self.bind_negotiated_audio(&offer_sdp, remote_sdp).await?;
        self.commit_outbound_dtmf_state(final_dtmf, audio_mid);
        Ok(())
    }

    /// Complete the WHEP draft-04 server counter-offer flow on the same peer.
    ///
    /// The player starts as JSEP offerer, rolls that pending offer back, then
    /// answers the server's offer as `recvonly`. `PeerRole` remains the stable
    /// application ownership role; this method is the one deliberate JSEP role
    /// transition supported on an outbound player connection.
    pub async fn answer_counter_offer_after_rollback(
        self: &Arc<Self>,
        remote_sdp: &str,
    ) -> Result<String> {
        self.require_role(PeerRole::Offerer)?;
        let remote = parse_sdp(remote_sdp, RTCSdpType::Offer)?;
        self.rollback_local().await?;
        self.pc.set_remote_description(remote).await?;
        self.set_media_direction(RTCRtpTransceiverDirection::Recvonly, None)
            .await?;
        let answer = self.pc.create_answer(None).await?;
        let provisional_answer_sdp = sdp_to_string(&answer)?;
        self.final_outbound_dtmf_state(remote_sdp, &provisional_answer_sdp)?;
        self.pc.set_local_description(answer).await?;
        self.wait_gather().await?;
        let description =
            self.pc.local_description().await.ok_or_else(|| {
                WebRtcError::Sdp("no local counter-offer answer after gather".into())
            })?;
        let answer_sdp = sdp_to_string(&description)?;
        let final_dtmf = self.final_outbound_dtmf_state(remote_sdp, &answer_sdp)?;
        let audio_mid = negotiated_sdes_mid_for_outbound_audio(remote_sdp, &answer_sdp, false);
        self.bind_negotiated_audio(remote_sdp, &answer_sdp).await?;
        self.commit_outbound_dtmf_state(final_dtmf, audio_mid);
        Ok(answer_sdp)
    }

    /// G3 — true when the underlying peer connection has no pending local or
    /// remote description (W3C "stable" signaling state). Used by the
    /// perfect-negotiation helper to decide whether an incoming offer
    /// collides with our own pending offer.
    pub async fn signaling_is_stable(&self) -> bool {
        self.pc.pending_local_description().await.is_none()
            && self.pc.pending_remote_description().await.is_none()
    }

    /// G11 — SDP rollback (JSEP §4.1.10.2).
    ///
    /// Used by the perfect-negotiation pattern to undo an unfinished local
    /// offer when a competing remote offer arrives. Calls
    /// `setLocalDescription({ type: "rollback" })` on the underlying
    /// webrtc-rs peer connection. Returns `Err(InvalidState)` if the
    /// signaling state is `stable` (nothing to rollback).
    pub async fn rollback_local(self: &Arc<Self>) -> Result<()> {
        let rollback = rtc::peer_connection::sdp::RTCSessionDescription::rollback(None)
            .map_err(|e| WebRtcError::Webrtc(format!("build rollback: {e}")))?;
        self.pc.set_local_description(rollback).await.map_err(|e| {
            // Translate the "already stable" error into our typed variant.
            let msg = e.to_string();
            if msg.contains("InvalidModificationError")
                || msg.contains("InvalidState")
                || msg.contains("stable")
            {
                WebRtcError::InvalidState("rollback called in stable signaling state")
            } else {
                WebRtcError::Webrtc(format!("rollback: {e}"))
            }
        })?;
        Ok(())
    }

    /// Returns true once ICE/DTLS has reached `Connected`.
    pub fn is_connected(&self) -> bool {
        self.connected_flag.load(Ordering::Acquire) && !self.closed.load(Ordering::Acquire)
    }

    /// Wait until `RTCPeerConnectionState::Connected` or timeout.
    ///
    /// Multiple concurrent waiters are supported — connection state is tracked
    /// via a shared flag in addition to the one-shot handler channel.
    pub async fn wait_connected(self: &Arc<Self>, timeout: Duration) -> Result<()> {
        if self.is_connected() {
            return Ok(());
        }
        if self.failed_flag.load(Ordering::Acquire) {
            return Err(WebRtcError::Webrtc("peer connection failed".into()));
        }

        let closed = || WebRtcError::Webrtc("peer connection closed".into());
        if self.closed.load(Ordering::Acquire) {
            return Err(closed());
        }

        let connected_rx = Arc::clone(&self.connected_rx);
        let failed_rx = Arc::clone(&self.failed_rx);
        let connected_flag = Arc::clone(&self.connected_flag);
        let failed_flag = Arc::clone(&self.failed_flag);

        tokio::time::timeout(timeout, async move {
            loop {
                if self.closed.load(Ordering::Acquire) {
                    return Err(closed());
                }
                if connected_flag.load(Ordering::Acquire) {
                    return Ok(());
                }
                if failed_flag.load(Ordering::Acquire) {
                    return Err(WebRtcError::Webrtc("peer connection failed".into()));
                }

                tokio::select! {
                    msg = async {
                        connected_rx.lock().await.recv().await
                    } => {
                        // The notification may predate a local close.
                        if msg.is_some() && !self.closed.load(Ordering::Acquire) {
                            connected_flag.store(true, Ordering::Release);
                            return Ok(());
                        }
                    }
                    msg = async {
                        failed_rx.lock().await.recv().await
                    } => {
                        if msg.is_some() {
                            failed_flag.store(true, Ordering::Release);
                            return Err(WebRtcError::Webrtc("peer connection failed".into()));
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            }
        })
        .await
        .map_err(|_| WebRtcError::Timeout("peer connection"))?
    }

    pub async fn close(&self) -> Result<()> {
        self.closed.store(true, Ordering::Release);
        self.pc.close().await?;
        Ok(())
    }

    /// Poll the handler for the next remote track (non-blocking).
    pub async fn try_recv_remote_track(&self) -> Option<Arc<dyn TrackRemote>> {
        self.remote_track_rx.lock().await.try_recv().ok()
    }

    /// Discover a remote track of `kind` from transceivers.
    pub async fn discover_remote_track(&self, kind: RtpCodecKind) -> Option<Arc<dyn TrackRemote>> {
        for tx in self.pc.get_transceivers().await {
            let Ok(Some(receiver)) = tx.receiver().await else {
                continue;
            };
            let track = receiver.track().clone();
            if track.kind().await == kind {
                return Some(track);
            }
        }
        None
    }

    /// Discover a remote audio track from transceivers (fallback when `on_track`
    /// fired before the consumer started listening).
    pub async fn discover_remote_audio_track(&self) -> Option<Arc<dyn TrackRemote>> {
        self.discover_remote_track(RtpCodecKind::Audio).await
    }

    pub async fn discover_remote_video_track(&self) -> Option<Arc<dyn TrackRemote>> {
        self.discover_remote_track(RtpCodecKind::Video).await
    }

    /// Wait up to `timeout` for the first remote track of `kind`.
    pub async fn wait_remote_track_kind(
        &self,
        kind: RtpCodecKind,
        timeout: Duration,
    ) -> Option<Arc<dyn TrackRemote>> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(track) = self.try_recv_remote_track().await {
                if track.kind().await == kind {
                    return Some(track);
                }
            }
            if let Some(track) = self.discover_remote_track(kind).await {
                return Some(track);
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Wait up to `timeout` for the first remote audio track.
    pub async fn wait_remote_track(&self, timeout: Duration) -> Option<Arc<dyn TrackRemote>> {
        self.wait_remote_track_kind(RtpCodecKind::Audio, timeout)
            .await
    }

    pub async fn wait_remote_video_track(&self, timeout: Duration) -> Option<Arc<dyn TrackRemote>> {
        self.wait_remote_track_kind(RtpCodecKind::Video, timeout)
            .await
    }

    /// Returns whether a remote track of each kind has been observed.
    pub async fn remote_media_ready(&self) -> (bool, bool) {
        let audio = self
            .discover_remote_track(RtpCodecKind::Audio)
            .await
            .is_some();
        let video = self
            .discover_remote_track(RtpCodecKind::Video)
            .await
            .is_some();
        (audio, video)
    }

    /// Send silent RTP until `receiver` observes a remote track (webrtc-rs fires
    /// `on_track` only after the first inbound RTP packet).
    pub async fn prime_remote_track(
        sender: &Arc<Self>,
        receiver: &Arc<Self>,
        timeout: Duration,
    ) -> Option<Arc<dyn TrackRemote>> {
        let writer = sender.outbound_audio_writer()?;
        let deadline = tokio::time::Instant::now() + timeout;

        while tokio::time::Instant::now() < deadline {
            if let Some(track) = receiver.wait_remote_track(Duration::from_millis(50)).await {
                return Some(track);
            }

            let _ = writer
                .write_audio(
                    crate::peer::builder::OPUS_PAYLOAD_TYPE,
                    0,
                    crate::media::pump::silent_opus_payload(),
                )
                .await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        None
    }

    /// Send silent audio + optional VP8 RTP until the receiver observes remote tracks.
    pub async fn prime_remote_media(
        sender: &Arc<Self>,
        receiver: &Arc<Self>,
        include_video: bool,
        timeout: Duration,
    ) -> (Option<Arc<dyn TrackRemote>>, Option<Arc<dyn TrackRemote>>) {
        use webrtc::media_stream::track_local::TrackLocal;

        let audio_writer = sender.outbound_audio_writer();
        let video_local = if include_video {
            sender.local_video_track()
        } else {
            None
        };
        let video_ssrc = sender.local_video_ssrc();

        let mut seq: u16 = 1;
        let deadline = tokio::time::Instant::now() + timeout;

        while tokio::time::Instant::now() < deadline {
            let (audio_ready, video_ready) = receiver.remote_media_ready().await;
            if audio_ready && (!include_video || video_ready) {
                break;
            }

            if let Some(writer) = &audio_writer {
                let _ = writer
                    .write_audio(
                        crate::peer::builder::OPUS_PAYLOAD_TYPE,
                        0,
                        crate::media::pump::silent_opus_payload(),
                    )
                    .await;
            }
            if let (Some(track), Some(ssrc)) = (&video_local, video_ssrc) {
                let pkt = crate::media::pump::silent_vp8_rtp_packet_for_ssrc(
                    ssrc,
                    seq,
                    seq as u32 * 3000,
                );
                let _ = track.write_rtp(pkt).await;
            }
            seq = seq.wrapping_add(1);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        (
            receiver.discover_remote_track(RtpCodecKind::Audio).await,
            if include_video {
                receiver.discover_remote_track(RtpCodecKind::Video).await
            } else {
                None
            },
        )
    }

    /// Block until the peer connection reports `Failed` (polls; does not hold locks across await).
    pub async fn wait_failed(&self) {
        loop {
            if self.failed_flag.load(Ordering::Acquire) {
                break;
            }
            if self.failed_rx.lock().await.try_recv().is_ok() {
                self.failed_flag.store(true, Ordering::Release);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Trigger the same state observed from a peer-connection `Failed`
    /// callback. Available only to integration tests that exercise the
    /// adapter's production failure watcher and terminal delivery path.
    #[cfg(feature = "test-hooks")]
    pub(crate) fn inject_failure_for_test(&self) {
        self.failed_flag.store(true, Ordering::Release);
    }

    /// Hold: mute local track; best-effort recvonly on audio transceivers.
    pub async fn hold_audio(&self) -> Result<()> {
        if let Some(track) = self.local_audio_track() {
            let _ = tokio::time::timeout(Duration::from_millis(500), track.set_muted(true)).await;
        }
        let _ = tokio::time::timeout(
            Duration::from_millis(500),
            self.set_audio_direction(RTCRtpTransceiverDirection::Recvonly),
        )
        .await;
        Ok(())
    }

    /// Resume: unmute local track; best-effort sendrecv on audio transceivers.
    pub async fn resume_audio(&self) -> Result<()> {
        if let Some(track) = self.local_audio_track() {
            let _ = tokio::time::timeout(Duration::from_millis(500), track.set_muted(false)).await;
        }
        let _ = tokio::time::timeout(
            Duration::from_millis(500),
            self.set_audio_direction(RTCRtpTransceiverDirection::Sendrecv),
        )
        .await;
        Ok(())
    }

    async fn set_audio_direction(&self, direction: RTCRtpTransceiverDirection) -> Result<()> {
        self.set_media_direction(direction, Some(RtpCodecKind::Audio))
            .await
    }

    async fn set_media_direction(
        &self,
        direction: RTCRtpTransceiverDirection,
        kind: Option<RtpCodecKind>,
    ) -> Result<()> {
        for tx in self.pc.get_transceivers().await {
            let transceiver_kind = if let Some(sender) = tx.sender().await? {
                Some(sender.track().kind().await)
            } else if let Some(receiver) = tx.receiver().await? {
                Some(receiver.track().kind().await)
            } else {
                None
            };
            if kind.is_none() || transceiver_kind == kind {
                tx.set_direction(direction).await?;
            }
        }
        Ok(())
    }
}

fn unique_telephone_event_clock_mappings() -> Vec<TelephoneEventCodec> {
    let mut mappings = Vec::new();
    for (payload_type, clock_rate_hz) in TELEPHONE_EVENT_MAPPINGS {
        if mappings
            .iter()
            .any(|codec: &TelephoneEventCodec| codec.clock_rate_hz == clock_rate_hz)
        {
            continue;
        }
        mappings.push(TelephoneEventCodec::new(payload_type, clock_rate_hz));
    }
    mappings
}

fn rand_ssrc() -> u32 {
    use std::time::{SystemTime, UNIX_EPOCH};
    (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos()
        % u32::MAX) as u32
        | 1
}

/// In-process offer/answer between two peer connections (loopback UDP).
pub async fn connect_loopback(
    config: &WebRtcConfig,
) -> Result<(Arc<RvoipPeerConnection>, Arc<RvoipPeerConnection>)> {
    let offerer = RvoipPeerConnection::new(config, PeerRole::Offerer).await?;
    let answerer = RvoipPeerConnection::new(config, PeerRole::Answerer).await?;

    let offer_sdp = offerer.create_offer_and_gather().await?;
    let answer_sdp = answerer.accept_offer_and_gather(&offer_sdp).await?;
    offerer.set_remote_answer(&answer_sdp).await?;

    let timeout = Duration::from_secs(config.connection_timeout_secs);
    tokio::try_join!(
        offerer.wait_connected(timeout),
        answerer.wait_connected(timeout)
    )?;

    Ok((offerer, answerer))
}

#[cfg(test)]
mod negotiated_encoding_tests {
    use super::*;

    fn codec(name: &str, clock: u32, channels: u8) -> CodecInfo {
        CodecInfo {
            name: name.into(),
            clock_rate_hz: clock,
            channels,
            fmtp: None,
            payload_type: None,
        }
    }

    #[test]
    fn primary_encoding_uses_negotiated_pcmu_or_opus_clock() {
        let pcmu = audio_encoding_codec(&codec("g.711-mu", 8_000, 1)).unwrap();
        assert_eq!(
            (pcmu.mime_type.as_str(), pcmu.clock_rate, pcmu.channels),
            ("audio/PCMU", 8_000, 1)
        );
        let opus = audio_encoding_codec(&codec("opus", 48_000, 2)).unwrap();
        assert_eq!(
            (opus.mime_type.as_str(), opus.clock_rate, opus.channels),
            ("audio/opus", 48_000, 2)
        );
        assert!(!encoding_matches(&opus, &codec("g.711-mu", 8_000, 1)));
        assert!(audio_encoding_codec(&codec("g.711-mu", 48_000, 1)).is_err());
    }

    #[tokio::test]
    async fn answerer_pcmu_static_offer_builds_pcmu_encoding_and_rejects_changed_codec() {
        let mut config = WebRtcConfig::loopback();
        config.capabilities.audio_codecs = vec![codec("g.711-mu", 8_000, 1)];
        let peer = RvoipPeerConnection::new(&config, PeerRole::Answerer)
            .await
            .unwrap();
        let offer = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 0\r\nc=IN IP4 127.0.0.1\r\n";
        peer.prepare_answerer_media_for_offer(offer).await.unwrap();
        let track = peer.local_audio_track().unwrap();
        let actual = track.codec(peer.local_audio_ssrc().unwrap()).await.unwrap();
        assert!(encoding_matches(&actual, &codec("g.711-mu", 8_000, 1)));
        assert!(peer
            .validate_outbound_audio_codec(&codec("opus", 48_000, 2), 111)
            .await
            .is_err());
        assert!(peer
            .add_local_audio_track_for_codec(codec("opus", 48_000, 2), Vec::new())
            .await
            .is_err());
        peer.close().await.unwrap();
    }

    /// `hold_renegotiate` (on by default) renegotiates the audio transceiver
    /// to recvonly while a stream's outbound pump is running. That must not
    /// disable the writer, or the pump stops on its next frame and audio
    /// never comes back after resume.
    #[tokio::test]
    async fn hold_renegotiation_after_media_start_keeps_the_writer_enabled() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (offerer, answerer) = connect_loopback(&WebRtcConfig::loopback())
            .await
            .expect("loopback");
        let codec = offerer
            .local_audio_codec
            .lock()
            .clone()
            .expect("negotiated audio codec");
        let payload_type = codec.payload_type.expect("negotiated payload type");
        offerer
            .validate_outbound_audio_codec(&codec, payload_type)
            .await
            .expect("bound sender matches the negotiated codec");

        offerer.hold_audio().await.expect("hold");
        let offer = offerer.renegotiate_as_offerer().await.expect("hold offer");
        let answer = answerer
            .renegotiate_as_answerer(&offer)
            .await
            .expect("hold answer");
        offerer
            .set_remote_answer(&answer)
            .await
            .expect("hold renegotiation");

        let writer = offerer.outbound_audio_writer().expect("writer");
        assert!(writer.ensure_send_enabled().is_ok());
        offerer.close().await.unwrap();
        answerer.close().await.unwrap();
    }
}

#[cfg(test)]
mod close_state_tests {
    use super::*;

    #[tokio::test]
    async fn a_closed_peer_is_not_connected() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (offerer, answerer) = connect_loopback(&WebRtcConfig::loopback())
            .await
            .expect("loopback");
        assert!(offerer.is_connected());

        offerer.close().await.expect("close");
        assert!(!offerer.is_connected());
        assert!(matches!(
            offerer.wait_connected(Duration::from_secs(5)).await,
            Err(WebRtcError::Webrtc(_))
        ));
        assert!(answerer.is_connected());
        answerer.close().await.expect("close");
    }

    #[tokio::test]
    async fn close_releases_a_pending_wait_connected() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let peer = RvoipPeerConnection::new(&WebRtcConfig::loopback(), PeerRole::Offerer)
            .await
            .expect("peer");
        let waiter = tokio::spawn({
            let peer = Arc::clone(&peer);
            async move { peer.wait_connected(Duration::from_secs(30)).await }
        });
        tokio::task::yield_now().await;
        peer.close().await.expect("close");
        let result = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("close must release the waiter")
            .expect("waiter");
        assert!(matches!(result, Err(WebRtcError::Webrtc(_))));
    }
}

#[cfg(test)]
mod av_sync_tests {
    use super::*;
    use std::collections::HashSet;

    #[tokio::test]
    async fn audio_and_video_share_one_stream_identity_per_peer() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut identities = HashSet::new();
        for _ in 0..2 {
            let peer = RvoipPeerConnection::new(&WebRtcConfig::loopback(), PeerRole::Offerer)
                .await
                .expect("peer");
            peer.add_local_audio_track().await.expect("audio");
            peer.add_local_video_track().await.expect("video");
            let offer = peer.pc.create_offer(None).await.expect("offer");
            let sdp = sdp_to_string(&offer).expect("SDP");
            peer.close().await.expect("close");

            let cnames: HashSet<_> = sdp
                .lines()
                .filter(|line| line.starts_with("a=ssrc:"))
                .filter_map(|line| line.split_once(" cname:"))
                .map(|(_, cname)| cname.trim().to_owned())
                .collect();
            assert_eq!(cnames.len(), 1, "one CNAME for audio and video: {cnames:?}");
            let msids: Vec<_> = sdp
                .lines()
                .filter_map(|line| line.strip_prefix("a=msid:"))
                .filter_map(|msid| msid.split_once(' '))
                .collect();
            assert_eq!(msids.len(), 2);
            assert_eq!(msids[0].0, msids[1].0, "one MediaStream");
            assert_ne!(msids[0].1, msids[1].1, "two tracks");
            identities.extend(cnames);
        }
        assert_eq!(identities.len(), 2, "peers must not share a CNAME");
    }
}
