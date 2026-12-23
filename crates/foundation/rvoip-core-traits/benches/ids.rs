//! Cost of the identifier operations on every hot path: clone, mint, build
//! from text, hash and map lookup, for a plain ID (`SessionId`) and a fenced
//! one (`ConnectionId`).

use std::collections::HashMap;
use std::hash::BuildHasher;
use std::hint::black_box;

use criterion::{criterion_group, criterion_main, BatchSize, Criterion};
use rvoip_core_traits::ids::{ConnectionId, SessionId};

/// A minted ID's text, at its real length.
const SESSION_TEXT: &str = "sess_0123456789abcdef0123456789abcdef";
const CONNECTION_TEXT: &str = "conn_0123456789abcdef0123456789abcdef_000000000000002a";

macro_rules! id_benches {
    ($c:expr, $group:literal, $ty:ty, $text:expr) => {{
        let mut group = $c.benchmark_group($group);
        let minted = <$ty>::new();
        group.bench_function("clone", |b| b.iter(|| black_box(&minted).clone()));
        group.bench_function("mint", |b| b.iter(<$ty>::new));
        group.bench_function("from_string &str", |b| {
            b.iter(|| <$ty>::from_string(black_box($text)))
        });
        group.bench_function("from_string String", |b| {
            b.iter_batched(
                || $text.to_string(),
                <$ty>::from_string,
                BatchSize::SmallInput,
            )
        });
        let hasher = std::collections::hash_map::RandomState::new();
        group.bench_function("hash", |b| b.iter(|| hasher.hash_one(black_box(&minted))));
        let map: HashMap<$ty, u64> = (0..1_000u64).map(|n| (<$ty>::new(), n)).collect();
        let present = map.keys().nth(500).expect("a key").clone();
        let absent = <$ty>::from_string($text);
        group.bench_function("map lookup hit", |b| {
            b.iter(|| map.get(black_box(&present)))
        });
        group.bench_function("map lookup miss", |b| {
            b.iter(|| map.get(black_box(&absent)))
        });
        group.finish();
    }};
}

fn ids(c: &mut Criterion) {
    id_benches!(c, "SessionId (plain)", SessionId, SESSION_TEXT);
    id_benches!(c, "ConnectionId (fenced)", ConnectionId, CONNECTION_TEXT);
}

criterion_group!(benches, ids);
criterion_main!(benches);
