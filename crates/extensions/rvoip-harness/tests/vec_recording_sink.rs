//! `VecRecordingSink` keeps the payload and reports how long it recorded.

use bytes::Bytes;
use chrono::Utc;
use rvoip_core_traits::ids::StreamId;
use rvoip_core_traits::stream::{MediaFrame, StreamKind};
use rvoip_harness::{RecordingSink, RecordingWrite, VecRecordingSink};

fn frame(stream: &StreamId, byte: u8) -> MediaFrame {
    MediaFrame {
        stream_id: stream.clone(),
        kind: StreamKind::Audio,
        payload: Bytes::from(vec![byte; 4]),
        timestamp_rtp: 0,
        captured_at: Utc::now(),
        payload_type: None,
    }
}

#[tokio::test]
async fn duration_counts_20_ms_per_frame_on_the_longest_stream() {
    let sink = VecRecordingSink::new("memory:recording");
    let caller = StreamId::new();
    let agent = StreamId::new();
    for _ in 0..50 {
        assert!(matches!(
            sink.try_write_now(frame(&caller, 1)),
            RecordingWrite::Done(Ok(()))
        ));
    }
    for _ in 0..30 {
        sink.write(frame(&agent, 2)).await.expect("written");
    }
    let artifact = sink.close().await.expect("closed");
    assert_eq!(artifact.url, "memory:recording");
    assert_eq!(artifact.bytes_written, 80 * 4);
    assert_eq!(artifact.duration_ms, 1_000, "50 frames of 20 ms");
    assert_eq!(sink.bytes().len(), 320);

    let empty = VecRecordingSink::new("memory:empty").close().await.unwrap();
    assert_eq!((empty.bytes_written, empty.duration_ms), (0, 0));
}
