# rvoip-harness

> ⚠️ **Experimental surface** (unified `0.4.x` release) — API-unstable; expect breaking changes before `1.0`.

Pluggable provider trait surfaces for ASR, TTS, dialog (`DialogProvider` and
`DialogSession`), and `RecordingSink`, plus a first-party in-process AI
connection adapter.

## Agents attached to a call

`Orchestrator::attach_ai` runs an agent on a live Connection. Register an ASR, a
TTS and a dialog provider, then attach by name:

```rust,ignore
orchestrator.register_dialog_provider("support", Arc::new(SupportAgent));
orchestrator
    .attach_ai(
        connection_id,
        AiAttachOptions::new("support").with_metadata("customer", customer_id),
    )
    .await?;
```

The provider opens one `DialogSession` for each call, so history and collected
digits are plain fields:

```rust
use async_trait::async_trait;
use rvoip_core_traits::error::Result;
use rvoip_harness::{
    AiTerminalOutcome, AsrResult, DialogAction, DialogContext, DialogProvider, DialogSession,
};

struct SupportAgent;

struct SupportSession {
    history: Vec<String>,
}

#[async_trait]
impl DialogProvider for SupportAgent {
    async fn open(&self, _context: DialogContext) -> Result<Box<dyn DialogSession>> {
        Ok(Box::new(SupportSession { history: Vec::new() }))
    }
}

#[async_trait]
impl DialogSession for SupportSession {
    // Optional: speak first.
    async fn start(&mut self) -> Result<DialogAction> {
        Ok(DialogAction::Say { text: "How can I help?".into(), voice: None })
    }

    async fn turn(&mut self, transcript: &AsrResult) -> Result<DialogAction> {
        self.history.push(transcript.text.clone());
        Ok(DialogAction::Say {
            text: format!("That was request number {}.", self.history.len()),
            voice: None,
        })
    }

    // Optional: runs once, however the attachment ends.
    async fn close(&mut self, _outcome: AiTerminalOutcome) {}
}
```

Calls to one session never overlap. Each may take 30 seconds, or what
`AiAttachOptions::with_dialog_timeout` sets; a longer one ends the attachment as
`AiTerminalOutcome::TimedOut`. An agent that keeps no state can be a closure:
see `dialog_fn`.

When the caller cuts off a reply, by speaking or pressing a key,
`reply_interrupted` gives the session the reply's text and how many milliseconds
of it were sent, so that its history need not claim the whole reply was heard.
A reply cut off before any of it was sent is reported with 0 milliseconds. The
time is close to what the caller heard, not a measurement of it.

`AiAttachOptions::with_partial_results(true)` asks the ASR provider for partial
results, which let the caller interrupt sooner and reach the session through
`on_partial`. It is off by default because it can add provider cost. While
`on_partial` runs, only the latest partial result is kept; final results are
never dropped for it.

An agent that needs data returns `DialogAction::CallTools`, with something to say
meanwhile if you like. rvoip runs the calls at the same time on the
`ToolExecutor` given to `AiAttachOptions::with_tools`, then passes every result
to `on_tool_results`:

```rust
use async_trait::async_trait;
use rvoip_core_traits::error::Result;
use rvoip_harness::{
    AsrResult, DialogAction, DialogSession, Speech, ToolCall, ToolContext, ToolExecutor,
    ToolOutcome, ToolResult,
};

struct Orders;

#[async_trait]
impl ToolExecutor for Orders {
    async fn call(&self, _context: &ToolContext, call: &ToolCall) -> ToolOutcome {
        match call.name.as_str() {
            "order_status" => ToolOutcome::Completed("shipped".into()),
            _ => ToolOutcome::failed("unknown tool"),
        }
    }
}

struct OrderAgent;

#[async_trait]
impl DialogSession for OrderAgent {
    async fn turn(&mut self, transcript: &AsrResult) -> Result<DialogAction> {
        let arguments = serde_json::json!({ "question": transcript.text });
        Ok(DialogAction::CallTools {
            calls: vec![ToolCall::new("call_1", "order_status", arguments)],
            say: Some(Speech::new("One moment while I check.")),
        })
    }

    async fn on_tool_results(&mut self, results: Vec<ToolResult>) -> Result<DialogAction> {
        let text = match &results[0].outcome {
            ToolOutcome::Completed(status) => format!("Your order is {status}."),
            _ => "I could not look that up.".into(),
        };
        Ok(DialogAction::Say { text, voice: None })
    }
}
```

