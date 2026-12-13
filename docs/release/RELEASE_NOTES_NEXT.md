# rvoip 0.5.9 Release Notes

<!-- hand-written:summary:start -->
rvoip 0.5.9 is a one-fix patch for `rvoip-amazon-a2a`: an adapter no longer refuses calls when more of them set up at once than its per-connection queue size, while connection slots are still free. Upgrade if you run the Amazon Connect A2A adapter under bursts of calls; nothing else changes.

The workspace publishes all 49 public crates together; the Rust requirement is 1.95.
<!-- hand-written:summary:end -->

## Highlights

<!-- hand-written:highlights:start -->
- `rvoip-amazon-a2a` sizes its shared lifecycle event queue for the connection limit (four events per `max_connections` slot, and never below `queue_capacity`), so a burst of simultaneous call setups no longer fails with `A2aError::Capacity` while slots are free.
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

**NOT RUN for 0.5.9.** The shorter path intentionally omits benchmarks, load,
long-running soak/fuzz campaigns, and extended external interoperability jobs.
The 0.5.0 benchmark reports remain historical evidence for their recorded
commits and environments; they are not a new performance measurement of 0.5.9.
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
0.5.9 is compatible with 0.5.8: no public API changes and no default behaviour changes. `AmazonA2aConfig` fields and their validation are unchanged; only the internal event queue bound grows with `max_connections`.
<!-- hand-written:compatibility:end -->

Applications upgrading from 0.4.x must also follow the breaking-change
migrations in the historical 0.5.0 changelog.

<!-- generated:changes:start -->
## Changes in this release

### Fixed

- `rvoip-amazon-a2a` no longer refuses calls when many set up at once. All
  connections on an adapter share one lifecycle event queue, which was sized by
  the per-connection `queue_capacity` (64 by default), so a burst of more
  simultaneous setups than that failed with `A2aError::Capacity` while slots
  were free. The queue now holds four events per `max_connections` slot. (#580)
<!-- generated:changes:end -->

<!-- generated:qualification:start -->
## Qualification record

Candidate `e65d5cacec632525fa1f7d3b5334335f6c9d72d0` passed `76` gates in the protected `release-patch-smoke` [workflow run](https://github.com/eisenzopf/rvoip/actions/runs/49050794401): workspace crate tests, integration and regression tests, standalone examples, doc tests, direct ICE and TURN relay regressions, and package inventory checks. Benchmarks, load/soak tests, long fuzz campaigns, and external interoperability qualification were intentionally not run. This is reduced patch qualification.

The `0.5.9` version-bump commit must pass the same profile, bound to its exact commit, before protected publication. Reused receipts require matching inputs; the release archives include the accepted-gate ledger and explicit NOT RUN performance report.
<!-- generated:qualification:end -->
