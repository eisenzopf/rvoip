---
section: Added
breaking: false
---
An AI agent attached with `attach_ai` can say goodbye and hang up. A
`DialogSession` returns `DialogAction::HangUp { say }`, from any of its calls,
including `on_tool_results`:

- `say` is spoken to the end. The caller cannot cut it off: speech and
  keypresses that come meanwhile are dropped, and the session gets no more
  turns. `say: None` hangs up at once.
- The agent's own call is then hung up, as by `end_connection`. Other calls in
  the Session stay up, and the Session ends as usual when its last call does.
- The goodbye may take as long as the attachment's dialog timeout. If that runs
  out, or speech synthesis fails, the call is hung up anyway and the attachment
  ends as `TimedOut` or `Failed(Provider)`.
- If the caller hangs up first, or the application detaches the agent while it
  speaks, nothing more is hung up.

`DialogAction::End` is unchanged: it takes the agent off the call and leaves the
call up.
