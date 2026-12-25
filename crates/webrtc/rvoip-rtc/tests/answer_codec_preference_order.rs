use rtc::peer_connection::configuration::media_engine::MediaEngine;
use rtc::peer_connection::{RTCPeerConnection, RTCPeerConnectionBuilder};
use rtc::rtp_transceiver::rtp_sender::{
    RTCPFeedback, RTCRtpCodec, RTCRtpCodecParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use rtc::rtp_transceiver::{RTCRtpTransceiverDirection, RTCRtpTransceiverInit};
use std::time::Instant;

fn audio_formats(sdp: &str) -> Vec<String> {
    sdp.lines()
        .find(|line| line.starts_with("m=audio "))
        .expect("SDP contains an audio media section")
        .split_whitespace()
        .skip(3)
        .map(str::to_owned)
        .collect()
}

#[test]
fn answer_preserves_remote_audio_codec_preference_order() {
    let mut offer_media = MediaEngine::default();
    offer_media
        .register_default_codecs()
        .expect("register offer codecs");
    let mut offerer = RTCPeerConnectionBuilder::new()
        .with_media_engine(offer_media)
        .build(Instant::now())
        .expect("build offerer");
    offerer
        .add_transceiver_from_kind(RtpCodecKind::Audio, None)
        .expect("add offerer audio transceiver");

    let mut answer_media = MediaEngine::default();
    answer_media
        .register_default_codecs()
        .expect("register answer codecs");
    let mut answerer = RTCPeerConnectionBuilder::new()
        .with_media_engine(answer_media)
        .build(Instant::now())
        .expect("build answerer");

    let offer = offerer.create_offer(None).expect("create offer");
    let offered_formats = audio_formats(&offer.sdp);
    offerer
        .set_local_description(Instant::now(), offer.clone())
        .expect("set offer locally");
    answerer
        .set_remote_description(Instant::now(), offer)
        .expect("set remote offer");

    let answer = answerer.create_answer(None).expect("create answer");
    let answered_formats = audio_formats(&answer.sdp);

    assert_eq!(answered_formats, offered_formats);
    assert_eq!(answered_formats.first().map(String::as_str), Some("111"));
}

#[test]
fn answerer_sender_keeps_only_the_negotiated_rtcp_feedback() {
    fn feedback(typ: &str, parameter: &str) -> RTCPFeedback {
        RTCPFeedback {
            typ: typ.to_owned(),
            parameter: parameter.to_owned(),
        }
    }
    fn peer(payload_type: u8, rtcp_feedback: Vec<RTCPFeedback>) -> RTCPeerConnection {
        let codec = RTCRtpCodec {
            mime_type: "video/VP8".to_owned(),
            clock_rate: 90_000,
            rtcp_feedback,
            ..Default::default()
        };
        let mut media = MediaEngine::default();
        media
            .register_codec(
                RTCRtpCodecParameters {
                    payload_type,
                    rtp_codec: codec.clone(),
                },
                RtpCodecKind::Video,
            )
            .expect("register VP8");
        let mut peer = RTCPeerConnectionBuilder::new()
            .with_media_engine(media)
            .build(Instant::now())
            .expect("build peer");
        peer.add_transceiver_from_kind(
            RtpCodecKind::Video,
            Some(RTCRtpTransceiverInit {
                direction: RTCRtpTransceiverDirection::Sendrecv,
                streams: vec![],
                send_encodings: vec![RTCRtpEncodingParameters {
                    codec,
                    ..Default::default()
                }],
            }),
        )
        .expect("add video transceiver");
        peer
    }

    // The offer carries `rrtr`, which the answerer does not support.
    let supported = vec![feedback("nack", ""), feedback("nack", "pli")];
    let mut offered = vec![feedback("rrtr", "")];
    offered.extend(supported.clone());
    let mut offerer = peer(100, offered);
    let mut answerer = peer(96, supported.clone());

    let offer = offerer.create_offer(None).expect("create offer");
    assert!(offer.sdp.contains("a=rtcp-fb:100 rrtr"));
    offerer
        .set_local_description(Instant::now(), offer.clone())
        .expect("set offer locally");
    answerer
        .set_remote_description(Instant::now(), offer)
        .expect("set remote offer");
    let answer = answerer.create_answer(None).expect("create answer");
    assert!(!answer.sdp.contains("rrtr"));
    answerer
        .set_local_description(Instant::now(), answer)
        .expect("set answer locally");

    let id = answerer.get_transceivers().next().expect("transceiver");
    let sender = answerer
        .rtp_transceiver(id)
        .and_then(|transceiver| transceiver.sender())
        .expect("sender");
    let parameters = answerer
        .rtp_sender(sender)
        .expect("sender")
        .get_parameters()
        .clone();
    let codecs = parameters.rtp_parameters.codecs;
    assert_eq!(codecs.len(), 1);
    assert_eq!(codecs[0].payload_type, 100);
    assert_eq!(codecs[0].rtp_codec.rtcp_feedback, supported);
}
