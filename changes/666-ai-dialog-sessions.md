---
section: Breaking changes
breaking: true
---
AI agents attached with `attach_ai` get one `DialogSession` per call, which keeps
its own state, can greet the caller from `start`, and is closed exactly once,
however the attachment ends. `DialogManager` and `register_dialog_manager` are
removed. To migrate:

- Implement `DialogProvider`, whose `open` returns a `DialogSession`, and move
  `turn` and `on_input` to the session, where they take `&mut self`.
  `supports_input` stays on the provider. State kept in a map by stream or
  Connection becomes fields on the session. An agent without state can be
  `dialog_fn(|transcript| async move { .. })`.
- Replace `register_dialog_manager` with `register_dialog_provider`.
- Replace `attach_ai(id, "name", config)` with
  `attach_ai(id, AiAttachOptions::new("name"))`. The `"asr"`, `"tts"` and
  `"dialog"` map entries become `with_asr`, `with_tts` and `with_dialog`. Other
  values for the agent go in `with_metadata` and arrive in `DialogContext`.
  `Command::AttachAi` carries the same options.
- Add a wildcard arm when matching `DialogAction`, which is now
  `#[non_exhaustive]`.
- With the harness `test-reference` feature, `ReferenceDialogManager` is now
  `ReferenceDialogProvider`.

A dialog call that takes longer than 30 seconds now ends the attachment as
`AiTerminalOutcome::TimedOut`. Set another limit with
`AiAttachOptions::with_dialog_timeout`. `AiTerminalOutcome` and
`AiTerminalFailure` moved to `rvoip-core-traits`; the `rvoip-core` paths still
work.

An agent that panics now ends its attachment as `Failed(Provider)`; before, it was
reported as `Ended`.
