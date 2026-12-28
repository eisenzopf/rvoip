# rvoip 0.6.0 Release Notes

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

This release uses the full `release-minor` profile. It runs the workspace unit,
integration, regression, example and doc tests; formatting, Clippy,
feature-bundle builds and package inventory checks; fuzz and dependency checks;
load tests and one-hour and two-hour soaks; interoperability runs against
external PBXs, proxies and test tools; and the RFC 7502 benchmark
confirmation. Final crate archives are built and verified once by the protected
publisher. Signed evidence binds the complete selected gate set to the
qualified source commit. See the qualification record below and the GitHub
release attachments for commands, results, and fresh/reused evidence.

## Performance evaluation

These results come from the candidate's protected qualification run, on the
machines and with the workloads recorded in its evidence:

| Test | Result |
| --- | --- |
| Call setup with real media, 2,000 CPS target, three runs | 65,000 of 65,000 calls succeeded in each run; the achieved rate averaged 1,857 CPS; setup latency p99 was 2.4 to 2.7 ms |
| One-hour soak, 30 calls at a time | 587 of 587 calls succeeded; nothing retained after the drain; memory growth 9.9 MB per hour against a limit of 15 |
| Two-hour soak, 500 calls at a time, caller and receiver in separate processes | 19,655 of 19,655 calls succeeded; nothing retained after the drain; receiver memory growth 5.5 MB per hour against a limit of 15 |
| High-density media burst, 160 CPS | every call succeeded; nothing retained after the drain |

The release qualification also requires the RFC 7502 confirmation of the
recorded session establishment rates on the pinned testbed. The signed
qualification artifact is the authority for every measured result, and the
GitHub release links it. General-user 10,000 CPS full-media capability remains
outside this release's claims.

## Interoperability

The candidate passed the external interoperability matrix:

- Asterisk and FreeSWITCH, including session timers.
- Jambonz OSS 0.9.15 over UDP with plain RTP: `Endpoint`, `StreamPeer` and
  `CallbackPeer`, PCMU/PCMA audio, DTMF, CANCEL, and transfer. G.729, AMR,
  TLS/SRTP, WebRTC and PSTN are outside the Jambonz profile. The transfer
  `Referred-By` header remains optional.
- Kamailio and OpenSIPS over UDP, TCP and TLS, with rvoip before and after the
  proxy.
- SIPp, libsrtp, and AMR-NB and AMR-WB rate changes over UDP and TLS.

The qualification does not place calls through live AI voice or speech
providers.

## Compatibility

<!-- hand-written:compatibility:start -->
RELEASE-NOTES-TODO: say what stays compatible and list every default behaviour that changes, or say that none does.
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
