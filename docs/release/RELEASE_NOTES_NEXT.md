# rvoip 0.5.8 Release Notes

<!-- hand-written:summary:start -->
0.5.8 is a patch release. `rvoip-amazon-a2a` now works with live Amazon Connect audio. A supervised Vapi call that fails now reports why, and a rejected outgoing call reports its final SIP status. Ending a Session now also stops the AI providers attached to it.

The workspace publishes all 49 public crates together; the Rust requirement is 1.95.
<!-- hand-written:summary:end -->

## Highlights

<!-- hand-written:highlights:start -->
- `rvoip-amazon-a2a` accepts the audio that live Amazon Connect streams before `CHANNEL_STATE READY`, and the `connectInternalData` parts Connect adds. Before this, live voice sessions closed on the caller's first words. (#578)
- `rvoip-vapi`: a supervised Vapi call that fails ends as `VapiAgentOutcome::AgentFailed` with a fixed failure category, so an application can fall back to another provider or a human. (#574)
- Ending a Session now tears down its AI attachments, so TTS and ASR providers no longer keep running after the call. (#574)
- A rejected outgoing call reports its final SIP status through `SessionError::call_rejection()`. (#575)
- Tenant quota usage reporting for recording and AI: `Orchestrator::tenant_recording_usage`, `tenant_ai_usage` and `tenant_quota_usage`. (#576)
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

**NOT RUN for 0.5.8.** The shorter path intentionally omits benchmarks, load,
long-running soak/fuzz campaigns, and extended external interoperability jobs.
The 0.5.0 benchmark reports remain historical evidence for their recorded
commits and environments; they are not a new performance measurement of 0.5.8.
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
The public API stays source-compatible with 0.5.7 for code that matches enums with a wildcard arm. These defaults change:

- A failing supervised Vapi call ends as `VapiAgentOutcome::AgentFailed` instead of `AgentEnded`. Code that matched `AgentEnded` to catch every Vapi-side end should also match `AgentFailed`. (#574)
- Ending a Session, including through `close_conversation(.., true)`, tears down the AI attachments on its Connections. (#574)
- `Orchestrator::attach_ai` adds the AI to the Session as its own Participant (kind `Ai`, role `Agent`), so a Session's vCon lists it as a separate party. (#576)
- `rvoip-amazon-a2a` drops caller audio that arrives before `CHANNEL_STATE READY` instead of closing the session. (#578)
<!-- hand-written:compatibility:end -->

Applications upgrading from 0.4.x must also follow the breaking-change
migrations in the historical 0.5.0 changelog.

<!-- generated:changes:start -->
## Changes in this release

### Added

- `rvoip-vapi`: a supervised Vapi call that fails now ends as
  `VapiAgentOutcome::AgentFailed(VapiAgentFailure)` instead of `AgentEnded`. A
  failure is a broken provider connection (`ConnectionFailed`) or the Vapi leg
  ending with `EndReason::Failed` (`Failed`) or `EndReason::Timeout` (`Timeout`).
  The reason is a fixed category and carries no provider text, URLs or keys. Use
  it to fall back to another provider or a human. Normal ends are still
  `AgentEnded`. Code that matched `AgentEnded` to catch every Vapi-side end
  should also match `AgentFailed`. (#574)
- A rejected outgoing call now reports its final SIP status through the returned
  error. `SessionError::call_rejection()` returns a `CallRejection` with the
  status code (for example 486) and `standard_reason_phrase()`, the standard
  phrase for that code. It works for errors from `Endpoint::call_and_wait`,
  `SessionHandle::wait_for_answered` and the other call waits, and
  `StreamPeer::wait_for_answered`. The peer's own reason text is not exposed, and
  the error's `Display` and `Debug` text stay redacted. (#575)
- `Orchestrator::tenant_recording_usage` and `Orchestrator::tenant_ai_usage` report
  configured, in-use and available capacity for a tenant's recording and AI
  quotas. `Orchestrator::tenant_quota_usage` reports these together with Session
  usage. (#576)

### Changed

- `Orchestrator::attach_ai` now joins the AI to the Connection's Session as its own
  Participant, with kind `Ai` and role `Agent`. The Participant leaves the Session when
  the attachment is detached or torn down. The Session's vCon therefore lists the
  AI as a separate party. `Orchestrator::ai_attachment_participant` returns the
  Participant id. (#576)

### Fixed

- `rvoip-core`: ending a Session, including through
  `close_conversation(.., true)`, now tears down the AI attachments on its
  Connections. TTS is cancelled and the ASR stream is closed under the
  provider teardown bound, followed by `AiDetached` (and `AiTeardownFailed` on a
  slow or failed close). Before, the AI providers kept running after the Session
  and Conversation had ended. (#574)
- `rvoip-amazon-a2a` accepts the messages live Amazon Connect sends. Connect
  streams caller audio as soon as it has the `INIT_SESSION_RESPONSE`, before
  `CHANNEL_STATE READY`; that audio is now dropped instead of being answered
  with `INVALID_REQUEST` and closing the session. Data parts marked
  `connectInternalData`, which Connect adds to audio messages and may add next
  to an event's data part, are ignored. Anything else before READY is still a
  state error. (#578)
<!-- generated:changes:end -->

<!-- generated:qualification:start -->
## Qualification record

Candidate `cad0eafca5890ffb65d9faa8344fbc1d9774091d` passed `76` gates in the protected `release-patch-smoke` [workflow run](https://github.com/eisenzopf/rvoip/actions/runs/48862230554): workspace crate tests, integration and regression tests, standalone examples, doc tests, direct ICE and TURN relay regressions, and package inventory checks. Benchmarks, load/soak tests, long fuzz campaigns, and external interoperability qualification were intentionally not run. This is reduced patch qualification.

The `0.5.8` version-bump commit must pass the same profile, bound to its exact commit, before protected publication. Reused receipts require matching inputs; the release archives include the accepted-gate ledger and explicit NOT RUN performance report.
<!-- generated:qualification:end -->
