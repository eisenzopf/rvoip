---
section: Breaking changes
breaking: true
---
Ending a Session now hangs up its calls. `Orchestrator::end_session`, and
`close_conversation` with `force = true`, end every Connection of the Session
at once (a SIP call gets its BYE or CANCEL) before the Session is finalized.
Each call may take up to the new `Config::session_end_timeout`, 5 seconds by
default; one that does not answer is reported as timed out and the Session ends
anyway. `end_session` returns a `SessionShutdownReport` with each call's
outcome instead of `()`.

To migrate:

- To keep calls up after their Session ends, for example to move them to
  another Session, call the new `end_session_keep_connections`.
- Loops that call `end_connection` for each call before `end_session` can go.
  They still work: a call that was already ended is neither asked nor waited
  for again.
- Code that matches the result as `Ok(())` needs `Ok(_)`.
- Code that builds a `Session` value needs the new field `hung_up`. It lists
  the calls that ending the Session hung up, so an application can tell them
  from calls the far end ended.

`end_session_bounded` keeps its signature and sets the time limit per call.
When two callers end the same Session, the second now waits for the first, for
at most its own limit, instead of finalizing the Session while calls are still
being hung up, and the first caller's reason is kept. If the caller stops
waiting, the calls are still hung up. A call in another Session that was bridged
to one of these stays up.

A UCTP peer's `conversation.close` hangs up the conversation's calls too. It no
longer holds up that peer's other events while it does.

In `RvoipApp`, a call whose Session is ended directly ends with
`CallEndReason::SessionEnded`, as before, although its caller is now hung up.
