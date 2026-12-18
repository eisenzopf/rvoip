---
section: Breaking changes
breaking: true
---
AI dialog sessions learn what the caller did not hear, and can follow speech
before it is final:

- `DialogSession::reply_interrupted` receives the text of a reply the caller cut
  off and how many milliseconds of its audio were sent: 0 when the caller cut it
  off before any of it was sent. It is called once, and not for a reply that
  finished.
- `AiAttachOptions::with_partial_results(true)` asks the ASR provider for partial
  results and passes them to `DialogSession::on_partial`. It is off by default.
  A slow handler sees the latest partial result next, not a backlog.
- `AiAttachOptions::with_agent_version` sets a version that `Event::AiAttached`
  reports, together with the Participant the agent joined as.

To migrate:

- An attachment the application detaches now ends as
  `AiTerminalOutcome::Cancelled` (`"cancelled"` in the cross-crate event) instead
  of `Ended`. Code that treats every outcome except `Ended` as a failure must
  accept `Cancelled`. A hangup or a drain still reports `Ended`.
- `Event::AiAttached` gained fields and is `#[non_exhaustive]`: add `..` when
  matching it. `RvoipCoreCrossCrateEvent::AiAttached` gained the same
  `participant_id` and `agent_version` fields; add them where you build one, and
  `..` where you match one.
