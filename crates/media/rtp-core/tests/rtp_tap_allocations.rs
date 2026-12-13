//! The per-packet taps (`rvoip_rtp_core::tap`) cost no allocation when they
//! are off: the synchronous send path and the inline receive path stay
//! allocation-free per packet, and a receive tap that does not allocate
//! itself adds none either.
//!
//! A counting global allocator measures allocations: per thread for the
//! synchronous send (it runs on the caller's thread), process-wide for the
//! receive (it runs on the socket owner's lane).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rvoip_rtp_core::executor::{
    override_media_executor_config_on_this_thread, InlineMediaSink, InlineRtpPacket,
    InlineSinkVerdict, MediaExecutorConfig,
};
use rvoip_rtp_core::{
    RtpFrameNow, RtpHeader, RtpPacket, RtpPacketTaps, RtpReceiveTap, RtpSession, RtpSessionConfig,
    RtpTapPacket,
};

struct Counting;

static ALL: AtomicU64 = AtomicU64::new(0);
thread_local! {
    static MINE: Cell<u64> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALL.fetch_add(1, Ordering::Relaxed);
        let _ = MINE.try_with(|mine| mine.set(mine.get() + 1));
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALL.fetch_add(1, Ordering::Relaxed);
        let _ = MINE.try_with(|mine| mine.set(mine.get() + 1));
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn mine() -> u64 {
    MINE.with(Cell::get)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn synchronous_send_allocates_nothing_per_packet_with_taps_off() {
    let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let session = RtpSession::new_event_driven(RtpSessionConfig {
        local_addr: "127.0.0.1:0".parse().unwrap(),
        remote_addr: Some(peer.local_addr().unwrap()),
        payload_type: 0,
        ..RtpSessionConfig::default()
    })
    .await
    .unwrap();
    // Keep the peer's receive buffer drained on another thread (its
    // allocations are not counted on this one).
    peer.set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let drain = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while !stop.load(Ordering::Relaxed) {
                let _ = peer.recv_from(&mut buf);
            }
        })
    };
    let handle = session.send_handle().expect("send handle");
    let payload = [0x55u8; 160];
    // One frame on the synchronous path. A full socket buffer defers it
    // (`sent == 0`, nothing consumed); it is retried, and a deferral must not
    // allocate either. The retries are bounded so a path that always defers
    // fails the test instead of hanging it: yields first, then 1 ms sleeps
    // (about 9 s in all) for a slow, shared runner.
    const MAX_ATTEMPTS: u32 = 10_000;
    const YIELDING_ATTEMPTS: u32 = 1_000;
    let send = |timestamp: u32| {
        for attempt in 0..MAX_ATTEMPTS {
            let report = handle
                .try_send_now(
                    &[RtpFrameNow {
                        timestamp,
                        payload: &payload,
                        marker: false,
                        payload_type: 0,
                    }],
                    false,
                )
                .unwrap();
            if report.sent == 1 {
                return;
            }
            if attempt < YIELDING_ATTEMPTS {
                std::thread::yield_now();
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        panic!("the synchronous path deferred one frame {MAX_ATTEMPTS} times in a row");
    };
    // Warm up: first-send caches and buffers.
    for i in 0..64 {
        send(i * 160);
    }
    const PACKETS: u32 = 2_000;
    let before = mine();
    for i in 64..64 + PACKETS {
        send(i * 160);
    }
    let allocations = mine() - before;
    stop.store(true, Ordering::Relaxed);
    drain.join().unwrap();
    assert_eq!(
        allocations, 0,
        "{allocations} allocations for {PACKETS} synchronous sends"
    );
}

struct CountingSink(Arc<AtomicUsize>);

impl InlineMediaSink for CountingSink {
    fn on_packet(&mut self, _: &InlineRtpPacket<'_>, _: Instant) -> InlineSinkVerdict {
        self.0.fetch_add(1, Ordering::Relaxed);
        InlineSinkVerdict::Continue
    }
    fn next_deadline(&mut self, _: Instant) -> Option<Instant> {
        None
    }
    fn on_deadline(&mut self, _: Instant) -> InlineSinkVerdict {
        InlineSinkVerdict::Continue
    }
}

struct CountingTap(AtomicUsize);

impl RtpReceiveTap for CountingTap {
    fn on_receive(&self, _: &RtpTapPacket<'_>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

/// Process-wide allocations while `PACKETS` datagrams are received by an
/// inline (v2) session, with or without a non-allocating receive tap.
async fn inline_receive_allocations(tap: Option<Arc<CountingTap>>) -> u64 {
    const PACKETS: u16 = 2_000;
    const WARMUP: u16 = 64;
    let session = {
        let _v2 = override_media_executor_config_on_this_thread(MediaExecutorConfig::v2());
        RtpSession::new_event_driven(RtpSessionConfig {
            local_addr: "127.0.0.1:0".parse().unwrap(),
            payload_type: 0,
            ..RtpSessionConfig::default()
        })
        .await
        .unwrap()
    };
    assert!(session.inline_rx_enabled());
    let delivered = Arc::new(AtomicUsize::new(0));
    assert!(session
        .install_inline_media_sink(Box::new(CountingSink(delivered.clone())))
        .is_ok());
    if let Some(tap) = &tap {
        session
            .install_packet_taps(RtpPacketTaps::new().with_receive_tap(tap.clone()))
            .unwrap();
    }
    let destination = session.local_addr().unwrap();
    let wires: Vec<Vec<u8>> = (0..WARMUP + PACKETS)
        .map(|seq| {
            RtpPacket::new(
                RtpHeader::new(0, seq, u32::from(seq) * 160, 0x00ab_cdef),
                bytes::Bytes::from(vec![seq as u8; 160]),
            )
            .serialize()
            .unwrap()
            .to_vec()
        })
        .collect();
    let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let wait_for = |count: usize| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while delivered.load(Ordering::Relaxed) < count {
            assert!(Instant::now() < deadline, "packets did not arrive");
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    for wire in &wires[..usize::from(WARMUP)] {
        peer.send_to(wire, destination).unwrap();
    }
    wait_for(usize::from(WARMUP));

    let before = ALL.load(Ordering::Relaxed);
    for (i, wire) in wires[usize::from(WARMUP)..].iter().enumerate() {
        peer.send_to(wire, destination).unwrap();
        // Pace so the socket buffer never drops a datagram.
        if i % 64 == 63 {
            wait_for(usize::from(WARMUP) + i + 1);
        }
    }
    wait_for(wires.len());
    let allocations = ALL.load(Ordering::Relaxed) - before;
    if let Some(tap) = &tap {
        assert_eq!(tap.0.load(Ordering::Relaxed), wires.len());
    }
    drop(session);
    allocations
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inline_receive_allocates_nothing_per_packet_with_or_without_a_tap() {
    let off = inline_receive_allocations(None).await;
    let on = inline_receive_allocations(Some(Arc::new(CountingTap(AtomicUsize::new(0))))).await;
    // 2,000 packets each: a per-packet allocation would show as >= 2,000.
    // Background tasks (timers, RTCP) may allocate a little.
    assert!(off < 200, "{off} allocations for 2000 packets, taps off");
    assert!(on < 200, "{on} allocations for 2000 packets, no-op tap");
}
