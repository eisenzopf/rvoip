# rvoip 0.5.1 Release Notes

0.5.1 adds UDP TURN transport and per-contact Amazon Connect relay credentials,
plus an explicit shorter patch-release path. The workspace publishes all 48
public crates together; the Rust requirement remains 1.95.

## TURN and ICE

WebRTC peers can allocate UDP relays, route media through the selected relay,
and release allocations on close or drop. The regression suite covers relay
nomination, exact packets in both directions, invalid credentials, server
fallback, and cleanup. The runnable example also verifies direct ICE with
`ice_servers: []`.

Amazon Connect can obtain temporary credentials from Chime `JOIN_ACK`, with
configurable credential sources, relay-only policy, and timeouts. Empty static
ICE servers do not disable contact-specific relay provisioning. The existing
candidate retry budget is unchanged. TURN over TCP/TLS and replacement Chime
credentials during an established contact are not included.

Start with [the TURN/ICE test recipe](../TURN_ICE.md) and
[Connect relay configuration](../CONNECT_TURN.md). Local protocol tests do not
claim live-provider or arbitrary-NAT compatibility.

## Release checks

This release uses `release-patch-smoke`: regular unit, integration, regression,
example, and doc tests; explicit direct ICE and TURN relay checks; formatting,
Clippy, feature-bundle builds, and package inventory checks. Final crate
archives are built and verified once by the protected publisher. Signed evidence binds
the complete selected gate set to the qualified source commit. See the
qualification record below and the GitHub release attachments for commands,
results, and fresh/reused evidence.

## Performance evaluation

**NOT RUN for 0.5.1.** The shorter path intentionally omits benchmarks, load,
long-running soak/fuzz campaigns, and extended external interoperability jobs.
The 0.5.0 benchmark reports remain historical evidence for their recorded
commits and environments; they are not a new performance measurement of 0.5.1.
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

Existing default behavior remains available. Configure relay-only behavior
explicitly when direct media destinations are blocked, and keep credentials,
server URLs, ports, and timeouts deployment-specific. Applications upgrading
from 0.4.x must also follow the breaking-change migrations in the historical
0.5.0 changelog.

<!-- generated:changes:start -->
## Changes in this release

### Fixed

- The managed MoQ relay test accepts either valid first-subscriber cache state.
  Exact audio, retained-fetch, cleanup, and deterministic cold-fallback checks
  remain enforced. This is a test correction, with no runtime change.

### Added

