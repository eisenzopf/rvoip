//! Default-path cost of opt-in UCTP features on the media frame path.
//!
//! `hold_gate/is_held` is the per-frame check the QUIC and WebTransport
//! outbound pumps run for hold. It must stay a single relaxed atomic load:
//! compare it with `baseline/atomic_load`. A lock or an allocation here shows
//! up as an order-of-magnitude gap.
//!
//! Run: `cargo bench -p rvoip-uctp --bench default_path`

use std::hint::black_box;
use std::sync::atomic::{AtomicU8, Ordering};

use criterion::{criterion_group, criterion_main, Criterion};
use rvoip_uctp::substrate::MediaHoldGate;

fn hold_gate(c: &mut Criterion) {
    let baseline = AtomicU8::new(0);
    c.bench_function("baseline/atomic_load", |b| {
        b.iter(|| black_box(&baseline).load(Ordering::Relaxed) != 0)
    });

    let gate = MediaHoldGate::new();
    c.bench_function("hold_gate/is_held", |b| {
        b.iter(|| black_box(&gate).is_held())
    });
}

criterion_group!(benches, hold_gate);
criterion_main!(benches);
