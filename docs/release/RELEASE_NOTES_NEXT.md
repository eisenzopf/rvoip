# rvoip 0.6.1 Release Notes

<!-- hand-written:summary:start -->
rvoip 0.6.1 makes `RvoipApp`, still a developer preview, a more complete way to build a call server. Your handler can now hold, transfer and record a call, read the caller's key presses, place outbound SIP calls, connect an AI agent, and bring several people into one call. It also fixes messages, transfer results and key presses lost just before a hangup, and several WebRTC problems. Code written for 0.6.0 still compiles; some `RvoipApp` names are deprecated. Read Compatibility before upgrading.

The workspace publishes all 50 public crates together; the Rust requirement is 1.95.
<!-- hand-written:summary:end -->

## Highlights

<!-- hand-written:highlights:start -->
- Call controls: `Call::hold`, `resume`, `send_dtmf`, `next_key`, `transfer` and `start_recording`.
- Outbound calls: `RvoipApp::dial` calls a SIP phone or number and gives you the same `Call` as an inbound one.
- AI agents: `Call::connect_agent` puts an agent on the call, built from your own providers or hosted by Vapi, and `connect_user` hands the caller to a person.
- Calls with several people: `Call::add_user` brings in more users, and everyone hears everyone.
- Clearer names: `RvoipApp` says *caller* and *user* instead of *customer* and *employee*. The old names still work.
- SIP reliability: messages, transfer results and key presses sent just before a hangup are no longer lost, and a normal hangup is no longer occasionally reported as a media failure.
- WebRTC: audio and video of one peer play in sync, STUN URLs without a port work, and `on_track` reports the stream's SSRC and codec.
- Documentation: the README starts with a quick start and says which interface to use for what.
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

