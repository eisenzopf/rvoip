# rvoip 0.5.4 Release Notes

0.5.4 is a hardening and fixes release on top of 0.5.2. It corrects SDP
typed-time units, NOTIFY targeting, STIR/SHAKEN `x5u`/`info=` agreement, STUN
length encoding, RTP congestion-window sizing and the bridge's DTMF payload
type, and removes the last dev-only dependency on `hyper` 0.14 and `h2` 0.3.
The workspace publishes all 48 public crates together; the Rust requirement
remains 1.95. The API is unchanged apart from new methods and setters.

## Highlights

- **SDP.** `r=` repeat times now honour the `d`, `h` and `m` units. A malformed
  `r=` line is dropped in the default lenient parser instead of failing the
  whole offer; strict parsing still rejects it.
- **STIR/SHAKEN.** The verifier requires the PASSporT `x5u` to match the
  `Identity` header's `info=` URI (RFC 8224).
- **SUBSCRIBE/NOTIFY.** NOTIFY goes to the subscriber's `Contact` and follows
  its `Record-Route`, instead of the `From` URI.
- **ICE and RTP.** STUN messages with an over-long USERNAME or attribute are
  refused instead of written with a wrapped length, and the RTP transmit
  buffer no longer panics on extreme congestion windows.
- **Bridge DTMF.** The `rvoip-core` bridge treats only a leg's negotiated
  telephone-event payload type as DTMF.
- **Dependencies.** The `rvoip-webrtc-stack` examples move to `hyper` 1, so
  the release gate no longer needs to accept RUSTSEC-2026-0258.

Each change is listed under "Changes in this release" below.

## Release checks

This release uses `release-patch-smoke`: regular unit, integration, regression,
example, and doc tests; explicit direct ICE and TURN relay checks; formatting,
Clippy, feature-bundle builds, and package inventory checks. Final crate
archives are built and verified once by the protected publisher. Signed evidence binds
the complete selected gate set to the qualified source commit. See the
qualification record below and the GitHub release attachments for commands,
results, and fresh/reused evidence.

## Performance evaluation

**NOT RUN for 0.5.4.** The shorter path intentionally omits benchmarks, load,
long-running soak/fuzz campaigns, and extended external interoperability jobs.
The 0.5.0 benchmark reports remain historical evidence for their recorded
commits and environments; they are not a new performance measurement of 0.5.4.
General-user 10,000 CPS full-media capability remains outside this release's
claims.

## Interoperability

The extended Asterisk, FreeSWITCH, Jambonz OSS, Kamailio, OpenSIPS, and SIPp
release matrix was not repeated by this patch profile. Regular automated
integration tests remain included. Use the full release profile when that
extended qualification is required.