Each call has 10 seconds, or what `with_tool_timeout` sets, and gets exactly one
result. Tools keep running when the caller speaks, unless the call has
`cancel_on_speech(true)`; they stop when the attachment ends. rvoip never retries
one, and a call that timed out may still have taken effect. One action can have
16 calls, one turn 8 rounds, and arguments and results 64 KiB each. The model
chooses a tool's name and arguments, so validate them.

Detaching the agent ends it as `AiTerminalOutcome::Cancelled`. A hangup or a
drain ends it as `Ended`.

[Example 11](../../../examples/11-ai-harness-demo) is such an agent on a live
call, with a scripted caller. If you have a `DialogManager` from 0.5, see
[Migrating to 0.6](../../../docs/MIGRATING_0.6.md).

## In-process AI connections

`InProcessAiAdapter` turns an AI runtime into an ordinary outbound
`Transport::InProcessAi` connection. Its audio boundary is bounded PCM16,
16 kHz, mono. rvoip-core's MediaGraph performs the transport conversion, so
the same AI implementation composes with SIP PCMU/PCMA, WebRTC Opus, and any
future transport that exposes a normal rvoip media stream.

Implement `InProcessAiSessionFactory` to allocate per-call state and
`InProcessAiSession` to consume caller frames, emit agent frames, and service
the supplied `InProcessAiSessionLifecycle` receiver. Session work starts only
after the orchestrator commits the outbound connection; a prepared route
remains dormant and can be cancelled without provider-visible media work.
`InProcessAiAdapter::echo` is a deterministic smoke-test factory.

`ConnectionAdapter::hold` and `resume` fence both media directions and require
a bounded provider acknowledgement. A session must select lifecycle requests
alongside every ASR, model, tool, TTS, and playback future. It acknowledges
`Paused` only after the competing future has been cancelled or drained and its
uncommitted turn state is safe to retry. It acknowledges `Running` when that
retained state can continue. A failed hold restores both provider and media to
running; if that rollback cannot be acknowledged, the adapter ends the route
instead of leaving a live silent session. Holding never recreates the provider,
so committed dialogue state remains attached to the stable AI connection.
`InProcessAiMedia::subscribe_lifecycle` remains an observation-only media-gate
signal; it does not satisfy the provider acknowledgement contract. `end` is
idempotent for a bounded history of completed connection IDs.

`ConnectionAdapter::mute` and `unmute` fence one direction without pausing
the provider. Directions are scoped to the Connection, as with the Vapi
adapter. `Receive` mutes the AI's output. `InProcessAiMedia::send` discards
frames and returns `Ok`, and the AI keeps hearing the caller, so it stays
"listening only". `Send` mutes caller audio toward the AI: queued input is
flushed and nothing is replayed after unmute. `Both` mutes both. The flags
change under the same transition fence that hold and resume use, so no frame
in a muted direction crosses after `mute` returns. Agent frames handed over
before the call may already be queued in the media graph. Mute is idempotent
and independent of hold. A muted direction stays muted across hold and resume.
`InProcessAiMedia::is_output_muted` and `is_input_muted` let a provider skip
work nobody will hear.

Caller DTMF is opt-in. A `DialogProvider` used with `Orchestrator::attach_ai`
overrides `supports_input`, and its sessions receive each keypress once through
`on_input`, in order and never during a `turn`. A keypress cuts off a reply that
is being prepared or played. An `InProcessAiSession` overrides its own
`supports_input` and reads keypresses from `InProcessAiMedia::take_input`; core
sends it the digits a bridged caller presses through `send_dtmf`. Digits pressed
while the connection is held or its input is muted are discarded. Digits may be
a PIN or card number: `Debug` redacts them, and so should your logs.

An in-process agent calls tools through `InProcessAiMedia::tools`. Register an
executor by name, and name it in the call's `AiProviderReferences::tools`:

```rust,no_run
use std::sync::Arc;

use rvoip_core::Orchestrator;
use rvoip_harness::{
    AiOriginateContext, AiProviderReferences, InProcessAiAdapter, ToolExecutor,
};

fn add_tools(
    orchestrator: &Arc<Orchestrator>,
    adapter: &InProcessAiAdapter,
    orders: Arc<dyn ToolExecutor>,
) -> AiOriginateContext {
    adapter
        .register_tools(orchestrator, "orders", orders, None)
        .expect("valid name");
    // For `OriginateRequest::with_context`.
    AiOriginateContext {
        providers: AiProviderReferences {
            tools: Some("orders".into()),
            ..AiProviderReferences::default()
        },
        ..AiOriginateContext::default()
    }
}
```

