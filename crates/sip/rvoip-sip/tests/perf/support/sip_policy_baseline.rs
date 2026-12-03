//! Opt-in measurements for the SIP policy acceptance baseline.

use rvoip_sip::Config;
use serde_json::{json, Value};

#[cfg(feature = "perf-system-allocator")]
mod allocation {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicU64, Ordering};

    static EVENTS: AtomicU64 = AtomicU64::new(0);

    #[global_allocator]
    static ALLOCATOR: CountingSystem = CountingSystem;

    struct CountingSystem;

    fn record(pointer: *mut u8) -> *mut u8 {
        if !pointer.is_null() {
            EVENTS.fetch_add(1, Ordering::Relaxed);
        }
        pointer
    }

    // SAFETY: All operations preserve System's allocation contract, including
    // forwarding the original pointer and layouts without modification.
    unsafe impl GlobalAlloc for CountingSystem {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            record(unsafe { System.alloc(layout) })
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            record(unsafe { System.alloc_zeroed(layout) })
        }

        unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            record(unsafe { System.realloc(pointer, layout, size) })
        }

        unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
            unsafe { System.dealloc(pointer, layout) }
        }
    }

    pub(super) fn total() -> u64 {
        EVENTS.load(Ordering::Relaxed)
    }
}

fn allocation_count() -> Option<u64> {
    if !enabled("RVOIP_PERF_SIP_POLICY_COUNT_ALLOCATIONS") {
        return None;
    }
    #[cfg(feature = "perf-system-allocator")]
    return Some(allocation::total());
    #[cfg(not(feature = "perf-system-allocator"))]
    panic!("allocation counting requires the perf-system-allocator build feature");
}

fn enabled(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| value == "1")
}

pub fn selected() -> bool {
    enabled("RVOIP_PERF_SIP_POLICY_BASELINE")
}

pub fn configure(mut config: Config) -> Config {
    if selected() {
        config.sip_transaction_dispatch_workers = Some(2);
        config.sip_transaction_dispatch_queue_capacity = Some(256);
    }
    if enabled("RVOIP_PERF_SIP_POLICY_DIAGNOSTICS") {
        config
            .with_sip_transaction_timing_diagnostics(true)
            .with_sip_udp_diagnostics(true)
    } else {
        config
    }
}

pub struct Point {
    allocations_at_start: Option<u64>,
}

impl Point {
    pub fn begin() -> Option<Self> {
        if !enabled("RVOIP_PERF_SIP_POLICY_DIAGNOSTICS") {
            return None;
        }
        rvoip_sip_dialog::diagnostics::reset();
        rvoip_sip_transport::diagnostics::reset();
        Some(Self {
            allocations_at_start: allocation_count(),
        })
    }

    pub fn finish(self) -> Value {
        let allocations = self
            .allocations_at_start
            .zip(allocation_count())
            .map(|(start, end)| end.wrapping_sub(start));
        let sip = rvoip_sip_dialog::diagnostics::snapshot();
        let transport = rvoip_sip_transport::diagnostics::snapshot();
        let queue_samples = sip.transaction_dispatch_queue.count;
        json!({
            "transaction_dispatch_queue_depth_max": (queue_samples > 0)
                .then_some(sip.transaction_dispatch_queue_depth_max),
            "transaction_dispatch_queue_samples": queue_samples,
            "transaction_dispatch_backpressure_samples": sip.transaction_dispatch_backpressure.count,
            "udp_worker_queue_full": transport.udp_worker_queue_full,
            "allocation_total_blocks": allocations,
            "allocation_counter_kind": allocations.map(|_| "rust-system"),
        })
    }
}
