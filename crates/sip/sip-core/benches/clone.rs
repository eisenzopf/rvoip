//! Clone micro-benchmarks for `rvoip-sip-core`.
//!
//! Measures cloning a parsed message, a URI and a host, the copies the
//! dialog and transaction layers make of every request and response. The
//! parser runs once during setup, so each iteration only times the clone.

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion};
use rvoip_sip_core::{parse_message, Host, Uri};
use std::hint::black_box;
use std::str::FromStr;

#[path = "common/fixtures.rs"]
mod fixtures;

fn bench_clone_message(c: &mut Criterion) {
    let mut group = c.benchmark_group("core_clone_message");
    for fx in fixtures::corpus() {
        let msg = parse_message(fx.bytes).expect("fixture parses");
        group.bench_with_input(BenchmarkId::from_parameter(fx.name), &msg, |b, msg| {
            b.iter(|| black_box(black_box(msg).clone()));
        });
    }
    group.finish();
}

fn bench_clone_uri(c: &mut Criterion) {
    let mut group = c.benchmark_group("core_clone_uri");
    let uri =
        Uri::from_str("sip:alice@pbx.atlanta.example.com:5060;transport=tcp").expect("uri parses");
    group.bench_function(BenchmarkId::from_parameter("sip_domain"), |b| {
        b.iter(|| black_box(black_box(&uri).clone()));
    });
    let host = Host::from_str("pbx.atlanta.example.com").expect("host parses");
    group.bench_function(BenchmarkId::from_parameter("host_domain"), |b| {
        b.iter(|| black_box(black_box(&host).clone()));
    });
    group.finish();
}

fn bench_parse_uri(c: &mut Criterion) {
    let mut group = c.benchmark_group("core_parse_uri");
    group.bench_function(BenchmarkId::from_parameter("sip_domain"), |b| {
        b.iter(|| {
            black_box(
                Uri::from_str(black_box(
                    "sip:alice@pbx.atlanta.example.com:5060;transport=tcp",
                ))
                .expect("uri parses"),
            )
        });
    });
    group.finish();
}

criterion_group!(
    benches,
    bench_clone_message,
    bench_clone_uri,
    bench_parse_uri
);
criterion_main!(benches);
