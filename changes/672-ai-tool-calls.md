---
section: Breaking changes
breaking: true
---
AI agents attached with `attach_ai` can ask for tools. A `DialogSession` returns
`DialogAction::CallTools`, rvoip runs the calls on the `ToolExecutor` given to
`AiAttachOptions::with_tools`, and every result arrives in
`DialogSession::on_tool_results`:

- The calls of one action run at the same time, each for at most 10 seconds
  (`with_tool_timeout` sets another limit). Each gets exactly one result:
  completed, failed, timed out or cancelled. rvoip never retries.
- The agent can speak while tools run. The caller can interrupt that, and the
  tools keep running unless a call has `cancel_on_speech(true)`.
- One action can have 16 calls, one turn 8 rounds, and arguments and results
  64 KiB each.
- `Event::AiToolIntent` announces each call and the new `Event::AiToolCompleted`
  reports how it ended. They carry tool names and arguments only after
  `set_ai_activity_content(true)`, and never results.

To migrate: `RvoipCoreCrossCrateEvent::AiToolIntent` gained a `call_id` field. Add
it where you build one, and `..` where you match one. Agents that call tools
inside `turn` keep working.
