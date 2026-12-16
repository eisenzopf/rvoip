---
section: Breaking changes
breaking: true
---
`rvoip::app` handles many callers at once. Each caller now gets its own `Call`,
with its own Conversation, Session and cleanup. Before, all callers shared one
Session: once the first caller hung up nobody else could be connected, two
callers could get each other's replies, and a conversation stopped seeing new
messages after its first 50.

To migrate:

- `on_message` receives a `Call` instead of a `ConversationContext`. Replace
  `ctx.reply(from, text)` with `call.send_text(text)`; `from` was ignored.
  `escalate_to_voice()` and `assigned_employee()` are on `Call` too, and
  `conversation_id()` now returns a reference.
- Replace `app.escalate_assigned_voice()` with `call.escalate_to_voice()` on the
  call you mean. Find it with `app.calls()` or `app.call(&id)`.
- Sending to a call that is over returns the new `AppError::CallEnded` instead of
  silently succeeding. `AppError` is now `#[non_exhaustive]`, so a `match` on it
  needs a wildcard arm.
- Read the dialed number and captured headers from `call.caller()`. The app takes
  them when it admits the call, so `Orchestrator::take_inbound_context` no longer
  returns them, except in authoritative mode.
- An app accepts at most 1,000 calls at a time. Set `.max_calls(n)` to change it.
  Further SIP callers get `503 Service Unavailable`.
- Outside authoritative mode the app now turns on core's bounded lifecycles. If
  you open Conversations of your own through `app.orchestrator()`, close them and
  call `release_closed_conversation`, or they count against a fixed budget.
  `recover_conversations` is not available in this mode. A call's history is
  deleted when the call ends, and core no longer records a vCon for it, so
  `VconReady` is not emitted.

Authoritative mode admits calls as before, and no longer opens a Conversation
that it never used.
