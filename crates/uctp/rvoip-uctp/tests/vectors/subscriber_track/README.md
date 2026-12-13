# `connection.update` action `subscriber-track` vectors

Wire vectors for the WebSocket+WebRTC subscriber-track announcement specified
in `docs/CONVERSATION_PROTOCOL.md` §7.7. They pin the wire format before any
adapter emits it.

Each file has `name`, `description`, `valid`, the server's `announce` envelope,
and optionally the client's correlated `reply` with its `reply_outcome`:
`answered` (SDP answer), `acknowledged` (plain `ack`, no SDP was offered),
`unsupported` (plain `ack` to an offer, so the server must not forward the
Stream) or `rejected` (`error`). Invalid vectors name the
broken rule in `violation`; a conforming receiver rejects them. Two suites run
every file: `crates/uctp/rvoip-uctp/tests/subscriber_track_vectors.rs` (Rust,
through the crate's `ConnectionUpdate` payload type) and
`sdk/uctp-js/test/subscriber-track.test.mjs`.
