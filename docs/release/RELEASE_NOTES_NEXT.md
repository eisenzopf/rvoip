# rvoip 0.5.4 Release Notes

<!-- hand-written:summary:start -->
0.5.4 adds the new `rvoip-sip-policy` crate for early SIP request screening,
SIP `Reason` and Q.850 helpers, opt-in wideband G.711 and clearer failure
diagnostics, and fixes how an outbound call ended by the far end is reported.
The workspace publishes all 49 public crates together, including
`rvoip-sip-policy` for the first time; the Rust requirement remains 1.95. The
API is unchanged apart from additions.
<!-- hand-written:summary:end -->

## Highlights

<!-- hand-written:highlights:start -->
- **SIP policy.** `rvoip-sip-policy` screens SIP requests with versioned,
  reloadable rule packs (Rust or JSON) before they reach the application. It is
  optional: enable the `sip-policy` feature on `rvoip-sip` or
  `rvoip-sip-transport`. Without it, nothing new is compiled in.
- **Reason and Q.850.** Build Q.850 `Reason` values with named cause codes,
  parse headers that carry several Reason values, and read the Reason the
  remote party sent on a failure response, BYE or CANCEL.
- **Wideband G.711.** PCMU and PCMA at 16 kHz on a dynamic payload type, as
  offered by HD telephony routers. Opt-in through `Config::offered_codecs`.
- **Diagnostics.** Failed state-machine actions are logged by name, and
  `EndpointBuilder::trace_passthrough_for_development()` turns on an
  unredacted SIP trace in one call for lab work.
- **Call end reporting.** An answered outbound call that the far end hangs up
  now reaches the Orchestrator as `ConnectionEnded`, not `ConnectionFailed`.
- **Webex BYOVA.** WebSocket responses now include the DTMF collection
  settings they advertise.
<!-- hand-written:highlights:end -->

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

<!-- hand-written:compatibility:start -->
This patch keeps the 0.5 API; new behaviour arrives through added types,
methods and setters. These default behaviours change:

- TCP and TLS close a connection whose partially received SIP message is not
  completed within 10 s of socket wait time. Time the application spends
  applying backpressure does not count. `with_pending_read_timeout` changes it;
- a WebSocket connection closes on an oversize message or a protocol error,
  instead of skipping the message;
- the proxy sends no further forked INVITE once the request is cancelled or a
  branch returns a 2xx, and `ProxyCoordinator::new` returns an error instead of
  panicking;
- with overload admission on, a TLS decision cache replays a cached 503 to a
  repeated request;
- an answered outbound call ended by a peer BYE is reported as
  `ConnectionEnded` instead of `ConnectionFailed`.
<!-- hand-written:compatibility:end -->

Applications upgrading from 0.4.x must also follow the breaking-change
migrations in the historical 0.5.0 changelog.

<!-- generated:changes:start -->
## Changes in this release

### Added

- New crate `rvoip-sip-policy`: transport-independent SIP policy evaluation.
  Build a rule pack in Rust or load a versioned JSON pack, compile it with
  `PolicyEngine`, and reload it atomically at runtime. Ingress rules screen
  requests by User-Agent product per listener (initial requests only by
  default), authorization rules require verified route permissions, and
  observe mode records decisions without rejecting. It is an optional
  dependency of `rvoip-sip` and `rvoip-sip-transport` behind the `sip-policy`
  feature; attach a policy to a listener with `with_ingress_policy`. (#516)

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

- `rvoip-webex-byova` WebSocket responses that advertise `INPUT_VOICE_DTMF`
  now include `input_handling_config.dtmf_config`, with the same collection
  settings as the gRPC transport: a 3 s inter-digit timeout, `#` to finish and
  up to 32 digits. (#525)

### Documentation

- `PolicyEngine::reload`, `ReloadError::RevisionCapacity` and the
  `rvoip-sip-policy` README explain when the live-revision bound is reached
  (callers that keep a request snapshot, such as the proxy for up to 64 s, keep
  its revision alive), that the error leaves the active pack serving, and how to
  retry. (#526)
<!-- generated:changes:end -->

<!-- generated:qualification:start -->
## Qualification record

Candidate `e4be373c44359dd8853b4b3bdd7f2b4c046c09cc` passed `76` gates in the protected `release-patch-smoke` [workflow run](https://github.com/eisenzopf/rvoip/actions/runs/47619819960): workspace crate tests, integration and regression tests, standalone examples, doc tests, direct ICE and TURN relay regressions, and package inventory checks. Benchmarks, load/soak tests, long fuzz campaigns, and external interoperability qualification were intentionally not run. This is reduced patch qualification.

The `0.5.4` version-bump commit must pass the same profile, bound to its exact commit, before protected publication. Reused receipts require matching inputs; the release archives include the accepted-gate ledger and explicit NOT RUN performance report.
<!-- generated:qualification:end -->
