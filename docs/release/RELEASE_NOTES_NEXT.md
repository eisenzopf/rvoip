# rvoip 0.5.10 Release Notes

<!-- hand-written:summary:start -->
RELEASE-NOTES-TODO: say in two or three sentences what this release adds, changes and fixes, for a user deciding whether to upgrade.

The workspace publishes all 50 public crates together; the Rust requirement is 1.95.
<!-- hand-written:summary:end -->

## Highlights

<!-- hand-written:highlights:start -->
- RELEASE-NOTES-TODO: one bullet per change a user should know about, most important first.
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

**NOT RUN for 0.5.10.** The shorter path intentionally omits benchmarks, load,
long-running soak/fuzz campaigns, and extended external interoperability jobs.
The 0.5.0 benchmark reports remain historical evidence for their recorded
commits and environments; they are not a new performance measurement of 0.5.10.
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
RELEASE-NOTES-TODO: say what stays compatible and list every default behaviour that changes, or say that none does.
<!-- hand-written:compatibility:end -->

Applications upgrading from 0.4.x must also follow the breaking-change
migrations in the historical 0.5.0 changelog.

<!-- generated:changes:start -->
## Changes in this release

### Added

- `rvoip-testkit` is now published to crates.io. Add it as a dev-dependency to
  test your own adapter, media code or store backend: `FakeConnectionAdapter` and
  `FakeMediaStream` drive a real `Orchestrator` without a network,
  `accepted_inbound_call` sets up one accepted call, and the `conformance` suites
  check `MessageStore`, `ConversationStore` and `VconStore` implementations. (#657)
- `rvoip-client`: `Client::send_message` now sends a plain-text message over
  UCTP instead of returning `NotImplemented`. It uses the client's live
  Connection in the given Conversation and returns the ID of the message sent.
  If the client has no live Connection there, it returns
  `ClientError::SessionNotFound`. If it has several, it returns
  `ClientError::Protocol` and sends nothing; choose one with
  `SessionHandle::send_data_message`. (#658)
- AI agents can receive the keys a caller presses. A `DialogManager` attached with
  `Orchestrator::attach_ai` opts in by overriding `supports_input`, and then gets
  each DTMF keypress once, in order, through the new `on_input`, which returns a
  `DialogAction` as `turn` does. A keypress made during a turn waits for the turn
  to finish, and one made during a reply cuts the reply off. Up to 64 keypresses
  can wait; a further one is dropped with a warning and counted in
  `rvoip_ai_input_dropped_total`. Managers that do not opt in behave as before.

  In `rvoip-harness`, an `InProcessAiSession` opts in with its own
  `supports_input` and reads keypresses from `InProcessAiMedia::take_input`;
  `send_dtmf` on `InProcessAiAdapter` delivers them instead of returning
  `NotImplemented`.

  `ConnectionAdapter::dtmf_input_support` tells an application whether a
  Connection accepts DTMF. `rvoip-vapi` reports `Unsupported`, because the Vapi
  WebSocket transport has no message for it. The new types redact digits from
  `Debug`, and the debug log line for DTMF forwarded across a bridge now gives the
  number of digits instead of the digits. (#660)

### Fixed

- An in-dialog BYE challenged with 401 or 407 no longer intermittently times out
  when the challenge arrives very quickly, as it does from a loopback or LAN peer.
  The challenge could be processed before the BYE's transaction was recorded and
  was then dropped as stale, so no authenticated retry was sent and `send()`
  failed with a timeout after Timer F. Likewise, a fast 200 OK to the
  authenticated retry could be dropped as stale, leaving the call without its
  `CallEnded` event. Both responses are now matched only after the sending
  request has been recorded. (#655)
- Log messages no longer include the DTMF digits sent or received on a call.
  Several did, some at INFO level, so a PIN or card number keyed in by a caller
  could end up in application logs. Events and callbacks still carry the digit. (#659)
- Caller speech now interrupts an AI agent attached with
  `Orchestrator::attach_ai`, as documented. Previously speech during a reply was
  handled only after the reply had finished, and `Event::BargeInDetected` was
  never emitted. Any ASR result with text during playback, partial or final, now
  cancels the playback and emits the event once. One that arrives while the reply
  is still being decided or synthesized drops the reply without the event. A final
  result still gets its `turn` exactly once.

  Results whose text is empty or only whitespace do not interrupt. A final one
  gets its `turn` after the reply, as before. At most 64 are held during replies;
  a further one is dropped and counted in `rvoip_ai_input_dropped_total` with
  `kind="empty_transcript"`.

  Applications will see agents stop talking where they previously finished. If the
  ASR provider transcribes an echo of the agent's own audio, that also interrupts
  the agent. (#661)
- Replacing a bridge destination no longer hangs when one of the connections
  involved ends at the same moment. A media route added while that connection's
  media graph was shutting down could be accepted but never activated, so
  `replace_bridge_destination` waited forever. Such a route is now refused and
  the replacement returns an error. (#662)
- RTP and RTCP no longer keep going to an old address when the peer's address
  changes while a packet is being sent. Before any media arrived from the peer,
  each send recorded its destination as the peer's address. A send that overlapped
  a re-INVITE, a changed `a=rtcp:`, or the first packet from a peer behind NAT
  could put the old address back, and later packets followed it.

  `UdpRtpTransport::set_remote_rtp_addr` and `set_remote_rtcp_addr` now decide the
  remote address. Once one has been called, a raw send to another destination still
  goes there but no longer changes the stored address. A transport with no address
  set still takes it from its sends. (#663)
<!-- generated:changes:end -->

<!-- generated:qualification:start -->
## Qualification record

Candidate `e0f2fe2242d3fbf915684b0b4825b8bcc584f435` passed `77` gates in the protected `release-patch-smoke` [workflow run](https://github.com/eisenzopf/rvoip/actions/runs/49643094514): workspace crate tests, integration and regression tests, standalone examples, doc tests, direct ICE and TURN relay regressions, and package inventory checks. Benchmarks, load/soak tests, long fuzz campaigns, and external interoperability qualification were intentionally not run. This is reduced patch qualification.

The `0.5.11` version-bump commit must pass the same profile, bound to its exact commit, before protected publication. Reused receipts require matching inputs; the release archives include the accepted-gate ledger and explicit NOT RUN performance report.
<!-- generated:qualification:end -->
