# rvoip 0.6.2 Release Notes

<!-- hand-written:summary:start -->
rvoip 0.6.2 is a fix release. It fixes SIP calls that stayed silent, were hung up or missed a hold; a WebRTC memory leak; and a recording that could block a call under load. It adds no features, and code written for 0.6.1 compiles without changes. Read Compatibility for the behaviours that change.

The workspace publishes all 50 public crates together; the Rust requirement is 1.95.
<!-- hand-written:summary:end -->

## Highlights

<!-- hand-written:highlights:start -->
- Memory: a closed WebRTC peer connection is now freed once the application drops its handles. Before, each one stayed in memory until the process ended.
- Session refresh: the answer to a re-INVITE refresh is ACKed at once, so the other side no longer hangs up a healthy call.
- Late answers: a phone picked up seconds after its dial was cancelled now gets the ACK and BYE that end the call, instead of silence.
- Hold: an SDP offer with the address 0.0.0.0 puts the call on hold, as older phones mean it. Offers with ICE are not affected.
- Recording: starting a recording under load can no longer block the call and everybody joining it.
- Audio: a lost packet no longer changes how later losses are filled, or stops playout at the start of a stream.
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

**NOT RUN for 0.6.2.** The shorter path intentionally omits benchmarks, load,
long-running soak/fuzz campaigns, and extended external interoperability jobs.
The [published 0.6.0 notes](https://github.com/eisenzopf/rvoip/blob/v0.6.0/docs/release/RELEASE_NOTES_NEXT.md)
give the last measured results; they are not a new performance measurement of
0.6.2. General-user 10,000 CPS full-media capability remains outside this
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
0.6.2 is source-compatible with 0.6.1.

These behaviours change:

- A SIP offer with the connection address 0.0.0.0 and no ICE is treated as a hold. Before, it was answered with `sendrecv`. (#712)
- An ICE offer with the address 0.0.0.0, port 9 and listed candidates now uses ICE. Before, ICE was turned off for that call. (#712)
- A 422 Session Interval Too Small that demands more than one day is no longer followed. A new call then fails with 422, and a refresh keeps the agreed interval. (#728)
- `write_rtcp` on a received WebRTC track returns `ErrBufferFull` or `ErrClosedPipe`. Code that matched `Error::Other` for these cases needs the new variants. (#720)
<!-- hand-written:compatibility:end -->

Applications upgrading from 0.4.x must also follow the breaking-change
migrations in the historical 0.5.0 changelog.

<!-- generated:changes:start -->
## Changes in this release

### Fixed

- A phone that is picked up seconds after its dial was cancelled now gets the
  ACK and the BYE that end the call. Before, `SipAdapter` forgot a cancelled
  dial after two seconds, and the person who picked up heard silence until the
  phone gave up. (#710)
- The 2xx to a session refresh by re-INVITE is now ACKed as soon as it arrives.
  Before, only a repeated 2xx was ACKed, so a peer could wait for the ACK and
  hang up a healthy call. (#711)
- An SDP offer with the connection address 0.0.0.0 now puts the call on hold, as
  older phones mean it (RFC 3264 section 8.4). Before, it was answered with
  `sendrecv`. An offer with ICE is not a hold: there, 0.0.0.0 with port 9 means
  that the address is not known yet, and ICE now goes on even when the offer also
  lists candidates (RFC 8839 section 4.2.5). (#712)
- `write_rtcp` on a received WebRTC track now returns `ErrBufferFull` when its
  queue is full and `ErrClosedPipe` when the connection has ended. Before, both
  were `Error::Other` with a debug string. (#720)
- Starting a recording no longer holds the Session while it waits for its
  Conversation. Under load, this could stop the recording, a closing Conversation
  and everybody joining the call for good. (#721)
- A closed WebRTC peer connection is now freed once the application drops its
  handles. Before, each one stayed in memory until the process ended. (#722)
- A lost audio packet no longer changes the frame size that later losses are
  filled with. A loss between two packets with the same timestamp at the start
  of a stream no longer stops its playout. (#726)
- A 422 Session Interval Too Small that demands more than one day between
  session refreshes is no longer followed. Before, any value was accepted, and
  the call ran with a session timer that never came due. (#728)
<!-- generated:changes:end -->

<!-- generated:qualification:start -->
## Qualification record

Candidate `b8acc6df53115b27808c8902fd62ca664366881a` passed `77` gates in the protected `release-patch-smoke` [workflow run](https://github.com/eisenzopf/rvoip/actions/runs/52366379609): workspace crate tests, integration and regression tests, standalone examples, doc tests, direct ICE and TURN relay regressions, and package inventory checks. Benchmarks, load/soak tests, long fuzz campaigns, and external interoperability qualification were intentionally not run. This is reduced patch qualification.

The `0.6.2` version-bump commit must pass the same profile, bound to its exact commit, before protected publication. Reused receipts require matching inputs; the release archives include the accepted-gate ledger and explicit NOT RUN performance report.
<!-- generated:qualification:end -->
