# Subscriber-track vectors (WebSocket+WebRTC)

Wire vectors for the server-initiated renegotiation and the `connection.update`
action `subscriber-track` specified in `docs/CONVERSATION_PROTOCOL.md` §7.7.

Each file is one exchange on a subscriber's Connection: `steps` lists the
envelopes in order, each with `from` (`server` or `client`). Valid vectors give
the server's resulting `outcome`:

- `added`: the track was announced after an applied SDP answer.
- `removed`: a `removed: true` announcement followed an `inactive` re-offer.
- `unsupported`: the re-offer was answered without SDP, so the server must
  roll back and announce nothing.
- `rejected`: the client refused the re-offer with an error.

Invalid vectors name the broken rule in `violation`; a conforming checker
rejects them. Two suites run every file:
`crates/uctp/rvoip-uctp/tests/subscriber_track_vectors.rs` (Rust, through the
crate's envelope, `ConnectionUpdate` and `Error` payload types) and
`sdk/uctp-js/test/subscriber-track.test.mjs`.
