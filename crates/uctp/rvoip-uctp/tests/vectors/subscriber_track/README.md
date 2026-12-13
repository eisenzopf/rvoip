# Subscriber-track vectors (WebSocket+WebRTC)

Wire vectors for the server-initiated renegotiation and the `connection.update`
action `subscriber-track` specified in `docs/CONVERSATION_PROTOCOL.md` §7.7.

Each file is one exchange on a subscriber's Connection: `steps` lists the
envelopes in order, each with `from` (`server` or `client`). Valid vectors give
the server's resulting `outcome`:

- `added`: the track was announced after an applied SDP answer.
- `removed`: a `removed: true` announcement followed an `inactive` re-offer.
- `unsupported`: the re-offer was answered with `error 488` (what an rvoip
  coordinator sends), `error 501` or a plain `ack`, so the server must roll
  back, announce nothing and not re-offer on that Connection.
- `rejected`: the client refused the re-offer with another error; the server
  rolls back and may re-offer later.

Invalid vectors name the broken rule in `violation` and give a stable `error`
key; a conforming checker rejects them with exactly that key, so a vector
cannot pass by failing for an unrelated reason. Keys used by the vectors:

| `error` | Rule |
|---|---|
| `announce-before-answer` | `subscriber-track` follows the applied SDP answer |
| `announce-without-offer` | `subscriber-track` follows a server re-offer |
| `announce-after-unsupported` | nothing is announced after an `ack`, `488` or `501` reply |
| `answer-missing-setup` | a `renegotiate-media` answer carries a non-null `substrate_setup` |
| `added-mline-not-sendonly` | an added track's m-line is `sendonly` |
| `ssrc-not-in-offer` | that m-line carries `a=ssrc` for the announced SSRC |
| `removed-mline-not-inactive` | a removed track's m-line is `inactive` |
| `mid-not-in-offer` | the announced `mid` exists in the re-offer |
| `invalid-mid` | `mid` is a nonempty string |
| `invalid-ssrc` | `ssrc` is an unsigned 32-bit integer |
| `invalid-stream-local-id` | `stream_local_id` is an unsigned 16-bit integer |
| `removed-not-boolean` | `removed`, when present, is a boolean |
| `streams-not-one` | one announcement names exactly one Stream |
| `substrate-kind` | `substrate_setup.kind` is `websocket+webrtc` |
| `glare-refusal-not-409` | a colliding client offer is refused with 409 |
| `server-answered-colliding-offer` | the impolite server never answers a colliding offer |
| `colliding-offer-not-refused` | every colliding client offer is refused |
| `announcement-not-acked` | the client acknowledges `subscriber-track` with `ack` |
| `client-sent-subscriber-track` | only the server sends `subscriber-track` |
| `uncorrelated-reply` | a client reply correlates to a server envelope |

The checkers also define `reoffer-missing-setup`, `client-offer-missing-setup`,
`substrate-sdp-empty`, `unexpected-reoffer-reply`, `unexpected-server-envelope`,
and `unexpected-client-envelope` for inputs no vector exercises yet; the Rust
checker adds `malformed-envelope` and `malformed-payload` when the crate's types
refuse a frame. Two suites run every file:
`crates/uctp/rvoip-uctp/tests/subscriber_track_vectors.rs` (Rust, through the
crate's envelope, `ConnectionUpdate` and `Error` payload types) and
`sdk/uctp-js/test/subscriber-track.test.mjs`.
