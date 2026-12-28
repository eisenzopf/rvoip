# rvoip WebRTC stack packaging

This crate packages the published `webrtc` 0.20.0-alpha.1 source under the
registry identity `rvoip-webrtc-stack`. Its Rust library name remains
`webrtc`, so rvoip's public adapter code does not change.

Source baseline:

- Upstream project: <https://github.com/webrtc-rs/webrtc>
- crates.io package: `webrtc` 0.20.0-alpha.1
- upstream source commit: `b899593a5c525e88098ce9f5326fe29b4478832d`
- license: MIT OR Apache-2.0
- original authors: Rain Liu and the WebRTC.rs contributors

Packaging changes bind its `rtc` dependency to the attributed `rvoip-rtc`
package so crates.io consumers run the same reviewed RTC code as the rvoip
workspace. See `LICENSE-MIT` and `LICENSE-APACHE`.

## rvoip 0.3.5 runtime policy

rvoip qualifies Tokio as this async integration crate's sole runtime. The
experimental Smol adapter, its public feature and helper API, and its optional
dependencies were removed. Tokio is mandatory; the `runtime-tokio` feature
name remains as a source-compatible no-op for existing Tokio manifests.

The underlying `rvoip-rtc` protocol crate remains Sans-I/O and can still be
driven by applications using other executors.

## Peer connection driver: expired deadlines and a closed command channel

Upstream's driver loop handled an already-expired protocol deadline by calling
`handle_timeout` synchronously and `continue`-ing, so a deadline that stayed in
the past (for example a DTLS retransmit timer after a call ended) spun a Tokio
worker without ever polling the command channel; a queued `Close` was never
serviced. It also ignored `None` from the command channel, so once every
sender was gone `recv()` resolved immediately on each pass and the loop never
ended.

rvoip's driver sends an expired deadline through the same timer branch of the
`select!` as any other deadline (a zero-length sleep), so the command channel
and sockets are polled and the task yields on every pass, and it returns when
the command channel closes. Private regressions in `peer_connection::driver`
cover a repeatedly expired deadline with a queued `Close`, abort of a driver
whose deadline stays expired, and a closed command channel.

## `rvoip-rtc` 0.21.1 baseline

`rvoip-rtc` now tracks upstream `rtc` 0.21.1 rather than 0.20.0-alpha.1, and
this crate is adapted to that API without otherwise moving its own `webrtc`
0.20.0-alpha.1 baseline:

- `RTCPeerConnection` is no longer generic over its interceptor chain, so the
  interceptor type parameter is gone from `PeerConnectionBuilder` and the
  internal peer-connection, transceiver, sender, receiver and data-channel
  wrappers. `PeerConnectionBuilder::with_interceptor_registry` takes the
  non-generic `Registry` and returns the same builder type.
- The driver and wrappers pass `Instant::now()` to the core calls that now take
  the current time (`build`, descriptions, RTP/RTCP writes, data-channel sends,
  the STUN client and the sample packetizer) and read `TaggedRTCMessage` from
  `poll_read`.
- Events and messages the core marks `#[non_exhaustive]` that this crate does
  not handle are logged at debug level and ignored.
- `create_data_channel` wakes the driver, as upstream `webrtc` 0.21 does, so
  the DCEP OPEN of a channel dialed on an established association is written
  at once instead of at the next protocol timeout.
- `DataChannel::id` is now the core's connection-local handle, which differs
  between the two peers. `DataChannel::stream_id` (a provided trait method)
  returns the SCTP stream id both peers share.
- `SettingEngineBuilder` is re-exported from `webrtc::peer_connection`, and
  tests and examples build `SettingEngine` through it. A relay-only ICE policy
  now needs a TURN server, so the policy test configures one.

## STUN URLs without a port

Upstream meant to add the default port to a STUN URL without one, but looked for
a colon in the whole URL, which its scheme always contains. `stun:host` therefore
failed to resolve and gathered no server-reflexive candidate. rvoip parses the
URL with `rtc::stun::uri::Uri` and applies the default port 3478 (RFC 7064), also
for IPv6 literals. Regression: `ice_gatherer::tests`.

## `on_track` receives a track with its SSRC and codec

Upstream created the `TrackRemote` without codings, called `on_track`, and added
the SSRC and codec only afterwards, so `ssrcs()` and `codec()` were empty inside
the callback. rvoip creates the track with the coding of the packet that opened
it. Further simulcast layers are still added as each one opens. Regression:
`peer_connection::driver::track_open_tests`.

## A closed peer connection is freed

Upstream's shared `PeerConnectionRef` owned the transceivers and the event
handler, while every transceiver, sender, receiver and data channel held an
`Arc` back to it. That cycle kept a closed connection in memory for good. In
rvoip the transceiver map and the handler belong to the peer connection and its
driver, so both go when the driver ends and the application drops its handle.
Regressions: `peer_connection::lifetime_tests`.

## Receiver feedback tells a full queue from a closed one

`TrackRemote::write_rtcp` queues its packets for the driver without waiting.
Upstream reported every refusal as `Error::Other` with a debug string. rvoip
returns `ErrBufferFull` when the queue is full, so the caller may send the same
packets later, and `ErrClosedPipe` when the driver has ended. Regression:
`media_stream::track_remote::static_rtp::tests`.

## Examples: in-tree signaling helper on hyper 1

Upstream's examples import the `rtc-signal` crate for SDP signaling and use
`hyper` 0.14 directly for their HTTP servers and client. rvoip replaces both
dev-dependencies with `examples/util/signal.rs`, which each example (and the
`data_channels_interop` test) includes with `#[path]`. It provides the same
`encode`, `decode`, `must_read_stdin`, `get_local_ip` and `http_sdp_server`
helpers, plus a small hyper 1 HTTP/1.1 server (`serve`, `spawn_server`) that
the browser-facing examples use. Routes, ports and flags are unchanged. The
`signal_util` test covers the helpers.
