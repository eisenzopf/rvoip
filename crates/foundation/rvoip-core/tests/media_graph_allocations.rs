//! Allocation budget per source frame routed through a media graph, in
//! steady state.
//!
//! `route_source_frame` keeps one scratch buffer per codec group and moves
//! each frame into its last receiving sink, so a passthrough route to one
//! sink allocates nothing per frame. The other routes pay only for what
//! they must produce:
//!
//! - a transcoded frame needs a new payload (the codec's output buffer and
//!   its `Bytes`), and
//! - every receiving sink except the last gets a clone of the frame, whose
//!   `StreamId` is a `String`.
//!
//! The budgets below are the measured values. A routing change that adds a
//! per-frame allocation pushes the count over; tighten a budget when an
//! allocation above is removed.
//!
//! The counter is process-wide, so every route runs in one `#[test]`, one
//! after the other.

use bytes::Bytes;
use chrono::Utc;
use rvoip_core::capability::CodecInfo;
use rvoip_core::ids::StreamId;
use rvoip_core::media_graph::start_media_graph;
use rvoip_core::stream::{MediaFrame, StreamKind};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::mpsc;

struct Counting;

static ALL: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALL.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALL.fetch_add(1, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const WARMUP: usize = 256;
const FRAMES: usize = 4_096;
/// Background tasks (timers, runtime bookkeeping) may allocate a little.
const BACKGROUND_SLACK: u64 = 200;

fn codec(name: &str) -> CodecInfo {
    CodecInfo {
        name: name.into(),
        clock_rate_hz: 8_000,
        channels: 1,
        fmtp: None,
        payload_type: None,
    }
}

/// Frames built before measuring. `Bytes::from_static` payloads clone
/// without allocating.
fn frames(count: usize) -> Vec<MediaFrame> {
    static PAYLOAD: [u8; 160] = [0x55; 160];
    let stream_id = StreamId::new();
    (0..count)
        .map(|i| MediaFrame {
            stream_id: stream_id.clone(),
            kind: StreamKind::Audio,
            payload: Bytes::from_static(&PAYLOAD),
            timestamp_rtp: (i as u32) * 160,
            captured_at: Utc::now(),
            payload_type: Some(0),
        })
        .collect()
}

/// Send `frames` one at a time; each is received by every sink before the
/// next is sent, so no queue fills and drops a frame.
async fn route(
    source: &mpsc::Sender<MediaFrame>,
    outputs: &mut [mpsc::Receiver<MediaFrame>],
    frames: Vec<MediaFrame>,
) {
    for frame in frames {
        source.send(frame).await.unwrap();
        for output in outputs.iter_mut() {
            let routed = tokio::time::timeout(Duration::from_secs(5), output.recv())
                .await
                .expect("a sink missed a frame")
                .expect("the graph closed a sink");
            drop(routed);
        }
    }
}

/// Route PCMU source frames to one managed sink per entry of `sink_codecs`,
/// and return the process-wide allocations made
/// while the measured frames were routed.
async fn allocations(sink_codecs: &[&str]) -> u64 {
    let (source_tx, source_rx) = mpsc::channel(8);
    let graph = start_media_graph(source_rx, codec("PCMU"), Default::default()).unwrap();
    let mut outputs = Vec::new();
    let mut routes = Vec::new();
    for name in sink_codecs {
        let (tx, rx) = mpsc::channel(8);
        routes.push(graph.add_managed_sink(codec(name), tx).unwrap());
        outputs.push(rx);
    }
    tokio::time::sleep(Duration::from_millis(100)).await;

    let mut frames = frames(WARMUP + FRAMES);
    let measured = frames.split_off(WARMUP);
    route(&source_tx, &mut outputs, frames).await;
    let before = ALL.load(Ordering::Relaxed);
    route(&source_tx, &mut outputs, measured).await;
    let allocations = ALL.load(Ordering::Relaxed) - before;

    drop(routes);
    drop(graph);
    allocations
}

fn run(sink_codecs: &[&str]) -> u64 {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(allocations(sink_codecs))
}

/// One test so that nothing else allocates while a route is measured.
#[test]
fn media_graph_routes_stay_within_their_allocation_budgets() {
    // (route, sink codecs, measured allocations per source frame)
    let routes: [(&str, &[&str], u64); 4] = [
        ("passthrough to one sink", &["PCMU"], 0),
        ("transcode to one sink", &["PCMA"], 4),
        ("passthrough to two sinks", &["PCMU", "PCMU"], 1),
        ("passthrough and transcode", &["PCMU", "PCMA"], 5),
    ];
    let mut over = Vec::new();
    for (label, sink_codecs, per_frame) in routes {
        let counted = run(sink_codecs);
        let budget = per_frame * FRAMES as u64 + BACKGROUND_SLACK;
        eprintln!(
            "{label}: {:.2} allocations per frame (budget {per_frame})",
            counted as f64 / FRAMES as f64
        );
        if counted > budget {
            over.push(format!(
                "{label}: {counted} allocations for {FRAMES} frames; budget {budget}"
            ));
        }
    }
    assert!(over.is_empty(), "{}", over.join("\n"));
}