The calls have the time limit, sizes, results and events described above for
attached agents. What differs:

- **Names.** Registering a name again replaces it for calls originated later; a
  call in progress keeps what it has. If a call names tools that are not
  registered, it is still originated, with a warning when the adapter has other
  tools, and every tool call fails as `ToolFailure::NoExecutor`.
- **Turns.** Open one with `media.tools().turn()` for each caller input, and
  start calls on it. A turn has 8 rounds; after that its calls fail as
  `TooManyRounds` and the session goes on. At most 16 calls of one session run
  at a time, over all its turns; further ones fail as `TooManyCalls`.
- **Hold.** Tools keep running through a hold, and their time limit goes on.
  Select `RunningTools::results` next to the lifecycle receiver: dropping that
  wait loses nothing, so acknowledge `Paused` at once, keep the `RunningTools`,
  and read the results after `Running`. `InProcessAiMedia::tools` has an example.
- **Speech.** rvoip does not hear the caller for you. When your agent does, call
  `RunningTools::cancel_on_speech`, which cancels only the calls that opted in.
- **End.** Dropping the `RunningTools` cancels its calls, and so does the end of
  the agent's session, however it ends. A `RunningTools` kept past the end returns
  the cancelled results. `Orchestrator::end_session` ends the agent with the
  rest of the call, so a tool may use it to hang up;
  `end_session_keep_connections` leaves the agent and its tools running.

`resource_snapshot` exposes only aggregate live route, active/held session,
session-task, and media-task counts for leak checks.
Each media queue uses bounded backpressure: a full queue suspends its producer
and never silently drops or overwrites audio. `begin_drain` closes admission
atomically with route publication, and `drain` ends dormant and active sessions
within a caller-supplied budget.

```rust,no_run
use std::sync::Arc;

use rvoip_harness::{
    InProcessAiAdapter, InProcessAiConfig, InProcessAiSessionFactory,
};

fn adapter(factory: Arc<dyn InProcessAiSessionFactory>) {
    let adapter = InProcessAiAdapter::new(InProcessAiConfig::default(), factory)
        .expect("valid bounded AI adapter configuration");
    // Register `adapter` with rvoip-core before opening ingress.
    drop(adapter);
}
```

Transport handoff remains an rvoip-core topology operation. The harness does
not implement SIP REFER, WebRTC signaling, routing policy, or account policy.
Callers use the generation-fenced `Orchestrator::replace_bridge_destination`
primitive to replace an AI connection with a prepared SIP/WebRTC connection,
or the reverse, while the candidate media route stays silent until promotion;
`replace_bridge_destination_transport_fenced` is the variant that succeeds
only when both the existing and candidate transports expose generation-aware
delivery queues.
Reusable provider state is keyed by `AiSessionId`, independently of the AI
adapter's `ConnectionId`. `AiOriginateContext` carries bounded provider
references and a resume policy. `rebind_session` sends a typed,
generation-qualified `AiMediaBinding` to the provider and publishes the new
binding only after the provider acknowledges it; stale, skipped, wrong-session,
and post-terminal requests fail closed. Core topology still owns the actual
media route: hold the AI connection, change the bridge, rebind the provider to
the authoritative peer generation, then resume it. The replacement primitive
retires its old destination, so use explicit unbridge/rebridge when the old AI
session must survive detachment.

The `test-reference` feature exposes deterministic `ReferenceAsrProvider`,
`ReferenceTtsProvider`, and `ReferenceDialogProvider` implementations (with
`ReferenceProviderControl`, `ReferenceProviderSnapshot`, and `ReferenceStage`)
for examples and external tests; the module is excluded from normal builds.

Part of the [**rvoip**](https://github.com/eisenzopf/rvoip) workspace (the "rvoip 3"
unified real-time-communications stack). Published so the
[`rvoip`](https://crates.io/crates/rvoip) facade can expose it behind the `voip-3`
feature — see the [workspace README](https://github.com/eisenzopf/rvoip) and
`docs/INTERFACE_DESIGN.md` for how it fits into the architecture.

## License

Licensed under the MIT License — see [LICENSE](https://github.com/eisenzopf/rvoip/blob/main/LICENSE).
