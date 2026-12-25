//! `on_track` must hand over a track that already names its SSRC and codec.

use super::*;
use crate::media_stream::track_local::{TrackLocal, static_rtp::TrackLocalStaticRTP};
use crate::peer_connection::{PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler};
use rtc::peer_connection::configuration::media_engine::MediaEngine;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters,
    RtpCodecKind,
};
use tokio::sync::mpsc;
use tokio::time::timeout;

const SSRC: u32 = 12_345;
const WAIT: Duration = Duration::from_secs(10);

struct Handler {
    gathered: mpsc::Sender<()>,
    opened: mpsc::Sender<(Vec<u32>, Option<RTCRtpCodec>)>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gathered.try_send(());
        }
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        let ssrcs = track.ssrcs().await;
        let codec = track.codec(SSRC).await;
        let _ = self.opened.try_send((ssrcs, codec));
    }
}

fn pcmu() -> RTCRtpCodecParameters {
    RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec {
            mime_type: "audio/PCMU".into(),
            clock_rate: 8_000,
            ..Default::default()
        },
        payload_type: 0,
    }
}

async fn peer(
    opened: mpsc::Sender<(Vec<u32>, Option<RTCRtpCodec>)>,
) -> (Arc<dyn PeerConnection>, mpsc::Receiver<()>) {
    let mut media = MediaEngine::default();
    media.register_codec(pcmu(), RtpCodecKind::Audio).unwrap();
    let (gathered, gathered_rx) = mpsc::channel(1);
    let peer = PeerConnectionBuilder::new()
        .with_media_engine(media)
        .with_handler(Arc::new(Handler { gathered, opened }))
        .with_udp_addrs(vec!["127.0.0.1:0"])
        .build()
        .await
        .unwrap();
    (Arc::new(peer), gathered_rx)
}

#[tokio::test]
async fn on_track_receives_the_ssrc_and_codec_of_the_first_packet() {
    let (opened, mut opened_rx) = mpsc::channel(1);
    let (sender, mut sender_gathered) = peer(mpsc::channel(1).0).await;
    let (receiver, mut receiver_gathered) = peer(opened).await;
    let local = Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
        "stream".into(),
        "track".into(),
        "audio".into(),
        RtpCodecKind::Audio,
        vec![RTCRtpEncodingParameters {
            rtp_coding_parameters: RTCRtpCodingParameters {
                ssrc: Some(SSRC),
                ..Default::default()
            },
            codec: pcmu().rtp_codec,
            ..Default::default()
        }],
    )));
    sender.add_track(local.clone()).await.unwrap();

    let offer = sender.create_offer(None).await.unwrap();
    sender.set_local_description(offer).await.unwrap();
    timeout(WAIT, sender_gathered.recv()).await.unwrap();
    let offer = sender.local_description().await.unwrap();
    receiver.set_remote_description(offer).await.unwrap();
    let answer = receiver.create_answer(None).await.unwrap();
    receiver.set_local_description(answer).await.unwrap();
    timeout(WAIT, receiver_gathered.recv()).await.unwrap();
    let answer = receiver.local_description().await.unwrap();
    sender.set_remote_description(answer).await.unwrap();

    let writer = tokio::spawn(async move {
        for sequence_number in 0u16.. {
            let _ = local
                .write_rtp(rtp::Packet {
                    header: rtp::Header {
                        version: 2,
                        ssrc: SSRC,
                        sequence_number,
                        timestamp: u32::from(sequence_number) * 160,
                        ..Default::default()
                    },
                    payload: bytes::Bytes::from_static(&[0xff; 160]),
                })
                .await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let opened = timeout(WAIT, opened_rx.recv()).await;
    writer.abort();
    sender.close().await.unwrap();
    receiver.close().await.unwrap();

    let (ssrcs, codec) = opened.expect("on_track").expect("track");
    assert_eq!(ssrcs, vec![SSRC]);
    assert_eq!(
        codec.map(|codec| (codec.mime_type, codec.clock_rate)),
        Some(("audio/PCMU".to_owned(), 8_000))
    );
}
