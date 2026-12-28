//! A closed peer connection must be freed once the application drops its handles.

use super::*;
use crate::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
use rtc::media_stream::MediaStreamTrack;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters,
};

const SSRC: u32 = 12_345;

fn vp8() -> RTCRtpCodecParameters {
    RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec {
            mime_type: "video/VP8".into(),
            clock_rate: 90_000,
            ..Default::default()
        },
        payload_type: 96,
    }
}

async fn peer(handler: Arc<dyn PeerConnectionEventHandler>) -> PeerConnectionImpl {
    let mut media = MediaEngine::default();
    media.register_codec(vp8(), RtpCodecKind::Video).unwrap();
    let core = RTCPeerConnectionBuilder::new()
        .with_media_engine(media)
        .build(Instant::now())
        .unwrap();
    PeerConnectionImpl::new(
        core,
        default_runtime().expect("Tokio runtime"),
        handler,
        RTCIceGatherOptions::default(),
        vec!["127.0.0.1:0"],
        Vec::<&str>::new(),
        UdpSocketDriverOptions {
            advertised_ip: None,
            allocated_sockets: None,
            turn_options: TurnOptions::default(),
            port_range: None,
        },
    )
    .await
    .unwrap()
}

fn video_track() -> Arc<TrackLocalStaticRTP> {
    Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
        "stream".into(),
        "track".into(),
        "video".into(),
        RtpCodecKind::Video,
        vec![RTCRtpEncodingParameters {
            rtp_coding_parameters: RTCRtpCodingParameters {
                ssrc: Some(SSRC),
                ..Default::default()
            },
            codec: vp8().rtp_codec,
            ..Default::default()
        }],
    )))
}

/// `close()` aborts the driver task; its future is dropped once the runtime runs it again.
async fn released<T: ?Sized>(weak: &std::sync::Weak<T>) -> bool {
    for _ in 0..200 {
        if weak.strong_count() == 0 {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    false
}

struct NoopHandler;

#[async_trait::async_trait]
impl PeerConnectionEventHandler for NoopHandler {}

#[tokio::test]
async fn closed_peer_with_a_track_is_released_with_its_last_handle() {
    let peer = peer(Arc::new(NoopHandler)).await;
    let inner = Arc::downgrade(&peer.inner);
    let track = video_track();
    let weak_track = Arc::downgrade(&track);

    let sender = peer.add_track(track).await.unwrap();
    peer.close().await.unwrap();

    // The cached views keep their identity after close.
    let senders = peer.get_senders().await;
    assert_eq!(senders.len(), 1);
    assert!(Arc::ptr_eq(&sender, &senders[0]));
    drop((senders, peer));

    // A sender the application still holds keeps the connection it belongs to.
    assert!(inner.upgrade().is_some());
    drop(sender);
    assert!(
        released(&inner).await,
        "the closed peer connection was never freed"
    );
    assert!(
        released(&weak_track).await,
        "the local track was never freed"
    );
}

/// Keeps every data channel it is given, as an application usually does.
#[derive(Default)]
struct RetainingHandler {
    channels: std::sync::Mutex<Vec<Arc<dyn DataChannel>>>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for RetainingHandler {
    async fn on_data_channel(&self, channel: Arc<dyn DataChannel>) {
        self.channels.lock().unwrap().push(channel);
    }
}

#[tokio::test]
async fn handler_that_keeps_a_data_channel_does_not_keep_the_closed_peer() {
    let handler = Arc::new(RetainingHandler::default());
    let weak_handler = Arc::downgrade(&handler);
    let peer = peer(handler.clone()).await;
    let inner = Arc::downgrade(&peer.inner);

    let channel = peer.create_data_channel("kept", None).await.unwrap();
    handler.on_data_channel(channel).await;
    peer.close().await.unwrap();
    drop((peer, handler));

    assert!(
        released(&inner).await,
        "the closed peer connection was never freed"
    );
    assert!(released(&weak_handler).await, "the handler was never freed");
}
