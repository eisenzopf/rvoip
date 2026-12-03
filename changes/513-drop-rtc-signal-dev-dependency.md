---
section: Changed
breaking: false
---
The `rvoip-webrtc-stack` examples and interop tests no longer depend on
`rtc-signal` or `hyper` 0.14. Their SDP signaling helpers (base64 SDP blobs,
stdin input, local IP discovery and the `POST /sdp` server) now live in the
crate as `examples/util/signal.rs`, and the HTTP examples run on `hyper` 1.
Routes, ports and flags are unchanged. This drops `hyper` 0.14 and `h2` 0.3
from the lockfile, so the release gate's `cargo audit` no longer accepts
RUSTSEC-2026-0258. Development-only; no library code changes.
