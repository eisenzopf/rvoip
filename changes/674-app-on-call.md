---
section: Added
breaking: false
---
`RvoipApp` can handle a whole call in one place: `.on_call(|call| async move { .. })`.
The handler runs in that call's own task, reads messages with
`call.next_message()`, and the caller is hung up when it returns. If the caller
hangs up first, `call.ended()` resolves and the handler has 5 seconds to finish
before it is cancelled; `.hangup_grace(duration)` changes that. A handler that
returns an error or panics ends its own call, with the new
`CallEndReason::HandlerFailed`.

`on_message` stays, as a shortcut for apps that only answer text. An app sets
one of the two.

Behavior changes for `on_message`:

- It runs in the call's own task. Before, one slow callback delayed every call,
  and a callback that panicked stopped the whole app. Now the caller's next
  message waits for it and no other call does, and a panic ends that call only.
- A message that core had received before a hangup is still handled, though it
  can no longer be answered.
- When the call ends, a callback that is still running is cancelled after the
  grace period.

If the caller leaves while the assigned employee is being rung, the employee is
hung up and `escalate_to_voice` fails with `AppError::CallEnded`. Before, the
escalation command held up the app until the ringing stopped.
