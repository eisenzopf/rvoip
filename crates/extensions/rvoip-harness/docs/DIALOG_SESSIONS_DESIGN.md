# AI dialog sessions and tool calls (0.6)

Status: accepted on 2026-12-16 for 0.6. All delivery steps are
implemented on `main`; no release contains them yet.
Roadmap items: stateful dialog sessions (was #81), with parts of AI terminal
lifecycle (#82), AI participant provenance (#98) and AI input events (#101).

## Summary

An AI agent attached with `attach_ai` should get one session object per call. The
session keeps its own state, can greet the caller, can ask for a tool and
continue when the result arrives, and is closed when the call ends.

`DialogManager` is replaced by `DialogProvider`, which opens a `DialogSession`
for each attachment. Speech recognition and synthesis traits do not change.

## What happens today

`DialogManager` (`rvoip-core-traits/src/harness.rs`) is one shared object for
every call:

- `turn(&self, transcript)` receives a transcript with a stream ID and an
  optional speaker, but no Connection or Session. Keeping a history per call
  means building a map by stream ID.
- Nothing tells the manager that a call started or ended, so that map cannot be
  cleaned up reliably, and the agent cannot speak first.
- A manager can call a tool inside `turn`, but the caller hears silence until it
  returns, and rvoip can neither time it out nor report it.
- When the caller interrupts, the manager is not told. Its history still says
  the whole reply was heard.
- `attach_ai` always opens speech recognition without partial results, so a
  provider that respects the setting can interrupt only on a final result.
- Options are passed as a `HashMap<String, String>` of provider names.

In-process agents (`InProcessAiSession`) already have one object per call. They
have no shared way to run tools.

## Relation to the Voice AI Harness v2 plan

[`docs/VOICE_AI_HARNESS_IMPLEMENTATION_PLAN.md`](../../../../docs/VOICE_AI_HARNESS_IMPLEMENTATION_PLAN.md)
describes a full replacement: streaming models, speech-native models, turn
detection and new provider contracts. It removes `attach_ai` and all of today's
provider traits together.

That is much larger than the 0.6 item, and it is not scheduled. Several gaps it
lists have since been closed: paced playback, described audio formats, keypad
input and interruption by speech.

This design is the smaller step. It takes v2's rules for tool calls: each call
has one ID and one final result, and late results are discarded. It leaves
streaming out. If v2 is built later, agents written for this design will need
another migration unless v2 accepts a `DialogSession` as one of its models.
Doing so would relax v2's "no compatibility adapter" decision.

## Design

### 1. One session per attachment

```rust
#[async_trait]
pub trait DialogProvider: Send + Sync {
    async fn open(&self, context: DialogContext) -> Result<Box<dyn DialogSession>>;

    fn supports_input(&self, kind: DialogInputKind) -> bool { false }
}

#[async_trait]
pub trait DialogSession: Send {
    /// Called once, before any caller input. Return `Say` to greet.
    async fn start(&mut self) -> Result<DialogAction> { Ok(DialogAction::Listen) }

    /// One final caller utterance.
    async fn turn(&mut self, transcript: &AsrResult) -> Result<DialogAction>;

    /// One keypress or other non-speech input.
    async fn on_input(&mut self, input: &DialogInput) -> Result<DialogAction> {
        Ok(DialogAction::Listen)
    }

    /// Every result for the last `CallTools`.
    async fn on_tool_results(&mut self, results: Vec<ToolResult>) -> Result<DialogAction> {
        Ok(DialogAction::Listen)
    }

    /// What the caller has said so far. Only with partial results turned on.
    async fn on_partial(&mut self, partial: &AsrResult) {}

    /// The caller cut off a reply that had started playing.
    fn reply_interrupted(&mut self, reply: InterruptedReply) {}

    async fn close(&mut self, outcome: AiTerminalOutcome) {}
}
```

`DialogContext` is `#[non_exhaustive]` and carries the attachment, Connection,
Session, Conversation and caller participant IDs, plus application metadata.

Calls never overlap, so `&mut self` is safe and a session needs no locks. New
methods can be added later with defaults, without a breaking release.

`close` runs once for every session that opened, within the existing provider
teardown limit. If teardown interrupts a call in progress, that future is
dropped first; sessions must tolerate this.

`open` and each later call to the session may take 30 seconds, configurable with
`AiAttachOptions::with_dialog_timeout`. A slow `open` fails the attach. A slow
`start`, `turn` or `on_input` ends the attachment as `TimedOut`. The time the
caller takes to answer, and the playing of a reply, do not count. A session that
panics ends the attachment as `Failed(Provider)`.

`start` runs once the attachment has been announced, so an attach that fails
never speaks. If something fails between `open` and the announcement, or the
application drops the attach, the session is closed in the background, with the
same limit; a drain waits for it.

A simple agent does not need a type. `dialog_fn` wraps an async closure that
takes a transcript and returns an action:
`dialog_fn(|transcript| async move { Ok(DialogAction::Listen) })`.

### 2. Asking for tools

`DialogAction` becomes `#[non_exhaustive]` and gains one variant:

```rust
CallTools {
    calls: Vec<ToolCall>,        // id, name, JSON arguments
    say: Option<Speech>,         // "One moment while I check."
}
```

rvoip runs the calls and passes all the results to `on_tool_results`. That can
return `Say`, `Listen`, `End`, `HangUp` or more tools. `say` plays while the
tools run.

`HangUp { say }` ends the call the agent is on. `say` plays to the end first,
however the caller interrupts, within the dialog timeout; then the agent's own
Connection is ended and the attachment ends. `End` only takes the agent off the
call.
The results are delivered once every call has ended and `say` has finished or
was cut off, so calls to the session never overlap.

The application supplies the tools:

```rust
#[async_trait]
pub trait ToolExecutor: Send + Sync {
    async fn call(&self, context: &ToolContext, call: &ToolCall) -> ToolOutcome;
}
```

Rules:

- Calls in one action run concurrently. Each has a time limit, 10 seconds by
  default; `with_tool_timeout` sets another for the attachment.
- Each call gets exactly one result: `Completed`, `Failed`, `TimedOut` or
  `Cancelled`.
- A call that times out or is cancelled is dropped at an await point. A tool
  that blocks its thread returns later all the same; that result is counted in
  `rvoip_ai_tool_late_results_total` and discarded.
- A tool that panics gives a `Failed` result. `Failed` carries a fixed category
  and a message for the agent.
- rvoip never retries a tool. A timed-out call may still have taken effect, and
  the session is told so by the `TimedOut` outcome.
- Asking for tools with no executor attached gives each call a `Failed` result;
  it does not end the agent.
- Limits: 16 calls per action, 8 rounds per turn, and 64 KiB each for a call's
  arguments and result. Past a limit, the call fails with a fixed reason. A turn
  here starts with any caller input, or with `start`. A session that asks for
  tools again after a round was refused ends its attachment as
  `Failed(Provider)`, because it would go on forever.

### 3. The caller speaks while tools run

By default the tools keep running. A booking must not be abandoned because the
caller said "okay". The spoken filler stops, the results are delivered, and then
the held speech is delivered as the next `turn`.

`ToolCall::cancel_on_speech(true)` opts a call into being cancelled, for lookups
whose answer is no longer wanted. A keypress stops the spoken filler, as it does
a reply, but cancels no tool.

The rule for a reply also applies: if the caller spoke while it was being
prepared, it is not played.

### 4. Interrupted replies

`reply_interrupted` gives the session the reply's text and how many
milliseconds were played, counted from the paced frames. The session can then
correct its history. rvoip does not guess which words were heard.

It is called once, after the reply stops and before the speech or keypress that
cut it off is delivered. A reply the caller cut off before its first frame was
sent, while it was being decided or synthesized, is reported with 0 ms. It is
not called for a reply that finished, that failed, that stopped because the
attachment ended, or for a `HangUp` goodbye.

The time counts 20 ms frames handed to the Connection's audio stream. That is
close to what the caller heard, not proof of it: frames on their way count, as
does silence that fills up the last frame. A reply counts as finished once its
TTS provider signals the end, so one whose audio was all sent can still be
reported if that signal is late.

### 5. Partial results

With `with_partial_results(true)`, the ASR provider is asked for partial
results. They interrupt a reply, and each one with text goes to `on_partial`,
which can prepare for the turn but returns no action. A failed or stuck handler
is treated like one in `turn`.

rvoip keeps no queue of them. While `on_partial` runs, newer partial results
replace each other, and the utterance's final result replaces them all; reading
then stops until that final result has been handled. So a slow handler sees the
latest words next, and final results are never lost or reordered.

With partial results off, a provider that sends them anyway still interrupts a
reply with them, as in 0.5, but none reaches the session.

### 6. Attaching

```rust
orchestrator.attach_ai(connection_id, AiAttachOptions::new("support-agent")
    .with_agent_version("2026-12")
    .with_tools(tools)
    .with_partial_results(true))
    .await?;
```

`AiAttachOptions` is `#[non_exhaustive]` and replaces the provider-name argument
and string map, also in the `AttachAi` command. `new` names the agent and its
three providers at once; `with_asr`, `with_tts` and `with_dialog` name one
separately. `with_metadata` fills `DialogContext::metadata`. Options arrive with
the step that gives them an effect: the agent version and partial results with
step 2, tools with step 3. `register_dialog_manager`
becomes `register_dialog_provider`.

The session is opened before the attachment is announced. If `open` fails,
`attach_ai` returns the error and nothing is left behind.

### 7. Events

- `AiAttached` gains the AI's participant ID and agent version, and becomes
  `#[non_exhaustive]`. The participant ID is `None` when the Connection is not
  in a Session. The cross-crate event carries both fields too.
- `AiToolIntent` is emitted for each tool call. A new `AiToolCompleted` reports
  the outcome category and duration, once for each call, also when the
  attachment ends first. Both carry the call's ID when it is a plain identifier.
  Names and arguments are left out unless the application turns content on with
  `set_ai_activity_content`; results are never in an event. Like the other AI
  activity events, they name the agent's Participant, so none are sent for a
  Connection without a Session.
- `AiTerminalOutcome` gains `Cancelled`, for an attachment the application
  detached. A caller hangup still reports `Ended`, as does a drain. A `turn` that exceeds its
  time limit reports `TimedOut`. The type moves from `rvoip-core` to
  `rvoip-core-traits`, so that `DialogSession::close` can take it, and stays
  re-exported from core.

Arguments and results are never logged and never appear in `Debug`.

### 8. In-process agents

`InProcessAiSession` keeps its shape. `InProcessAiMedia` gains a tool handle
that runs the same `ToolExecutor` with the same limits, results and events, so
both kinds of agent behave alike. One runner in rvoip-core serves both.

- **Choosing tools.** The application registers executors by name with
  `InProcessAiAdapter::register_tools`, and a call picks one with
  `AiProviderReferences::tools`. Registering a name again replaces it for calls
  originated later. An unknown name does not fail the call: if the adapter has
  other tools it logs one warning with the name, and each tool call fails as
  `NoExecutor`. A missing name is silent, its tool calls fail the same way, and
  no tool events are sent for them. The adapter keeps only a weak reference to
  the Orchestrator, which owns it.
- **Turns.** rvoip cannot see where an in-process agent's turn begins, so the
  agent says: `media.tools().turn()`. Each turn has its own 8 rounds. Past them
  calls fail as `TooManyRounds` and the session goes on, where an `attach_ai`
  attachment would end. An agent can open any number of turns, so at most 16
  calls of one session run at a time; further ones fail as `TooManyCalls`.
- **Hold.** Tools keep running through a hold, and so does their time limit.
  Waiting for `RunningTools::results` is cancel safe, so a session acknowledges
  a hold at once and reads the results after it resumes.
- **Speech.** Only the agent hears the caller, so it calls
  `RunningTools::cancel_on_speech`. That cancels only calls that opted in.
- **End.** When the session ends, by a hangup, a drain, its own return or the
  adapter's shutdown, running calls are cancelled, each is reported once, and a
  `RunningTools` the agent kept returns those results. `Orchestrator::end_session`
  ends in-process agents with the rest of the call, also when one of their own
  tools calls it; `end_session_keep_connections` leaves them running.
- **Events** name the agent's own Connection and Participant, and
  `ToolContext::attachment_id` is `None`.

### 9. Room for listen-only and pause

Those modes are not in this design, but they must not need another breaking
release. The session outlives any one turn, the new types are
`#[non_exhaustive]`, and `DialogSession` can gain default methods such as
`paused` and `resumed`.

## Migration from 0.5

| 0.5 | 0.6 |
|---|---|
| `impl DialogManager` with no state | `dialog_fn(..)`, or a small `DialogSession` |
| A map of state by stream ID | Fields on the `DialogSession` |
| `register_dialog_manager` | `register_dialog_provider` |
| `attach_ai(id, name, HashMap)` | `attach_ai(id, AiAttachOptions)` |
| `"asr"`, `"tts"`, `"dialog"` map entries | `with_asr`, `with_tts`, `with_dialog` |
| Harness `ReferenceDialogManager` | `ReferenceDialogProvider` |
| A tool called inside `turn` | Still works; `CallTools` adds filler, limits and events |
| `match action { .. }` | Add a wildcard arm |

`DialogManager` is removed, not deprecated.

## Cost

- **Per audio frame:** nothing new.
- **Per attachment:** one boxed session.
- **Per tool call:** one task, only when a tool is called.
- **No AI attached:** nothing.

## Tests

- Two calls on one provider keep separate histories.
- A greeting plays first, and the caller can interrupt it.
- Tool success, failure, timeout, and several tools in one action.
- A late result after a timeout is counted and discarded.
- Speech during a tool call, with and without `cancel_on_speech`.
- Hangup, detach and drain during each method and during a tool; `close` runs
  once, and no task is left.
- Open failure leaves no attachment, participant or quota slot.
- Limits on calls, rounds, arguments and results.
- No tool content in logs, `Debug`, or events unless turned on.
- An interrupted reply is reported once with the time played; a finished one, or
  one that never started, is not.
- Partial results off: none delivered. On: a slow handler builds no backlog, and
  no final result is lost or reordered.
- An application detach reports `Cancelled`; a hangup reports `Ended`.

## Delivery

1. New traits, `dialog_fn`, per-attachment sessions and `AiAttachOptions`; move
   every in-tree agent, test and example.
2. `reply_interrupted`, partial results, and the event changes.
3. `CallTools`, `ToolExecutor`, limits and tool events.
4. Tools for in-process agents.
5. An example agent with a tool
   ([example 11](../../../../examples/11-ai-harness-demo/)), and the
   [migration guide](../../../../docs/MIGRATING_0.6.md).

## Decisions (accepted 2026-12-16)

| Question | Decision |
|---|---|
| Smaller step, or start the v2 rebuild in 0.6? | The smaller step. v2 is several times larger and would hold up the release. |
| Should a future v2 accept these sessions as a model? | Yes, so agents migrate once. |
| Cancel tools when the caller speaks? | No by default, with an opt-in per tool. |
| Turn on partial results by default? | No. It can add provider cost; make it one option away. |
| Put a time limit on `turn`? | Yes, 30 seconds, configurable. Today a stuck agent leaves the caller in silence for the rest of the call. |