- Add UDP TURN allocation and relay media transport, per-contact Amazon Connect
  credentials from Chime JOIN_ACK or the configured control endpoint, configurable
  relay-only ICE, bounded allocation/send/close operations, and allocation cleanup.
  Regular regression tests and runnable examples check relay nomination, exact
  bidirectional packets, invalid credentials, fallback, cleanup, and direct ICE
  with an empty ICE-server list. TCP/TLS TURN and credential replacement during an
  established contact remain outside this implementation. (#482)
- Patch releases can explicitly select `release-patch-smoke` to run regular unit,
  integration, regression, example, and doc tests, including direct ICE and TURN
  relay checks, without benchmark, soak/load, or extended release jobs. Package
  verification and signed exact-commit evidence remain required. Reports disclose
  the reduced scope and mark performance qualification NOT RUN; feature and
  breaking releases retain full qualification. (#484)

### Documentation

- The rvoip-sip README, release checklist, compatibility and RFC matrices,
  security posture, topology profiles, interop plan, PBX lab README, and
  `docs/CARRIERS.md` now cite the published 0.5.0 qualification (run
  45304004340), including the first protected evidence for the Asterisk and
  FreeSWITCH RTCP and session-timer cells and the RFC 7501/7502 benchmark rates.
  Its reports are archived under
  `crates/sip/rvoip-sip/docs/releases/qualification/20261124T012650Z-45304004340`. (#474)
- The 0.5.0 RFC 7501/7502 benchmark report (IETF format) is now in the
  repository, in the 0.5.0 qualification archive, and linked from the README,
  the rvoip-sip README and `RFC7502_BENCHMARK.md`. It covers the sustained
  Session Establishment Rates of rvoip-bench-uas on one c8i.4xlarge, the test
  setup, every search trace, the RFC 6076 metrics, and the R4 overload and
  recovery trial. The README adds a short "Performance at a glance (0.5.0)"
  table from the same evidence. (#481)

## Changes in this release

### Changed

- `rvoip-sip-proxy` now applies a configurable policy to an initial
  (out-of-dialog) request that carries a preloaded Route: a Route value that
  remains after the proxy removes its own entry and that names neither a
  configured local URI nor the proxy's Record-Route identity. The default,
  `PreloadedRoutePolicy::Reject`, answers such a request with
  `403 Forbidden`, so the route function always chooses the next hop of a new
  request. `PreloadedRoutePolicy::Strip` removes the foreign Route values and
  forwards to the route function's target. To keep the previous behaviour of
  forwarding to the first preloaded Route, use
  `ProxyRuntimeOptions::with_preloaded_route_policy(PreloadedRoutePolicy::Follow)`,
  or `StatefulProxy::set_preloaded_route_policy` at runtime (for example on
  `ProxyCoordinator::proxy()`). `ProxyRuntimeOptions::with_preloaded_route_hook`
  and `StatefulProxy::set_preloaded_route_hook` decide per request. In-dialog
  requests and Route values produced by the proxy's own Record-Route are
  unchanged. (#495)
- `rvoip-sip` now answers an inbound REFER that the application neither
  accepts nor rejects within the 500 ms decision window with `603 Decline`
  instead of `202 Accepted`. Applications that call `accept_refer` after
  `Event::ReferReceived`, or return `true` from a `CallbackPeer`
  `on_refer_received` hook, are unaffected. To keep the previous behaviour, set
  `Config::auto_accept_unanswered_refer` to `true` (or use
  `Config::with_auto_accept_unanswered_refer(true)`). The `refer_to` reported
  for a SIP or SIPS Refer-To, and used when the REFER is accepted, no longer
  carries embedded URI headers (`?name=value`) other than `Replaces`; the
  unmodified header is still available on the event's `request`. (#495)
- SIP TCP and TLS connections now buffer at most 1 MiB for a single inbound
  message (start line, headers and body). A connection whose next message
  declares or reaches a larger size is closed and its receive buffer released;
  other connections are unaffected. This is a changed default: the previous
  ceiling was the framing limit of 64 KiB of headers plus a 16 MiB body. UDP
  datagrams and WebSocket messages keep their own 64 KiB limits. Set the limit
  with `Config::with_sip_stream_max_message_bytes`, or per transport with
  `TcpFlowConfig::with_max_message_bytes` and
  `TlsFlowConfig::with_max_message_bytes`; pass
  `rvoip_sip_core::framing::MAX_SIP_MESSAGE_BYTES` to restore the earlier
  behaviour. The default is exported as
  `rvoip_sip_transport::DEFAULT_MAX_STREAM_MESSAGE_BYTES`.

  A UDP parse worker now keeps running when handling one datagram panics: the
  datagram is dropped, counted as a parse failure, and logged at warn without
  its contents. Later datagrams are still received. This applies to builds
  where panics unwind; under `panic = "abort"` (the workspace release profile)
  a panic still ends the process.

  The SIP URI, Error-Info and Contact parsers, the Content-Disposition builder
  and the JSON path accessor no longer print to stdout or stderr. The URI and
  Error-Info paths used to write rejected input there; the remaining notes are
  `tracing` debug events that carry no message content. (#496)

### Fixed

- The SIP header parser now limits how deeply comments may nest in headers
  such as `Server`, `User-Agent` and `Retry-After`. A comment nested deeper
  than `MAX_COMMENT_DEPTH` (32 levels, in `rvoip_sip_core::parser::quoted`) is
  rejected instead of being parsed recursively without limit. The rest of the
  message still parses; the affected header is kept as received
  (`TypedHeader::Other`) rather than as a typed value. Real comments nest one
  or two levels, so valid headers are unaffected. (#486)
- SDP parsing now returns an error, instead of panicking, when a number does
  not fit its type. This covers `r=` repeat times and other typed-time values
  (including the `d`/`h`/`m`/`s` unit conversion, which is now checked) and the
  layer counts in a video `scalability-mode` value. An inbound offer with such a
  value is rejected like any other malformed SDP. Values that fit, up to
  `u64::MAX` seconds and `u32::MAX` layers, parse as before. (#487)
- Malformed DTLS handshake and record input to the retained in-house DTLS
  parsers in `rvoip-rtp-core` (`rvoip_rtp_core::dtls`) now returns an error
  instead of panicking. Every handshake, handshake-header and extension parser
  checks each length field before reading it. ClientHello and ServerHello parse
  extensions only inside the declared extensions block. Handshake bodies with
  trailing bytes, and a ServerKeyExchange with a truncated signature, are
  rejected. The CBC record decryptor returns an error for an empty record, a
  record shorter than its MAC, or a key or IV of the wrong length. The
  `dtls-webrtc` DTLS-SRTP path is unchanged. (#488)
- `media_quality()` no longer reports received RFC 4733 telephone-event (DTMF)
  packets as lost. They share the stream's RTP sequence numbers, so they now
  count in `packets_received` and take part in loss, duplicate and reorder
  tracking, on both media executors. They are still kept out of audio decoding,
  are not used as jitter samples, and DTMF events are delivered as before.
  Previously every digit received read as a few percent of packet loss and a
  lower MOS. (#492)
- `AudioSender::send` and `EndpointAudioSender::send` apply back-pressure
  instead of ending outbound audio. When a call's bounded outbound queue (nine
  20 ms frames plus the one being sent) is full, `send` now waits for room for
  up to the new `Config::audio_send_timeout` (default 60 ms, three frame
  periods), so a producer faster than real time, such as TTS or a file reader,
  is paced instead of refused. A queue that stays full past the wait refuses
  only that frame, with `SessionError::Timeout` instead of a redacted
  `SessionError::Other`, and the stream stays open: previously the first full
  queue closed and flushed it, and every later `send` failed for the rest of
  the call. New `send_timeout` and `try_send` methods on both senders return
  the typed `AudioSendError::Overloaded { capacity_frames, pending_frames }`.
  In `rvoip-audio-send-queue`, a full queue no longer closes it: `try_send`
  returns `Overloaded` and stays open, and the new `Sender::send` /
  `Sender::send_timeout` wait for capacity. A media failure or the end of the
  call still ends the stream as before. (#493)
- The `rvoip-rtp-core` adaptive jitter buffer (`AdaptiveJitterBuffer`) now
  compares RTP sequence numbers and timestamps with serial-number arithmetic
  (RFC 3550, RFC 1982). Wrap-around at 65535 -> 0 and `u32::MAX` -> 0, and
  extreme values, no longer overflow in debug builds or mis-order packets: a
  packet from before a wrap plays before one after it, a full buffer drops its
  oldest packet rather than its numerically lowest one, and the jitter estimate
  across a timestamp wrap is the real step. A sequence-number jump backwards
  beyond the reorder window is confirmed by a second consecutive packet, after
  which the buffer resynchronizes on the new numbering (RFC 3550 §A.1).

  The RTP payload type decoded as RFC 4733 telephone-event (DTMF) is now
  configurable. `UdpRtpTransport` and `RtpSession` gain
  `set_telephone_event_payload_type(Option<u8>)` and
  `telephone_event_payload_type()`; the `rvoip-rtp-core` default stays 101.
  `rvoip-media-core` sets it per session from its negotiated media: the
  telephone-event payload type recorded with `MediaConfig::with_telephone_event`
  (which `rvoip-sip` sets from the SDP answer) when there is one, otherwise 101
  as before, except when 101 carries the session's negotiated audio codec.
  Telephone events on a negotiated payload type other than 101 are now decoded
  as DTMF, and payload type 101 carrying a negotiated codec is now delivered as
  that codec's media instead of being decoded as DTMF. Opus and AMR accept 101
  as their dynamic payload type. Telephone events on the decoded payload type
  are still counted in the stream statistics. Sessions that negotiate
  telephone-event on 101, or none, are unchanged. (#497)

### Security

- Dependency policy accepts RUSTSEC-2026-0620 (`curve25519-dalek` 4.1.3, AVX-512
  backend) in `deny.toml` and the release gate's `cargo audit`. The crate arrives
  only through `dtls` -> `x25519-dalek` 2.0.1. The affected backend is selected
  only by nightly builds on AVX-512IFMA/VL CPUs, rvoip builds on stable, and the
  x-only multiplication that x25519 key agreement uses is unaffected. The entry
  goes once `dtls` ships on `curve25519-dalek` >= 5.1.

  The release gate's `cargo audit` also accepts RUSTSEC-2026-0258 (`h2` 0.3.27,
  a low-severity HTTP/2 denial of service). It arrives only through the
  `rtc-signal` dev-dependency of `rvoip-webrtc-stack`, via `hyper` 0.14, which
  cannot use the patched `h2` 0.4.16; nothing that ships depends on it. The entry
  goes once that dev-dependency is replaced or moves to `hyper` 1. (#498)
- `rvoip-stir-shaken` no longer trusts any certificate by default, and its
  certificate fetch can no longer be pointed at internal addresses.

  **Behaviour change.** A `ShakenVerifier` with no STI-CA trust anchors (the
  `ShakenVerifierConfig::default()` case) now returns
  `VerificationOutcome::BadChain` for every PASSporT; restore the old
  behaviour with `ShakenVerifierConfig::default().danger_accept_any_certificate()`.
  `ReqwestCertResolver` no longer follows redirects (allow them with
  `with_max_redirects(n)`) and refuses non-public addresses (allow them with
  `danger_allow_non_public_addresses(true)`). It fetches over https only and
  ignores system proxies. With no host allow-list set, any public host is
  allowed; an explicitly empty `with_allowed_hosts` list refuses every host.

  `ShakenVerifier` now fails closed. With no trust anchors configured it
  fetches nothing. Previously an empty trust store skipped chain validation,
  so a PASSporT signed with any self-signed certificate verified as `Valid`
  at any attestation level. Install anchors with
  `ShakenVerifierConfig::with_trust_anchors`. The opt-out is also available as
  `TrustStore::danger_accept_any_certificate()`. The verifier also checks the
  `orig`/`dest` claims and `iat` freshness before it fetches the certificate,
  so a stale or mismatched PASSporT never triggers a fetch.

  `ReqwestCertResolver` treats the `info=` URL as untrusted. It refuses
  loopback, private, link-local, unique-local, multicast, unspecified and
  other non-public addresses, including IPv4-mapped and IPv4-compatible IPv6
  forms. It checks the addresses it actually connects to, so DNS rebinding
  does not get around the check. It applies a 2 s connect timeout and a 5 s
  total timeout, and aborts a body over the 256 KiB cap while reading it
  instead of after buffering it. New builder methods make each limit
  configurable: `with_timeout`, `with_connect_timeout`, `with_max_redirects`
  (every hop is re-validated), `with_allowed_hosts`, and
  `danger_allow_non_public_addresses` for a certificate repository on a
  private network. (#499)
- rvoip-ice-core's STUN parser now ignores every attribute that follows
  MESSAGE-INTEGRITY, apart from MESSAGE-INTEGRITY-SHA256 and FINGERPRINT, and
  every attribute that follows MESSAGE-INTEGRITY-SHA256, apart from FINGERPRINT
  (RFC 8489 §14.5/§14.6). Before, such attributes (USE-CANDIDATE, PRIORITY,
  ICE-CONTROLLING/CONTROLLED, USERNAME, XOR-MAPPED-ADDRESS) were treated as
  authenticated even though the HMAC does not cover them. ERROR-CODE values
  outside class 3-6 / number 0-99 are now dropped instead of being folded into
  another code. The ICE agent also caps the peer-reflexive candidates it learns
  from inbound checks at 64 by default
  (`DEFAULT_MAX_PEER_REFLEXIVE_CANDIDATES`); past the cap, checks from further
  unknown sources are still answered but learn nothing, and `0` disables
  learning. Set it with `IceAgent::set_max_peer_reflexive_candidates`, or in
  rvoip-sip with the new `Config::ice_max_peer_reflexive_candidates` field; to
  keep the previous unbounded behaviour, set it to `usize::MAX`. (#501)
- **Behaviour change: symmetric RTP now latches by policy.** The new default,
  `SymmetricRtpLatchPolicy::LearnAtSetup`, changes two things:

  - plain RTP from a source other than the exact signalled address now needs a
    three-packet same-SSRC probation run before it is delivered and becomes the
    outbound destination, and learning happens only at call setup or after the
    signalled address changes;
  - a latched call no longer moves to another IP until the signalled address
    changes, or `SymmetricRtpPolicy::allow_ip_change` is set. Same-IP port
    rebinds keep the existing `SymmetricRtpPolicy` limits (probation and
    `max_rebindings`).

  To restore the old first-packet-wins behaviour, set
  `SymmetricRtpLatchPolicy::Any`, for example
  `SipRuntimeConfig::default().with_symmetric_rtp_latch_policy(SymmetricRtpLatchPolicy::Any)`.

  Before this change, the first packet from any source could set a call's
  symmetric-RTP latch and become the outbound destination, and every re-INVITE
  reopened that window. The default `LearnAtSetup` latches:

  - the signalled address at once;
  - any source whose packets pass SRTP authentication at once;
  - plain RTP from any other port or IP only after the same-SSRC probation run
    (three packets by default, which are not delivered).

  Learning happens only at call setup and after the signalled address really
  changes, as with Asterisk's `strictrtp`. A re-INVITE that repeats the
  signalled address keeps the established latch and does not reopen learning.
  The signalled address reclaims a latch learned elsewhere. With nothing
  signalled yet, the first valid packet still latches, and the latch is checked
  again as soon as an address is signalled.

  Unencrypted RTP can still lose a race during the setup-time learning window
  to an off-path sender that completes probation before the real peer's first
  packet arrives; a packet from the exact signalled address then takes the
  latch back. SRTP or ICE closes this window.

  Stricter policies are opt-in:

  - `NatAware` learns plain RTP from another IP only when the signalled address
    is private, shared (CGNAT), link-local or unspecified;
  - `SignalledOrAuthenticated` learns only the signalled IP or SRTP-authenticated
    sources;
  - `SignalledIpOnly` learns only the signalled IP.

  `Any` is the old first-packet-wins behaviour.

  Set the policy with `SipRuntimeConfig::with_symmetric_rtp_latch_policy` in
  rvoip-sip, `MediaSessionController::with_symmetric_rtp_latch_policy`,
  `RtpSession::set_symmetric_rtp_latch_policy` or
  `UdpRtpTransport::set_symmetric_rtp_latch_policy`.

  Inbound SRTP now commits its replay window only after the source check, so a
  replayed copy from another source no longer consumes the genuine packet's
  index or passes rebinding probation. RTCP from unexpected sources, both on
  the RTCP port and multiplexed, is now dropped before SRTCP or the session
  sees it, so off-path RTCP (a BYE, for example) no longer ends the stream. (#502)
- **Behaviour change: inbound SUBSCRIBE is now refused (`403 Forbidden`) by
  default.** To restore the previous behaviour, set
  `SubscriptionPolicy::accept_all()` (add `.with_max_expires_secs(86400)` for the
  old one-day maximum) with `Config::with_sip_subscription_policy` (`rvoip-sip`)
  or `DialogConfig::with_subscription_policy` (`rvoip-sip-dialog`), or opt in per
  event package with `SubscriptionPolicy::default().accept_event_packages(["presence"])`.

  Inbound SUBSCRIBE requests are now admitted by a policy, and the subscriptions
  they create are freed when they end. Before, any party that could reach a
  `UnifiedCoordinator` (or a `rvoip-sip-dialog` `SubscriptionManager`) got
  `200 OK` for the `presence`, `dialog`, `message-summary` and `refer` event
  packages with up to a one-day `Expires`, and the subscription dialog stayed in
  memory after it was unsubscribed, expired or terminated, so a stream of
  anonymous SUBSCRIBEs grew memory without bound.

  The new `Config::sip_subscription_policy` (`rvoip-sip`), also
  `DialogConfig::subscription_policy` and `SubscriptionManager::set_policy`
  (`rvoip-sip-dialog`), takes a `SubscriptionPolicy`. Its default rejects every
  new subscription with `403 Forbidden` and keeps no state, caps a granted
  `Expires` at 3600 seconds, and holds at most 1024 subscriptions, 64 per source
  IP, answering `503` with `Retry-After` beyond a cap. An in-dialog SUBSCRIBE now
  refreshes the existing subscription, and `Expires: 0` removes it; neither
  creates a second dialog. Applications can decide each request with
  `SubscriptionManager::set_subscribe_authorizer`. REFER transfers (RFC 3515
  implicit subscriptions) and outbound subscriptions are unchanged. The API is
  unchanged; only the default admission differs. (#503)
<!-- generated:changes:end -->

<!-- generated:qualification:start -->
## Qualification record

Candidate `fa09d7213dc41e5482a51c94cb31672f325084a2` passed `74` gates in the protected `release-patch-smoke` [workflow run](https://github.com/eisenzopf/rvoip/actions/runs/45696234357): workspace crate tests, integration and regression tests, standalone examples, doc tests, direct ICE and TURN relay regressions, and package inventory checks. Benchmarks, load/soak tests, long fuzz campaigns, and external interoperability qualification were intentionally not run. This is reduced patch qualification.

The `0.5.1` version-bump commit must pass the same profile, bound to its exact commit, before protected publication. Reused receipts require matching inputs; the release archives include the accepted-gate ledger and explicit NOT RUN performance report.
<!-- generated:qualification:end -->