For context, the [published 0.5.0 notes](https://github.com/eisenzopf/rvoip/blob/v0.5.0/docs/release/RELEASE_NOTES_NEXT.md)
describe the Jambonz OSS 0.9.15 profile: `Endpoint`, `StreamPeer`, and
`CallbackPeer` over UDP, PCMU/PCMA audio, DTMF, CANCEL, and transfer. Its
exclusions include G.729, AMR, TLS/SRTP, WebRTC, and PSTN. Those boundaries
remain historical; this patch does not claim a fresh execution or expand
them. The transfer `Referred-By` header remains optional.

## Compatibility

This patch keeps the 0.5 API; new behaviour arrives through added methods and
setters. Three behaviours change:

- an over-long `r=` interval (one that overflows once scaled) is now dropped
  from the SDP by the default lenient parser, so the offer is accepted. 0.5.2
  rejected such an offer as malformed SDP. Nothing overflowing is stored, and
  `parse_sdp_strict` / `SdpParseMode::Strict` still reject it;
- a STIR/SHAKEN PASSporT whose `x5u` differs from the `info=` URI is reported
  as `BadInfo`; `danger_allow_x5u_info_mismatch(true)` turns the check off;
- a bridge leg whose audio codec uses payload type 101 is now routed as media;
  recording telephone-event on 101 restores the earlier handling.

Applications upgrading from 0.4.x must also follow the breaking-change
migrations in the historical 0.5.0 changelog.

<!-- generated:changes:start -->
## Changes in this release

### Changed

- `rvoip-stir-shaken`: `ShakenVerifier` now requires the PASSporT `x5u` header
  to equal the `Identity` header's `info=` URI, as RFC 8224 §4.1 specifies
  (exact string comparison). A PASSporT whose `x5u` is missing or names a
  different URI is reported as `BadInfo` (436 Bad Identity Info) before any
  certificate is fetched. With the default `VerificationPolicy::Annotate` the
  call still proceeds and the application sees the outcome; only
  `RequireValid` or `StrictReject` reject it. To turn the check off, build the
  verifier with
  `ShakenVerifier::new(resolver, config).danger_allow_x5u_info_mismatch(true)`. (#508)
- The `rvoip-webrtc-stack` examples and interop tests no longer depend on
  `rtc-signal` or `hyper` 0.14. Their SDP signaling helpers (base64 SDP blobs,
  stdin input, local IP discovery and the `POST /sdp` server) now live in the
  crate as `examples/util/signal.rs`, and the HTTP examples run on `hyper` 1.
  Routes, ports and flags are unchanged. This drops `hyper` 0.14 and `h2` 0.3
  from the lockfile, so the release gate's `cargo audit` no longer accepts
  RUSTSEC-2026-0258. Development-only; no library code changes. (#513)

### Fixed

- The RTP transmit buffer no longer panics or mis-sizes its congestion
  window during congestion avoidance when the window is 0 or at least
  65,536 packets. The growth check used to truncate the window to 16 bits. (#507)
- The SDP parser now applies RFC 8866 typed-time units on `r=` lines: `d`, `h`
  and `m` scale the value to seconds (86400, 3600 and 60), so `r=7d 1h 0 25h`
  parses to the same `RepeatTime` as `r=604800 3600 0 90000`. Before, the unit
  was dropped and `7d` read as 7. `parse_time_with_unit` and
  `parse_repeat_time_line` return seconds as documented, and reject an unknown
  unit, trailing characters (`25x`) or a value that overflows u64 once scaled.

  A malformed `r=` line no longer fails a whole SDP body by default. Lenient
  parsing (`parse_sdp`, `SdpSession::from_str`, and so inbound offers) drops the
  line, logs its line number and length at debug level without its value, and
  parses the rest. `parse_sdp_strict` and `SdpParseMode::Strict` still reject it. (#509)
- NOTIFY requests for an accepted subscription now go to the subscriber's
  `Contact` and follow the SUBSCRIBE's `Record-Route` as their `Route`
  (RFC 6665 §4.1.2, RFC 3261 §12.1.1), instead of being sent to the
  subscriber's `From` URI. A re-SUBSCRIBE with a new `Contact` moves later
  NOTIFYs to it. A SUBSCRIBE without a `Contact` keeps the `From` URI as its
  target, and a SUBSCRIBE in a SIPS dialog whose `Contact` is not a SIPS URI is
  answered `400 Bad Request` without keeping any state. (#510)
- The `rvoip-sip` integration tests bind OS-assigned loopback ports instead of
  fixed ones, so two runs of the suite on one host (or tests in different test
  binaries) no longer collide with `Address already in use` or time out talking
  to another run's listener. Library behaviour is unchanged. (#511)
- `rvoip-ice-core` no longer writes a malformed STUN message when a USERNAME
  or other attribute is too long for its 16-bit length field: the length used
  to be cast and wrap. The new `StunMessage::try_encode` returns
  `StunError::Malformed` for a USERNAME over 513 bytes (two maximum-length RFC
  8445 ufrags and the colon), an attribute value over 65,535 bytes, a message
  body over 65,535 bytes, or an ERROR-CODE outside 300-699; `encode` returns an
  empty buffer in those cases. `IceAgent::try_set_remote_credentials` rejects a
  remote ufrag or pwd longer than the RFC 8445 maximum of 256 characters, and
  `set_remote_credentials` ignores such credentials with a warning instead of
  building checks from them. `Credentials::validate` checks the full RFC 8445
  bounds (ufrag 4-256 characters, pwd 22-256). Ordinary WebRTC and SIP ICE
  peers are unaffected. (#512)
- The `rvoip-core` bridge (the media graph and the cross-transport frame pump)
  now treats a frame as RFC 4733 telephone-event (DTMF) only on its source leg's
  negotiated telephone-event payload type, the rule `rvoip-media-core` applies to
  an RTP session's receive path. With telephone-event negotiated on a payload
  type N, frames on N pass through untranscoded and a frame on 101 is the leg's
  media. With none negotiated, 101 is DTMF as before, unless 101 is the leg's
  audio codec: its frames are then routed as that codec's media instead of being
  forwarded as DTMF, and the media graph now admits a codec negotiated on
  dynamic payload type 101.

  `MediaGraphHandle::set_source_telephone_event(Option<TelephoneEventFormat>)`
  records the format a source leg negotiated, and
  `frame_pump::spawn_pump_with_telephone_event` does the same for a frame pump.
  The rule is `frame_pump::bridge_telephone_event_payload_type`, and
  `TelephoneEventFormat` is re-exported from `rvoip_core::bridge`. Recording
  telephone-event on 101 restores the earlier handling of 101 for a leg whose
  audio codec is on 101. (#514)

## Changes in this release

### Added

- Wideband G.711: PCMU and PCMA sampled at 16 kHz on a dynamic payload type
  (`121 PCMU/16000`, `120 PCMA/16000`). It is opt-in: list `120` and/or `121`
  in `Config::offered_codecs`. An answer matches it by rtpmap and, without an
  inbound trunk policy, prefers it over every other codec in the offer: 8 kHz
  G.711, and also Opus and AMR-WB. Set an inbound trunk policy to rank those
  above it. `EndpointCall::negotiated_media()` reports the negotiated
  sample rate, so frames can be sent at 16 kHz. This is not G.711.1
  (`PCMU-WB`/`PCMA-WB`). (#491)
- `EndpointBuilder::trace_passthrough_for_development()` turns on an unredacted
  SIP trace in one call. It enables the trace and sets both the verbatim trace
  policy and the passthrough trace redactor. Setting only
  `SipTraceConfig::verbatim_for_development()` still left the transport's
  default redactor in place. Use it for lab and test work only: verbatim traces
  can contain credentials, phone numbers and SDP keys. Failed state-machine
  actions are now logged with a class for each action (for example
  `action=send-bye-with-options`) instead of the generic
  `action=state-machine-action`. (#523)
- SIP `Reason` header support for carrier interop (RFC 3326, RFC 6432).
  `SipReason::q850(cause, text)` builds a Q.850 value. Named Q.850 cause values
  are in `rvoip_sip_core::types::q850` (for example `NORMAL_CLEARING`,
  `USER_BUSY`, `NO_ANSWER`). Reason parsing now handles headers with several
  comma-separated values, such as
  `Reason: SIP;cause=200;text="Call completed elsewhere", Q.850;cause=16`, and
  quoted text that contains `;`, `,` or `\"`. Use `Reason::parse_all` or
  `Reason::all_from_headers` to read every value; `Reason::from_str` still
  returns one value, the first. Applications can read the Reason values the
  remote party sent: `IncomingResponse::reasons()` on a final failure response
  (`Event::CallFailedDetailed`), and the new `DiagnosticEvent::RemoteReason` for
  an inbound BYE or CANCEL. (#524)

### Changed

- Default-path changes that arrive with `rvoip-sip-policy`:

  - TCP and TLS close a connection whose partially received SIP message is not
    completed within 10 s of socket wait time. Change it with
    `TcpFlowConfig::with_pending_read_timeout` or
    `TlsFlowConfig::with_pending_read_timeout`.
  - WebSocket connections close on an oversize message or a WebSocket protocol
    error.
  - The sip-core User-Agent parser accepts a comment between products, as in
    `Product (comment) Product`.
  - The proxy sends no further forked INVITE once the request is cancelled or a
    branch returns a 2xx.
  - Overload admission keeps a TLS decision cache (4,096 entries, 32 s) and
    replays a cached 503 to a repeated request. Early marking stops above about
    128 new TLS INVITEs per second.
  - `ProxyCoordinator::new` returns an error instead of panicking when it cannot
    start. (#526)

### Fixed

- An answered outbound SIP call that the far end hangs up with a BYE now reaches
  the Orchestrator as `Event::ConnectionEnded` with a normal end, whether or not
  the call went through early media first. The BYE stops the call's media before
  the session layer reports the end, and the adapter reported that media stop as
  `ConnectionFailed` ("SIP media driver failed") instead, so an application
  waiting for `ConnectionEnded` (for example to end a bridged peer leg) never saw
  it. Inbound calls already reported a peer BYE this way. (#520)
- TCP and TLS no longer count time spent waiting on the application against the
  partial-frame deadline. A TLS receive backpressure pause longer than the
  deadline (10 s by default) with part of the next message already buffered
  used to close the connection; the pause now leaves the deadline untouched, and
  the same holds for a slow caller of `TcpConnection::receive_frame`.

  A `user_agent_product` rule in a JSON policy pack now screens only initial
  INVITE, REGISTER and OPTIONS requests by default, so in-dialog BYE, ACK,
  re-INVITE and CANCEL from a matching product still complete. Set the new
  optional rule field `"initial_request_only": false` to screen every request.

  An ingress policy configured for `0.0.0.0` or `[::]` now also applies to a
  listener on a concrete address of the same family, port and transport, unless
  an exact policy exists for that listener. A policy that matches no listener is
  reported with a warning instead of being ignored silently. (#526)

### Documentation

- `PolicyEngine::reload`, `ReloadError::RevisionCapacity` and the
  `rvoip-sip-policy` README explain when the live-revision bound is reached
  (callers that keep a request snapshot, such as the proxy for up to 64 s, keep
  its revision alive), that the error leaves the active pack serving, and how to
  retry. (#526)
<!-- generated:changes:end -->

<!-- generated:qualification:start -->
## Qualification record

Candidate `7890e9d95f138a92f138029bc2fd854f697dcd2f` passed `74` gates in the protected `release-patch-smoke` [workflow run](https://github.com/eisenzopf/rvoip/actions/runs/47219522494): workspace crate tests, integration and regression tests, standalone examples, doc tests, direct ICE and TURN relay regressions, and package inventory checks. Benchmarks, load/soak tests, long fuzz campaigns, and external interoperability qualification were intentionally not run. This is reduced patch qualification.

The `0.5.4` version-bump commit must pass the same profile, bound to its exact commit, before protected publication. Reused receipts require matching inputs; the release archives include the accepted-gate ledger and explicit NOT RUN performance report.
<!-- generated:qualification:end -->