**NOT RUN for 0.6.1.** The shorter path intentionally omits benchmarks, load,
long-running soak/fuzz campaigns, and extended external interoperability jobs.
The [published 0.6.0 notes](https://github.com/eisenzopf/rvoip/blob/v0.6.0/docs/release/RELEASE_NOTES_NEXT.md)
give the last measured results; they are not a new performance measurement of
0.6.1. General-user 10,000 CPS full-media capability remains outside this
release's claims.

## Interoperability

The extended Asterisk, FreeSWITCH, Jambonz OSS, Kamailio, OpenSIPS, and SIPp
release matrix was not repeated by this patch profile. Regular automated
integration tests remain included. Use the full release profile when that
extended qualification is required.

For context, the [published 0.6.0 notes](https://github.com/eisenzopf/rvoip/blob/v0.6.0/docs/release/RELEASE_NOTES_NEXT.md)
describe the last full run, including the Jambonz OSS 0.9.15 profile:
`Endpoint`, `StreamPeer`, and `CallbackPeer` over UDP, PCMU/PCMA audio, DTMF,
CANCEL, and transfer. Its exclusions include G.729, AMR, TLS/SRTP, WebRTC, and
PSTN. Those boundaries remain historical; this patch does not claim a fresh
execution or expand them. The transfer `Referred-By` header remains optional.
The new AI agent support was tested against a simulated Vapi server, not the
live service.

## Compatibility

<!-- hand-written:compatibility:start -->
0.6.1 is source-compatible with 0.6.0. The old `RvoipApp` names still work but give deprecation warnings, so a build that treats warnings as errors needs the new names first; `docs/MIGRATING_0.6.md` lists them.

These behaviours change:

- `RvoipApp` sends callers different wording: "The other person has left the call.", "Nobody is available." and "Voice bridge established." (#714)
- Key presses, SIP messages and transfer results that arrive just before a hangup are now delivered, before the call is reported as ended. Before, they could be lost. (#708, #716)
- A web page that receives audio and video from one rvoip WebRTC peer sees one `MediaStream` with two tracks instead of two streams. (#701)
- A closed WebRTC peer no longer reports itself as connected. (#700)
- A SIP call no longer refreshes, or ends, on a session timer when the answer names no refresher. (#702)
- `Event::AiTerminated` arrives as soon as an AI attachment ends, even when the caller is silent. (#718)
- The numeric value of `AppEventKind::CallEnded` changed. This matters only to code that casts the enum to an integer.
<!-- hand-written:compatibility:end -->

Applications upgrading from 0.4.x must also follow the breaking-change
migrations in the historical 0.5.0 changelog.

<!-- generated:changes:start -->
## Changes in this release

### Added

- `RvoipApp` calls can be controlled from the handler: `Call::hold`, `resume`,
  `send_dtmf`, `next_key`, `transfer` (blind, SIP callers only) and
  `start_recording`. A transport that does not support a control returns an error. (#716)
- `RvoipApp::dial` calls a SIP phone or number and returns a `Call` once it is
  answered, with the same controls as an inbound one. (#717)
- `Call::connect_agent` puts an AI voice agent on an `RvoipApp` call: one built from
  your registered speech and dialog providers, or one hosted by Vapi (feature
  `vapi`). `Call::connect_user` hands the caller over to a person. (#718)
- `Call::add_user` brings more users into an `RvoipApp` call, so that everyone
  hears everyone. (#719)

### Fixed

- A STUN server URL without a port, such as `stun:stun.example.com`, now uses
  the default port 3478. Before, it was skipped and the peer gathered no
  server-reflexive candidate. (#696)
- The track passed to `on_track` now carries the SSRC and the codec that the
  stream was received with. Before, `ssrcs()` was empty. (#697)
- The answering side of a WebRTC call now uses only the RTCP feedback types that
  both sides agreed on. Before, its sender also kept types from the offer that
  rvoip does not support. (#698)
- Every RTCP sender report now goes out together with an SDES CNAME, as RFC 3550
  requires, so receivers can match audio and video of one sender. (#699)
- A WebRTC peer that has been closed no longer reports itself as connected. (#700)
- Audio and video of one WebRTC peer now share a media stream and a CNAME, so
  browsers play them in sync.
  A web page that receives both now sees one `MediaStream` with two
  tracks, instead of two streams. (#701)
- A SIP caller without session timers no longer refreshes a call, or ends it,
  when the 2xx carries `Session-Expires` but names no refresher. (#702)
- An outbound SIP call that the other side hangs up is no longer occasionally
  reported as failed with "SIP media driver failed". It is reported as a
  normal end. (#707)
- A SIP message, transfer result or keypress that the other side sends just
  before hanging up is no longer occasionally lost. The app receives it before
  the call is reported as ended. (#708)
- A SIP call no longer loses its session when the process stood still for longer
  than an operation's time limit. The operation gets its time once more. (#709)
- Keys a caller pressed just before hanging up are no longer lost. (#716)
- An AI attachment that ends while the caller sends no audio is reported at once.
  Before, `Event::AiTerminated` waited for the next audio frame. (#718)

### Deprecated

- `RvoipApp` says *caller* and *user* instead of *customer* and *employee*. The
  0.6.0 names still work and are deprecated; `docs/MIGRATING_0.6.md` lists the new
  ones. The texts the app sends callers by itself changed too: "The other person
  has left the call.", "Nobody is available." and "Voice bridge established." (#714)

### Documentation

- The `rvoip` README says which API to use for what, and what `RvoipApp` does not
  do. The carrier guide and the roadmap no longer list work that 0.6.0 finished. (#714)
- The README starts with a quick start, then says which interface to use for SIP,
  WebRTC and UCTP and shows an example of each. The long capability, interop,
  performance and workspace tables moved to `docs/`. (#715)
- The README shows how to control, record and place calls, bring in a second
  person, and connect an AI agent with `RvoipApp`. (#724)
<!-- generated:changes:end -->

<!-- generated:qualification:start -->
## Qualification record

Candidate `0944c6d1395195bf1640c9f250db47ab8d0f65d7` passed `77` gates in the protected `release-patch-smoke` [workflow run](https://github.com/eisenzopf/rvoip/actions/runs/52221186481): workspace crate tests, integration and regression tests, standalone examples, doc tests, direct ICE and TURN relay regressions, and package inventory checks. Benchmarks, load/soak tests, long fuzz campaigns, and external interoperability qualification were intentionally not run. This is reduced patch qualification.

The `0.6.1` version-bump commit must pass the same profile, bound to its exact commit, before protected publication. Reused receipts require matching inputs; the release archives include the accepted-gate ledger and explicit NOT RUN performance report.
<!-- generated:qualification:end -->
