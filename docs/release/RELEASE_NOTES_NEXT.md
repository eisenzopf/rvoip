# rvoip 0.5.6 Release Notes

<!-- hand-written:summary:start -->
0.5.6 is a bug-fix release. Shutting down an `Endpoint` or
`UnifiedCoordinator` now frees its SIP stack, closing one audio channel no
longer stops a call's RTP reception, and a call can be cancelled while it is
ringing. It also adds an OS-resolver fallback on Windows and updates `p521`
for RUSTSEC-2026-0662. The API is unchanged apart from additions.

The workspace publishes all 49 public crates together; the Rust requirement is 1.95.
<!-- hand-written:summary:end -->

## Highlights

<!-- hand-written:highlights:start -->
- **Shutdown.** Shutting down an `Endpoint` or `UnifiedCoordinator` frees
  its SIP stack and stops its background tasks, so repeated create/shutdown
  cycles no longer leak memory.
- **Audio reception.** Closing a call's decoded-audio channel no longer ends
  RTP reception for that call; a channel registered later keeps receiving.
- **Hold.** Audio queued before a hold no longer plays after resume, and a
  packet lost right after resume is concealed with one frame.
- **CANCEL.** `CancelBuilder::send()` works in `Ringing` and `EarlyMedia`,
  and `CancelBuilder::with_sip_reason` sets an exact `Reason` header.
- **Windows DNS.** Resolvers built from the system configuration fall back to
  the OS resolver when RFC 3263 lookup fails.
- **Security.** `p521` is updated to 0.14.1 (RUSTSEC-2026-0662).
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

**NOT RUN for 0.5.6.** The shorter path intentionally omits benchmarks, load,
long-running soak/fuzz campaigns, and extended external interoperability jobs.
The 0.5.0 benchmark reports remain historical evidence for their recorded
commits and environments; they are not a new performance measurement of 0.5.6.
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
Every change is additive or a fix; existing code compiles and runs
unchanged. A few default behaviours change:

- `CancelBuilder::send()` on an outgoing call in `Ringing` or `EarlyMedia`
  now sends a CANCEL instead of returning an error.
- On Windows, a `HickoryResolver` built with `new_system` or
  `new_system_resilient` falls back to the OS resolver when RFC 3263
  resolution fails. Other platforms and explicitly configured resolvers are
  unchanged.
- Decoded audio frames still queued when receive is disabled (for example on
  hold) are discarded instead of played after resume.
<!-- hand-written:compatibility:end -->

Applications upgrading from 0.4.x must also follow the breaking-change
migrations in the historical 0.5.0 changelog.

<!-- generated:changes:start -->
## Changes in this release

### Fixed

- Executing a session state-machine action no longer needs about 1 MiB of
  stack in unoptimized builds. Debug builds could overflow a 2 MiB tokio
  worker or test thread on a TLS call path; each action now runs in its own
  small stack frame. (#549)
- Closing a call's decoded-audio channel no longer ends RTP reception for that
  call on either media executor. Only the closed channel is retired, and a
  channel registered later receives the frames that follow (#553, reported by
  Nick6489).

  On hold, the first RTP packet after a pause in sending is no longer learned
  as the frame size, so a packet lost right after resume is concealed with one
  frame instead of up to a second of filler. Decoded frames queued before a
  hold are discarded when receive is disabled, so they no longer play after
  resume (#555, reported by Nick6489). (#560)
- `CancelBuilder::send()` is accepted once an outgoing call is `Ringing` or
  `EarlyMedia`, not only in `Initiating`; the CANCEL follows the same
  transition as a hangup from those states. `CancelBuilder::with_sip_reason`
  attaches an exact `Reason` header (for example `Q.850;cause=16`), and
  `with_reason` is documented as rendering `SIP;cause=200`, which on a CANCEL
  means the call was completed elsewhere. Reported by Nick6489. (#561)
- On Windows, `HickoryResolver` built from the system DNS configuration falls
  back to the operating-system resolver when RFC 3263 resolution of a domain
  fails, so names that only the Windows DNS client resolves (hosts file,
  split-DNS rules, suffix search) can be reached. The fallback keeps the URI
  port or scheme default, the URI's transport and the resolver's address
  family. Other platforms and resolvers built from an explicit configuration
  are unchanged. Reported by Nick6489. (#562)
- Shutting down an `Endpoint` or `UnifiedCoordinator` now frees its SIP stack.
  Four reference cycles had kept the dialog and media adapters, the media
  controller, the dialog and transaction managers and the event bus alive after
  shutdown, so each create/shutdown cycle leaked memory sized by the
  transaction manager's retention tables. Three background tasks per
  coordinator also outlived shutdown on a long-lived runtime; they now exit.
  `MediaSessionController::clear_event_hub` is new and releases the
  controller's event hub. Reported by Nick6489. (#563)

### Security

- The `p521` dependency is updated to 0.14.1, which addresses RUSTSEC-2026-0662.
  Applications that build rvoip get the fixed version with no code changes. (#558)
<!-- generated:changes:end -->

<!-- generated:qualification:start -->
## Qualification record

Candidate `251a15210da947254bb8aba629913d45ce3f1e6a` passed `76` gates in the protected `release-patch-smoke` [workflow run](https://github.com/eisenzopf/rvoip/actions/runs/48694838247): workspace crate tests, integration and regression tests, standalone examples, doc tests, direct ICE and TURN relay regressions, and package inventory checks. Benchmarks, load/soak tests, long fuzz campaigns, and external interoperability qualification were intentionally not run. This is reduced patch qualification.

The `0.5.6` version-bump commit must pass the same profile, bound to its exact commit, before protected publication. Reused receipts require matching inputs; the release archives include the accepted-gate ledger and explicit NOT RUN performance report.
<!-- generated:qualification:end -->
