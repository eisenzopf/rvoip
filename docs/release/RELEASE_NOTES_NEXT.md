# rvoip 0.6.3 Release Notes

<!-- hand-written:summary:start -->
rvoip 0.6.3 is a fix release. Transcriptions keep their last words, two memory leaks in the SIP parser are closed, and a malformed host name no longer makes the parser panic. It also adds one opt-in setting that limits a SIP call to known addresses. Read Compatibility for the behaviours that change.

The workspace publishes all 50 public crates together; the Rust requirement is 1.95.
<!-- hand-written:summary:end -->

## Highlights

<!-- hand-written:highlights:start -->
- Memory: reading the expiry or preference of a contact, as for every answer to a REGISTER, no longer keeps memory for the life of the process. Neither does a `WWW-Authenticate` header with a folded line.
- Parser: a SIP message with a host name that ends in two dots is refused with a parse error instead of a panic.
- Transcription: the final text is no longer lost when a transcription stops, the call hangs up or the audio ends. A provider that hangs while opening a stream no longer blocks the start.
- Group transcription: when one member's audio ends, only that member's transcript stops.
- WebRTC: an audio packet with an empty payload no longer reaches a transcription or AI provider, where it could stop the transcription.
- SIP: `Config::dialog_peers` can limit a call to the addresses of your carrier. It is off by default.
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

**NOT RUN for 0.6.3.** The shorter path intentionally omits benchmarks, load,
long-running soak/fuzz campaigns, and extended external interoperability jobs.
The [published 0.6.0 notes](https://github.com/eisenzopf/rvoip/blob/v0.6.0/docs/release/RELEASE_NOTES_NEXT.md)
give the last measured results; they are not a new performance measurement of
0.6.3. General-user 10,000 CPS full-media capability remains outside this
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
The AI agent support added in 0.6.1 was tested against a simulated Vapi server,
not the live service.

## Compatibility

<!-- hand-written:compatibility:start -->
0.6.3 is source-compatible with 0.6.2.

These behaviours change:

- Starting a transcription fails if the provider does not open its stream within the provider teardown timeout, 5 seconds by default. Before, it waited without a limit. `Orchestrator::set_provider_teardown_timeout` changes the limit. (#738)
- Stopping a transcription reads the provider's last results first, within the same limit, so final text can arrive after the stop was requested. (#738)
- In a per-member Session transcription, the end of one member's audio no longer ends the transcription for the others. (#738)
- A transcription provider no longer receives empty audio frames, and an empty WebRTC audio packet no longer reaches an AI attachment. (#729, #738)
- A SIP message with a host name that ends in two dots is refused. (#736)

`Config::dialog_peers` changes nothing until you set it. Many carriers answer from other machines than the one that was dialled, so list their networks before you turn it on. It can't be combined with ICE. (#725)
<!-- hand-written:compatibility:end -->

Applications upgrading from 0.4.x must also follow the breaking-change
migrations in the historical 0.5.0 changelog.

<!-- generated:changes:start -->
## Changes in this release

### Fixed

- A SIP application can now limit a call to the addresses of its carrier with
  `Config::dialog_peers`. Requests from other sources are refused, and a peer can
  no longer direct our requests or audio to an internal machine. The setting is
  off by default. List the carrier's networks before you turn it on. (#725)
- A WebRTC audio packet with an empty payload no longer reaches transcription or
  AI attachments as an audio frame. Before, a provider that rejected an empty
  frame stopped the transcription with a generic push failure, about every five
  seconds on a Chromium leg. (#729)
- Parsing a `WWW-Authenticate` header with a folded line no longer keeps a copy
  of the value in memory for the life of the process. (#733)
- A SIP message with a host name that ends in two dots is now refused with a
  parse error instead of a panic in the parser. (#736)
- A transcription no longer loses its final text when it stops, the call hangs up or the audio ends. A provider that hangs while opening a stream no longer blocks starting or draining a transcription, and a stream that opens late is closed. Empty audio frames are no longer sent to the transcription provider. In a per-member Session transcription, one member's ended audio now stops only that member's transcript. (#738)
- Reading the expiry or preference of a contact, as for every answer to a
  REGISTER, no longer keeps memory for the life of the process. (#739)
<!-- generated:changes:end -->

<!-- generated:qualification:start -->
## Qualification record

Candidate `dd2537d5e0ab1b9507d51d688d781a09994f1c79` passed `77` gates in the protected `release-patch-smoke` [workflow run](https://github.com/eisenzopf/rvoip/actions/runs/52596010754): workspace crate tests, integration and regression tests, standalone examples, doc tests, direct ICE and TURN relay regressions, and package inventory checks. Benchmarks, load/soak tests, long fuzz campaigns, and external interoperability qualification were intentionally not run. This is reduced patch qualification.

The `0.6.3` version-bump commit must pass the same profile, bound to its exact commit, before protected publication. Reused receipts require matching inputs; the release archives include the accepted-gate ledger and explicit NOT RUN performance report.
<!-- generated:qualification:end -->
