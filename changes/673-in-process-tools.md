---
section: Added
breaking: false
---
In-process AI agents can call tools, with the same `ToolExecutor`, limits,
results and events as agents attached with `attach_ai`. Register an executor with
`InProcessAiAdapter::register_tools` and name it in a call's
`AiProviderReferences::tools`. The session then starts calls with
`media.tools().turn().start(calls)` and reads `RunningTools::results`:

- Tools keep running while the connection is held. Waiting for results is cancel
  safe, so a session can acknowledge the hold at once and read them afterwards.
- At most 16 calls of one session run at a time, and a turn has 8 rounds.
- `RunningTools::cancel_on_speech` cancels the calls that opted in.
- When the call ends in any way, calls that still run are cancelled and each is
  reported once.

A tool executor that panics before it returns its future now fails that call as
`ToolFailure::Panicked` at once, also for `attach_ai` agents. Before, the call
waited for its time limit.
