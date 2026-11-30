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
