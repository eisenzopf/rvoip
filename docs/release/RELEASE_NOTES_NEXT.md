# rvoip 0.5.8 Release Notes

<!-- hand-written:summary:start -->
RELEASE-NOTES-TODO: say in two or three sentences what this release adds, changes and fixes, for a user deciding whether to upgrade.

The workspace publishes all 49 public crates together; the Rust requirement is 1.95.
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
RELEASE-NOTES-TODO: say what stays compatible and list every default behaviour that changes, or say that none does.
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
