---
section: Security
breaking: false
---
Dependency policy accepts RUSTSEC-2026-0620 (`curve25519-dalek` 4.1.3, AVX-512
backend) in `deny.toml` and the release gate's `cargo audit`. The crate arrives
only through `dtls` -> `x25519-dalek` 2.0.1. The affected backend is selected
only by nightly builds on AVX-512IFMA/VL CPUs, rvoip builds on stable, and the
x-only multiplication that x25519 key agreement uses is unaffected. The entry
goes once `dtls` ships on `curve25519-dalek` >= 5.1.

The release gate's `cargo audit` also accepts RUSTSEC-2026-0258 (`h2` 0.3.27,
a low-severity HTTP/2 denial of service). It arrives only through the
`rtc-signal` dev-dependency of `rvoip-webrtc-stack`, via `hyper` 0.14, which
cannot use the patched `h2` 0.4.16; nothing that ships depends on it. The entry
goes once that dev-dependency is replaced or moves to `hyper` 1.
