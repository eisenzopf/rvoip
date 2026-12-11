# rvoip 0.5.7 Release Notes

<!-- hand-written:summary:start -->
0.5.7 is a small patch release. An application can now read the current
state of an unanswered incoming call, and a REGISTER that cannot be sent
reports why, for example a registrar host that does not resolve. It also
takes semver-compatible dependency updates. The API is unchanged apart from
additions.

The workspace publishes all 49 public crates together; the Rust requirement is 1.95.
<!-- hand-written:summary:end -->

## Highlights

<!-- hand-written:highlights:start -->
- **Incoming call state.** `EndpointIncomingCall::state()` tells whether the
  caller of an unanswered call is still ringing or has cancelled, reading the
  exact session that delivered the offer.
- **REGISTER failure reasons.** `SessionError::register_dispatch_reason()`
  returns a typed `RegisterDispatchReason`, such as `DestinationUnresolved`,
  while the error text stays redacted.
- **Example.** The `sip_client` example can offer wideband G.711 with
  `--codecs` and runs its audio at the negotiated rate.
- **Dependencies.** Semver-compatible updates, including hyper, http,
  aws-lc-rs and redis.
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

**NOT RUN for 0.5.7.** The shorter path intentionally omits benchmarks, load,
long-running soak/fuzz campaigns, and extended external interoperability jobs.
The 0.5.0 benchmark reports remain historical evidence for their recorded
commits and environments; they are not a new performance measurement of 0.5.7.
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
Every change is additive; existing code compiles and runs unchanged. One
default behaviour changes:

- A REGISTER that cannot be dispatched now returns `SessionError::DialogError`
  carrying its dispatch reason, instead of `SessionError::InternalError`. Code
  that matched `InternalError` for registration failures should read
  `register_dispatch_reason()` instead.
<!-- hand-written:compatibility:end -->

Applications upgrading from 0.4.x must also follow the breaking-change
migrations in the historical 0.5.0 changelog.

<!-- generated:changes:start -->
## Changes in this release

### Added

- `EndpointIncomingCall::state()` and `IncomingCall::state()` return the current
  `CallState` of the session that delivered an unanswered offer. Use it to tell
  whether the caller is still ringing or has cancelled. The state is read
  through that exact session. Once the session is retired, the methods return
  `None`, even if a later call reuses its Call-ID. Reported by Nick6489. (#572)

### Fixed

- A REGISTER that cannot be dispatched now reports why.
  `SessionError::register_dispatch_reason()` returns a `RegisterDispatchReason`:
  `DestinationUnresolved`, `RequestBuildFailed`, `TransactionCreateFailed`,
  `SendFailed`, `Timeout` or `Other`. For example, a registrar host that does not
  resolve gives `DestinationUnresolved`. The registration API returns the error
  as it is, no longer wrapped in `InternalError`. The error text stays redacted.
  sip-dialog adds `UnifiedDialogApi::send_register_classified`, which returns the
  matching typed `RegisterDispatchKind`. Reported by Nick6489. (#572)
<!-- generated:changes:end -->

<!-- generated:qualification:start -->
## Qualification record

Candidate `def2c8b14ef1efd969fb98e45ae4665497406e9a` passed `76` gates in the protected `release-patch-smoke` [workflow run](https://github.com/eisenzopf/rvoip/actions/runs/48757799051): workspace crate tests, integration and regression tests, standalone examples, doc tests, direct ICE and TURN relay regressions, and package inventory checks. Benchmarks, load/soak tests, long fuzz campaigns, and external interoperability qualification were intentionally not run. This is reduced patch qualification.

The `0.5.7` version-bump commit must pass the same profile, bound to its exact commit, before protected publication. Reused receipts require matching inputs; the release archives include the accepted-gate ledger and explicit NOT RUN performance report.
<!-- generated:qualification:end -->
