# Migrating from rvoip 0.5 to 0.6.0

0.6.0 is not released yet. This guide follows the changes as they are merged,
and is written for an application on 0.5.11. It shows each breaking change with
before and after code. The [changelog](../CHANGELOG.md) will list every change.

<!--
Each area of rvoip has its own top-level section, so add a new one next to
"AI agents" and to the contents and the checklist.
Rust blocks without `ignore` are compiled as doctests of rvoip-core.
-->

## Contents

- [Update the dependency](#update-the-dependency)
- [SIP errors](#sip-errors)
  - [Rejected calls are `CallRejected`](#rejected-calls-are-callrejected)
  - [Wildcard arms for `SessionError` and `ApiError`](#wildcard-arms-for-sessionerror-and-apierror)
- [AI agents](#ai-agents)
  - [One `DialogSession` per call replaces `DialogManager`](#one-dialogsession-per-call-replaces-dialogmanager)
  - [Agents without state](#agents-without-state)
  - [Attach with `AiAttachOptions`](#attach-with-aiattachoptions)
  - [Wildcard arm for `DialogAction`](#wildcard-arm-for-dialogaction)
  - [A slow or panicking agent](#a-slow-or-panicking-agent)
  - [A detached agent ends as `Cancelled`](#a-detached-agent-ends-as-cancelled)
  - [`AiAttached` fields](#aiattached-fields)
  - [`AiToolIntent` has a `call_id`](#aitoolintent-has-a-call_id)
  - [Tools called inside `turn` keep working](#tools-called-inside-turn-keep-working)
  - [In-process agents](#in-process-agents)
  - [Test reference provider](#test-reference-provider)
  - [Worth adopting](#worth-adopting)
- [Ending a Session](#ending-a-session)
  - [`end_session` hangs up the calls](#end_session-hangs-up-the-calls)
  - [Keeping the calls up](#keeping-the-calls-up)
  - [Who ended the call](#who-ended-the-call)
  - [Two callers, and a caller that stops waiting](#two-callers-and-a-caller-that-stops-waiting)
- [Recordings and vCons](#recordings-and-vcons)
  - [`try_write_now` is required](#try_write_now-is-required)
  - [Building a `RecordingArtifact`](#building-a-recordingartifact)
  - [`RecordingComplete.vcon_ref` names the Session vCon](#recordingcompletevcon_ref-names-the-session-vcon)
- [Calls in `RvoipApp`](#calls-in-rvoipapp)
  - [`on_message` receives a `Call`](#on_message-receives-a-call)
  - [What the app now takes care of](#what-the-app-now-takes-care-of)
  - [Your own adapters](#your-own-adapters)
  - [Readiness probes](#readiness-probes)
  - [Tenants](#tenants)
- [Employees on a call](#employees-on-a-call)
  - [`connect_employee` replaces `escalate_to_voice`](#connect_employee-replaces-escalate_to_voice)
  - [When the employee leaves](#when-the-employee-leaves)
  - [Ringing, busy employees and errors](#ringing-busy-employees-and-errors)
- [Routing and assignment](#routing-and-assignment)
  - [`router` replaces `assignment`](#router-replaces-assignment)
  - [Assignment is optional](#assignment-is-optional)
  - [Your own router](#your-own-router)
  - [Your own employee directory](#your-own-employee-directory)
- [Identifier types](#identifier-types)
- [App events, adopting calls and drains](#app-events-adopting-calls-and-drains)
  - [`AppEvent` is a struct with a `kind`](#appevent-is-a-struct-with-a-kind)
  - [Handing calls to the app in authoritative mode](#handing-calls-to-the-app-in-authoritative-mode)
  - [`calls_remaining` in `DrainOutcome`](#calls_remaining-in-drainoutcome)
  - [Dropping the app stops it](#dropping-the-app-stops-it)
- [New names in 0.6.1](#new-names-in-061)
- [A UCTP listener in the app](#a-uctp-listener-in-the-app)
  - [`UctpConfig::websocket` replaces `UctpConfig::bind`](#uctpconfigwebsocket-replaces-uctpconfigbind)
  - [TLS off loopback](#tls-off-loopback)
  - [Employees over UCTP](#employees-over-uctp)
- [UCTP conversations](#uctp-conversations)
- [Principals from a trusted network](#principals-from-a-trusted-network)
- [Upgrade checklist](#upgrade-checklist)

## Update the dependency

All rvoip crates move together. Change every rvoip requirement at once: mixing
0.5 and 0.6 crates gives two copies of the shared types.

```toml
# Before
rvoip-core = "0.5.11"
rvoip-harness = "0.5.11"

# After
rvoip-core = "0.6.0"
rvoip-harness = "0.6.0"
```

## SIP errors

This section is for applications that use `rvoip-sip` or `rvoip-sip-dialog`
directly.

### Rejected calls are `CallRejected`

A call the far end rejects with a final response from 300 to 699 now comes
back from a call wait as `SessionError::CallRejected { rejection }`, instead of
an `Other` error with redacted text. That covers `Endpoint::call_and_wait`, the
`SessionHandle` waits (`wait_for_answered`, `wait_for_progress`,
`wait_for_negotiated_media`, `wait_for_media_security`) and the `StreamPeer`
waits (`wait_for_answered`, `wait_for_progress`).

```rust,ignore
// Before
if let Some(rejection) = error.call_rejection() { /* rejection.status */ }

// After: either still works
match &error {
    SessionError::CallRejected { rejection, .. } => { /* rejection.status */ }
    _ => {}
}
```

- Its text is the code and its standard phrase, such as
  `call rejected: 486 Busy Here`. The phrase the far end sent is never shown;
  the `CallFailedDetailed` event still reports the full response.
- Other final codes, and a call that ended or was cancelled before the wait
  finished, are still `Other`. `call_rejection()` returns `None` for them.
- If you matched the old `Other` text, match the variant instead.

### Wildcard arms for `SessionError` and `ApiError`

`rvoip_sip::SessionError` and `rvoip_sip_dialog::api::ApiError` are
`#[non_exhaustive]`, so later releases can add outcomes. Add a wildcard arm to
any `match` that lists every variant:

```rust,ignore
match error {
    SessionError::Timeout(_) => { /* .. */ }
    _ => { /* everything else */ }
}
```

## AI agents

This section is for applications that attach an agent with
`Orchestrator::attach_ai`, that implement `DialogManager`, or that read the AI
events. Agents connected through `InProcessAiAdapter` or `rvoip-vapi` need only
the [event changes](#aiattached-fields). ASR and TTS providers do not change.

### One `DialogSession` per call replaces `DialogManager`

`DialogManager` and `register_dialog_manager` are removed. In 0.5 one manager
served every call, so state for a call lived in a map. Now a `DialogProvider`
opens a `DialogSession` for each call, and the state is in its fields.

```rust,ignore
// Before
#[derive(Default)]
struct Support {
    turns: Mutex<HashMap<StreamId, usize>>,
}

#[async_trait]
impl DialogManager for Support {
    async fn turn(&self, transcript: &AsrResult) -> Result<DialogAction> {
        let mut turns = self.turns.lock().unwrap();
        let count = turns.entry(transcript.stream_id.clone()).or_default();
        *count += 1;
        Ok(DialogAction::Say {
            text: format!("That was question {count}."),
            voice: None,
        })
    }

    fn supports_input(&self, kind: DialogInputKind) -> bool {
        kind == DialogInputKind::Dtmf
    }

    async fn on_input(&self, _input: &DialogInput) -> Result<DialogAction> {
        Ok(DialogAction::End)
    }
}

orchestrator.register_dialog_manager("support", Arc::new(Support::default()));
```

```rust
// After
use std::sync::Arc;

use async_trait::async_trait;
use rvoip_core::error::Result;
use rvoip_core::harness::{
    AiTerminalOutcome, AsrResult, DialogAction, DialogContext, DialogInput, DialogInputKind,
    DialogProvider, DialogSession,
};
use rvoip_core::Orchestrator;

struct Support;

#[async_trait]
impl DialogProvider for Support {
    async fn open(&self, _context: DialogContext) -> Result<Box<dyn DialogSession>> {
        Ok(Box::new(SupportCall { turns: 0 }))
    }

    // Stays on the provider.
    fn supports_input(&self, kind: DialogInputKind) -> bool {
        kind == DialogInputKind::Dtmf
    }
}

struct SupportCall {
    turns: usize,
}

#[async_trait]
impl DialogSession for SupportCall {
    async fn turn(&mut self, _transcript: &AsrResult) -> Result<DialogAction> {
        self.turns += 1;
        Ok(DialogAction::Say {
            text: format!("That was question {}.", self.turns),
            voice: None,
        })
    }

    async fn on_input(&mut self, _input: &DialogInput) -> Result<DialogAction> {
        Ok(DialogAction::End)
    }

    // Optional: release what belongs to the call here.
    async fn close(&mut self, _outcome: AiTerminalOutcome) {}
}

fn register(orchestrator: &Orchestrator) {
    orchestrator.register_dialog_provider("support", Arc::new(Support));
}
```

- `turn` and `on_input` take `&mut self`. rvoip never overlaps calls to one
  session, so the fields need no lock.
- `open` receives a `DialogContext` with the Connection, Session, Conversation
  and caller. An error from it fails `attach_ai` and leaves nothing behind.
- `close` runs once for every session that opened, however the attachment ends.
  Drop the code that removed a call's entry from the map.
- `start` can greet the caller. It does nothing unless you write it.

### Agents without state

```rust,ignore
// Before
struct Echo;

#[async_trait]
impl DialogManager for Echo {
    async fn turn(&self, transcript: &AsrResult) -> Result<DialogAction> {
        Ok(DialogAction::Say { text: transcript.text.clone(), voice: None })
    }
}

orchestrator.register_dialog_manager("echo", Arc::new(Echo));
```

```rust
// After
use std::sync::Arc;

use rvoip_core::harness::{dialog_fn, AsrResult, DialogAction};
use rvoip_core::Orchestrator;

fn register(orchestrator: &Orchestrator) {
    let echo = dialog_fn(|transcript: AsrResult| async move {
        Ok(DialogAction::Say { text: transcript.text, voice: None })
    });
    orchestrator.register_dialog_provider("echo", Arc::new(echo));
}
```

### Attach with `AiAttachOptions`

The name and the string map become one typed value.

```rust,ignore
// Before
let config = HashMap::from([
    ("asr".to_string(), "fast-asr".to_string()),
    ("tts".to_string(), "warm-voice".to_string()),
]);
let attachment = orchestrator
    .attach_ai(connection_id, "support", config)
    .await?;
```

```rust
// After
use std::sync::Arc;

use rvoip_core::error::Result;
use rvoip_core::ids::{AiAttachmentId, ConnectionId};
use rvoip_core::{AiAttachOptions, Orchestrator};

async fn attach(
    orchestrator: &Arc<Orchestrator>,
    connection_id: ConnectionId,
) -> Result<AiAttachmentId> {
    let options = AiAttachOptions::new("support")
        .with_asr("fast-asr")
        .with_tts("warm-voice");
    orchestrator.attach_ai(connection_id, options).await
}
```

| In the 0.5 map | In 0.6 |
|---|---|
| `"asr"` | `with_asr` |
| `"tts"` | `with_tts` |
| `"dialog"` | `with_dialog` |
| anything else | `with_metadata`, which the session gets in `DialogContext::metadata` |

As before, a provider you do not name is the one registered under the agent's
name. `Command::AttachAi` carries the same value: its `provider_ref` and
`config` fields are replaced by `options`.

```rust
use rvoip_core::ids::ConnectionId;
use rvoip_core::{AiAttachOptions, Command};

// Before: Command::AttachAi { connection_id, provider_ref, config, correlation_id }
fn command(connection_id: ConnectionId, correlation_id: String) -> Command {
    Command::AttachAi {
        connection_id,
        options: AiAttachOptions::new("support"),
        correlation_id,
    }
}
```

### Wildcard arm for `DialogAction`

`DialogAction` is now `#[non_exhaustive]` and gained `CallTools` and `HangUp`.
Returning an action needs no change. Code that matches one, such as a test of your agent,
needs a wildcard arm.

```rust
use rvoip_core::harness::DialogAction;

fn spoken(action: DialogAction) -> Option<String> {
    match action {
        DialogAction::Say { text, .. } => Some(text),
        DialogAction::Listen | DialogAction::End => None,
        // New in 0.6
        _ => None,
    }
}
```

### A slow or panicking agent

No signature changes here, but the behaviour does:

- A call to the session that takes longer than 30 seconds ends the attachment as
  `AiTerminalOutcome::TimedOut`. In 0.5 there was no limit. `open` has the same
  limit, and fails `attach_ai`. Set another with
  `AiAttachOptions::with_dialog_timeout`.
- An agent that panics ends its attachment as `Failed(Provider)`. In 0.5 that was
  reported as `Ended`.
- When the attachment ends during a call to the session, or the call times out,
  its future is dropped at an await and `close` follows. Leave the fields usable
  at every await.

```rust
use std::time::Duration;

use rvoip_core::AiAttachOptions;

fn options() -> AiAttachOptions {
    AiAttachOptions::new("support").with_dialog_timeout(Duration::from_secs(90))
}
```

### A detached agent ends as `Cancelled`

An agent that your application detaches now ends as
`AiTerminalOutcome::Cancelled`, or `"cancelled"` in the cross-crate event. In 0.5
it ended as `Ended`. A caller hangup, the end of the Session, a drain, and an
agent that returns `DialogAction::End` still report `Ended`.

If you treat every outcome except `Ended` as a failure, a normal detach now looks
like one.

```rust,ignore
// Before
Event::AiTerminated { outcome, .. } => outcome != AiTerminalOutcome::Ended,
```

```rust
// After
use rvoip_core::events::{AiTerminalOutcome, Event};

fn agent_failed(event: &Event) -> bool {
    match event {
        Event::AiTerminated { outcome, .. } => !matches!(
            outcome,
            AiTerminalOutcome::Ended | AiTerminalOutcome::Cancelled
        ),
        _ => false,
    }
}
```

`AiTerminalOutcome` and `AiTerminalFailure` now come from `rvoip-core-traits`.
The `rvoip-core` paths still work.

### `AiAttached` fields

`Event::AiAttached` gained `participant_id` and `agent_version`, and is
`#[non_exhaustive]`, so a pattern needs `..`. `participant_id` is the Participant
the agent joined as. It is `None` when the Connection is not in a Session.
`agent_version` is what you pass to `AiAttachOptions::with_agent_version`.

```rust,ignore
// Before
Event::AiAttached { connection_id, attachment_id, provider_ref, at } => { /* ... */ }
```

```rust
// After
use rvoip_core::events::Event;

fn log_attached(event: &Event) {
    if let Event::AiAttached { provider_ref, agent_version, participant_id, .. } = event {
        println!("{provider_ref} {agent_version:?} joined as {participant_id:?}");
    }
}
```

`RvoipCoreCrossCrateEvent::AiAttached` gained the same two fields. Use `..` where
you match it, and add them where you build one:

```rust
use rvoip_infra_common::events::cross_crate::RvoipCoreCrossCrateEvent;

fn attached() -> RvoipCoreCrossCrateEvent {
    RvoipCoreCrossCrateEvent::AiAttached {
        connection_id: "conn_1".into(),
        attachment_id: "ai_1".into(),
        provider_ref: "support".into(),
        // New in 0.6
        participant_id: None,
        agent_version: None,
    }
}
```

### `AiToolIntent` has a `call_id`

`call_id` links a tool call to its result, which the new `AiToolCompleted` event
reports. It is set for tools that rvoip runs, when the agent's ID for the call
is a plain identifier. It is `None` for tools an agent such as Vapi runs itself
and only reports.

`Event::AiToolIntent` was already `#[non_exhaustive]`, so code that matches it
still compiles. `RvoipCoreCrossCrateEvent::AiToolIntent` was not: use `..` where
you match it, and add the field where you build one.

```rust,ignore
// Before
RvoipCoreCrossCrateEvent::AiToolIntent {
    session_id, participant_id, connection_id, tool_name,
} => { /* ... */ }
```

```rust
// After
use rvoip_infra_common::events::cross_crate::RvoipCoreCrossCrateEvent;

fn tool_call_id(event: &RvoipCoreCrossCrateEvent) -> Option<&str> {
    match event {
        RvoipCoreCrossCrateEvent::AiToolIntent { call_id, .. } => call_id.as_deref(),
        _ => None,
    }
}
```

For tools that rvoip runs, both events carry the tool's name only after
`Orchestrator::set_ai_activity_content(true)`.

### Tools called inside `turn` keep working

An agent that calls its own tools inside `turn`, and returns `Say` with the
answer, needs no further change. Two limits apply: the whole `turn` must fit in
the dialog timeout, and the caller hears nothing until it returns.

To let the agent speak meanwhile, return `DialogAction::CallTools` and let rvoip
run the tools:

```rust,ignore
// Still works
async fn turn(&mut self, transcript: &AsrResult) -> Result<DialogAction> {
    let status = self.orders.status(&transcript.text).await?;
    Ok(DialogAction::Say { text: format!("Your order is {status}."), voice: None })
}
```

```rust
// Optional in 0.6
use std::sync::Arc;

use async_trait::async_trait;
use rvoip_core::error::Result;
use rvoip_core::harness::{
    AsrResult, DialogAction, DialogSession, Speech, ToolCall, ToolContext, ToolExecutor,
    ToolOutcome, ToolResult,
};
use rvoip_core::AiAttachOptions;
use serde_json::json;

struct Orders;

#[async_trait]
impl ToolExecutor for Orders {
    async fn call(&self, _context: &ToolContext, call: &ToolCall) -> ToolOutcome {
        match call.name.as_str() {
            "order_status" => ToolOutcome::Completed(json!("shipped")),
            _ => ToolOutcome::failed("unknown tool"),
        }
    }
}

struct OrderAgent;

#[async_trait]
impl DialogSession for OrderAgent {
    async fn turn(&mut self, transcript: &AsrResult) -> Result<DialogAction> {
        let arguments = json!({ "question": transcript.text });
        Ok(DialogAction::CallTools {
            calls: vec![ToolCall::new("call_1", "order_status", arguments)],
            say: Some(Speech::new("One moment while I check.")),
        })
    }

    async fn on_tool_results(&mut self, results: Vec<ToolResult>) -> Result<DialogAction> {
        let text = match results.first().map(|result| &result.outcome) {
            Some(ToolOutcome::Completed(status)) => format!("Your order is {status}."),
            _ => "I could not look that up.".into(),
        };
        Ok(DialogAction::Say { text, voice: None })
    }
}

fn options() -> AiAttachOptions {
    AiAttachOptions::new("orders").with_tools(Arc::new(Orders))
}
```

Each call may take 10 seconds, or what `with_tool_timeout` sets.

### In-process agents

`InProcessAiSession` is unchanged, and nothing here breaks. Agents can now call
tools too: see `InProcessAiAdapter::register_tools` in the
[harness guide](../crates/extensions/rvoip-harness/README.md).

### Test reference provider

With the `test-reference` feature of `rvoip-harness`, `ReferenceDialogManager` is
now `ReferenceDialogProvider`. Its constructor is the same. A test that called
`turn` on the manager opens a session first, and calls `turn` on that.

### Worth adopting

None of these is needed to upgrade:

- `DialogSession::reply_interrupted` says which reply the caller cut off and how
  much of it was sent, so the agent's history can be right.
- `AiAttachOptions::with_partial_results(true)` hands the caller's words to
  `DialogSession::on_partial` before the sentence is final. It can add provider
  cost.
- `DialogAction::HangUp { say: Some(Speech::new("Goodbye.")) }` says a last
  sentence the caller cannot cut off, then hangs up the agent's call.
  `DialogAction::End` still only takes the agent off the call.
- [Example 11](../examples/11-ai-harness-demo/) is an agent that uses sessions,
  tools, interruptions and keypresses, and runs without accounts or keys.

## Ending a Session

This section is for applications that call `Orchestrator::end_session`, or
`close_conversation` with `force = true`, or that build a `Session` value.

### `end_session` hangs up the calls

In 0.5 `end_session` ended the Session and left its calls up, so applications
hung up each call themselves. Now it hangs up every call of the Session at once
(a SIP call gets its BYE, or CANCEL while it still rings) and then ends the
Session. Each call may take up to `Config::session_end_timeout`, 5 seconds by
default; a call that does not answer in time is reported as `TimedOut`, and the
Session ends anyway. A forced `close_conversation` does the same for each of its
Sessions. `end_session` now returns a `SessionShutdownReport`.

```rust,ignore
// Before
for leg in legs {
    orchestrator.end_connection(leg, EndReason::Normal).await?;
}
orchestrator.end_session(session_id, EndReason::Normal).await?;
```

```rust
// After
use rvoip_core::adapter::EndReason;
use rvoip_core::error::Result;
use rvoip_core::ids::SessionId;
use rvoip_core::Orchestrator;

async fn hang_up(orchestrator: &Orchestrator, session_id: SessionId) -> Result<()> {
    let report = orchestrator
        .end_session(session_id, EndReason::Normal)
        .await?;
    if !report.all_connections_ended() {
        // Calls that did not answer in time; each still reports its own
        // `ConnectionEnded` once its adapter gives it up.
        let late = report.timed_out().count();
        eprintln!("{late} calls were slow to hang up");
    }
    Ok(())
}
```

The old loop still works and costs nothing more: a call that `end_connection`
already ended is neither asked nor waited for again. A call your application
gave up on (it stopped waiting for `end_connection`) is asked again without
waiting. To choose the limit for one Session, use `end_session_bounded`; to
change it everywhere, use `Config::with_session_end_timeout`.

Code that matched the old result needs `Ok(_)` instead of `Ok(())`.

Two things do not change. A call in another Session that was bridged to one of
these stays up, unbridged. A recording of the whole Session keeps running until
`stop_recording` or a drain.

### Keeping the calls up

To end a Session and keep its calls, for example to move them to another
Session, call `end_session_keep_connections`. It behaves as `end_session` did in
0.5.

```rust
use rvoip_core::adapter::EndReason;
use rvoip_core::commands::InboundAction;
use rvoip_core::error::Result;
use rvoip_core::ids::{ConnectionId, ParticipantId, SessionId};
use rvoip_core::Orchestrator;

async fn move_call(
    orchestrator: &Orchestrator,
    from: SessionId,
    to: SessionId,
    call: ConnectionId,
) -> Result<()> {
    orchestrator
        .end_session_keep_connections(from, EndReason::Normal)
        .await?;
    orchestrator
        .route_inbound_connection(
            call,
            InboundAction::Accept {
                session_id: to,
                participant_id: ParticipantId::new(),
            },
        )
        .await
}
```

### Who ended the call

`Session` has a new field, `hung_up`: the calls that ending the Session hung up.
Code that builds a `Session` value needs it (`HashSet::new()`). It is filled
before the first call is asked to end, so when a `ConnectionEnded` arrives,
however late, it tells your hang-up from the far end's.

```rust
use rvoip_core::ids::{ConnectionId, SessionId};
use rvoip_core::Orchestrator;

fn we_hung_up(orchestrator: &Orchestrator, session: &SessionId, call: &ConnectionId) -> bool {
    orchestrator.session(session).is_some_and(|session| {
        session
            .read()
            .map(|session| session.hung_up.contains(call))
            .unwrap_or(false)
    })
}
```

A call the far end ended first, or that `end_connection` ended, is not listed.

`RvoipApp` reads it for you: a call whose Session is ended with `end_session`
ends with `CallEndReason::SessionEnded`, not `CallerLeft`, even though its
caller was hung up.

### Two callers, and a caller that stops waiting

When a second caller ends a Session that is already being ended, it now waits
for the first, for at most its own limit, instead of ending the Session while
calls are still being hung up. The first caller's reason is kept. When it
returns, the Session has ended.

If the caller stops waiting (its future is dropped, for example by a timeout),
the Session ends at once and the calls are still hung up, within the same limit.
An agent's tool can therefore end its own Session. `drain_sessions` waits for
such hang-ups within its budget.

## Recordings and vCons

This section is for applications with their own `RecordingSink` or
`VconStore`, or that read the recording and vCon events.

### `try_write_now` is required

Every frame is offered to `try_write_now` first, and only a frame it hands back
goes through `write`. A sink that can only write by waiting hands every frame
back, which is what the old default did:

```rust,ignore
#[async_trait]
impl RecordingSink for FileSink {
    fn try_write_now(&self, frame: MediaFrame) -> RecordingWrite {
        RecordingWrite::Pending(frame)
    }
    async fn write(&self, frame: MediaFrame) -> Result<()> { /* .. */ }
    async fn close(&self) -> Result<RecordingArtifact> { /* .. */ }
}
```

A sink that can take a frame into memory it already owns, such as a buffer or
a bounded channel to its writer, returns `RecordingWrite::Done(..)` and saves
a boxed future per frame. It must never block there.

### Building a `RecordingArtifact`

`RecordingArtifact` is `#[non_exhaustive]`. Build it instead of writing a
struct literal:

```rust,ignore
// Before
Ok(RecordingArtifact { url, bytes_written, duration_ms: 0, content_hash: String::new() })

// After
Ok(RecordingArtifact::new(url).with_bytes_written(bytes_written))
```

`with_duration_ms` and `with_content_hash` set the other fields.
`VecRecordingSink` now reports a duration: 20 ms per frame on its busiest
stream.

### `RecordingComplete.vcon_ref` names the Session vCon

A recording that is part of a Session completes with
`vcon_ref: Some(VconRef::Local { uuid })`, the uuid of the vCon its Session
will write when it ends. `VconReady` and `RecordingVconLinked` carry the same
`uuid` once that vCon is stored, and `VconStore::get_by_uuid` finds it:

```rust,ignore
if let Event::RecordingComplete { vcon_ref: Some(VconRef::Local { uuid }), .. } = event {
    // Later, after the Session's VconReady:
    let handle = store.get_by_uuid(&uuid).await?;
}
```

Treat it as a reference, not a document:

- It is `None` when the `vcon` feature or `Config::capture_session_vcon` is
  off, and for a recording outside a Session.
- The vCon may never be stored. If the store write fails you get `VconFailed`
  instead of `VconReady`; if the process stops before the Session ends, there
  is no event at all. `get_by_uuid` then keeps answering `None`.

`VconReady` and `RecordingVconLinked` are `#[non_exhaustive]`; match them with
`..`. The cross-crate events gain `vcon_uuid`. A `VconStore` of your own builds
unchanged: `get_by_uuid` defaults to finding nothing, so override it if your
store can look vCons up by uuid.

## Calls in `RvoipApp`

This section is for every application that builds an `RvoipApp`. In 0.5 all
callers shared one Conversation and one Session. Now each caller is a `Call` of
its own, with its own Conversation, Session and cleanup.

### `on_message` receives a `Call`

`ConversationContext` is removed:

```rust,ignore
// Before
RvoipApp::builder().on_message(|ctx, message| async move {
    ctx.reply("alice", format!("You said {}", message.text)).await
})

// After
RvoipApp::builder().on_message(|call, message| async move {
    call.send_text(format!("You said {}", message.text)).await
})
```

| In 0.5 | In 0.6 |
|---|---|
| `ctx.reply(from, text)` | `call.send_text(text)`; `from` was ignored |
| `ctx.conversation_id()` | `call.conversation_id()`, which returns a reference |
| `ctx.assigned_employee()` | `call.assigned_employee()`, an [`Option`](#assignment-is-optional) |
| `ctx.escalate_to_voice()` | [`call.connect_employee(name)`](#connect_employee-replaces-escalate_to_voice) |
| `app.escalate_assigned_voice()` | `connect_employee` on the call you mean, from `app.calls()` or `app.call(&id)` |

Sending to a call that is over returns `AppError::CallEnded`; in 0.5 it silently
succeeded. `AppError` is `#[non_exhaustive]`, so a `match` on it needs a wildcard
arm.

To own a call from start to end, use the new `RvoipAppBuilder::on_call` instead
of `on_message`. An app has one or the other.

### What the app now takes care of

Except where noted, this is about an app that does not use authoritative
ingress.

- An app takes at most 1,000 calls at a time. Set another limit with
  `RvoipAppBuilder::max_calls`. A SIP caller beyond it gets 503.
- Read the dialed number and the captured headers from `call.caller()`. The app
  takes them when it admits the call, so `Orchestrator::take_inbound_context` no
  longer returns them.
- A call's history is deleted when the call ends, and core records no vCon for
  it, so `VconReady` is not emitted. Save what you need in your handler.
- Core's bounded lifecycles are on. If you open Conversations of your own through
  `app.orchestrator()`, close them and call `release_closed_conversation`, or
  they count against a fixed budget. `recover_conversations` is not available.
- A call that fails is reported with fixed text, such as
  `EndReason::Failed { detail: "SIP 486" }`, never with what the peer sent.

### Your own adapters

An app that runs its own calls accepts only adapters that support core's
fail-closed admission. The SIP, WebRTC and UCTP adapters the app starts do.
Registering any other on `app.orchestrator()` fails with
`FAIL_CLOSED_INBOUND_REQUIRED`. In your adapter:

```rust,ignore
fn lifecycle_capabilities(&self) -> AdapterLifecycleCapabilities {
    AdapterLifecycleCapabilities::FAIL_CLOSED_INBOUND
}
```

Return it only if the adapter keeps the promise: `is_connection_live` is exact,
terminal events go to the sink given to `install_lifecycle_sink` when the event
queue cannot take them, and an inbound connection is published before any other
event for it.

`rvoip-amazon-a2a` does not support this yet. Register it on an `Orchestrator`
of its own.

### Readiness probes

`IngressHealth::admits_new_work` turns false only when core's operational event
stream is lost. In 0.5 a slow event subscriber could turn it false too. That is
now the separate field `observational_loss`: no call is affected, but a reader of
`subscribe_events` may have missed events.

### Tenants

A call belongs to its caller's authenticated tenant, or else to the app's
tenant, which is `"default"` unless you set `RvoipAppBuilder::tenant`. In 0.5 it
was a random ID per process. Quotas set with `Orchestrator::set_tenant_quotas`
therefore apply now, and a SIP caller over one gets 503.

## Employees on a call

This section is for applications that connect callers to employees with
`rvoip::app`.

### `connect_employee` replaces `escalate_to_voice`

`ConversationContext::escalate_to_voice()` always reached the assigned employee
and returned a `BridgeEvidence`. `Call::connect_employee(name)` takes the employee's name and
returns a `ConnectedLeg`, which carries the same IDs through methods.

```rust,ignore
// Before
let bridge = ctx.escalate_to_voice().await?;
println!("{}", bridge.employee_connection);

// After
let leg = call.connect_employee("alice").await?;
println!("{}", leg.employee_connection());
```

`AppEvent::CallEstablished` carries `leg: ConnectedLeg` instead of
`evidence: BridgeEvidence`. `connect_employee` no longer texts the caller;
the built-in handler (no `on_call`) still does.

A call has one employee at a time. Asking for the same employee again returns
the same leg; asking for another while one is connected returns
`AppError::Policy`.

### When the employee leaves

The caller stays on the call. `leg.ended()` says why the leg ended:
`LegEndReason::EmployeeLeft`, `HungUp` (your code called `leg.hang_up()`), or
`CallEnded`. Your handler decides what happens next, for example:

```rust,ignore
let leg = call.connect_employee("alice").await?;
tokio::select! {
    reason = leg.ended() => { /* offer another employee, or end the call */ }
    _ = call.ended() => {}
}
```

The built-in handler ends a SIP (voice-only) call when the employee leaves, and
tells a WebRTC chat caller that the employee has left.

### Ringing, busy employees and errors

- A SIP employee now rings for 30 seconds before the app gives up; it was 10.
  Set `RvoipAppBuilder::employee_ring_timeout` to change it. The ringing stops
  when the employee does not answer, the caller leaves, or the
  `connect_employee` future is dropped.
- An employee who does not answer, declines or cannot be called gives
  `AppError::EmployeeUnavailable` instead of `AppError::Policy`.
- An employee reached through a WebRTC or UCTP connection
  (`register_employee_connection`) is on one call at a time; a second call
  gets `AppError::EmployeeBusy`. That connection leaves the directory when it
  ends, and the newest connection of an employee is preferred.
- Match `AppError` with a wildcard arm; these are new variants.

## Routing and assignment

This section is for applications that build an `RvoipApp`.

### `router` replaces `assignment`

`AssignmentPolicy` is now the built-in `CallRouter`. Pass it to `router`:

```rust,ignore
// Before
RvoipApp::builder().assignment(AssignmentPolicy::fixed("alice"))

// After
RvoipApp::builder().router(AssignmentPolicy::fixed("alice"))
```

`AssignmentPolicy` is `#[non_exhaustive]`; add a wildcard arm if you match it.

### Assignment is optional

An app without a router takes every caller its limits allow and assigns none.
In 0.5 the app picked one of the named employees when no assignment was set;
add `.router(AssignmentPolicy::fixed(name))` to keep that.

- `Call::assigned_employee()` returns `Option<String>`; the 0.5 method on
  `ConversationContext` returned a `String`.
- `AppEvent::ConversationStarted` has `assigned_employee: Option<String>`, and
  `AssignmentChanged` is emitted only for a call with an assignment.
- `Call::assign(employee)` assigns a call later, to an employee the
  `EmployeePolicy` allows, and emits `AssignmentChanged`.
- The built-in handler answers the escalation command with "No employee is
  available." on a call with no assignment.

### Your own router

A router decides for each caller whether the app takes the call and who it is
assigned to:

```rust,ignore
struct ByDialedNumber;

#[async_trait]
impl CallRouter for ByDialedNumber {
    async fn route(&self, call: &IncomingCall) -> CallDecision {
        match call.caller().dialed_number() {
            Some("100") => CallDecision::assign_to("alice"),
            Some(_) => CallDecision::accept(),
            None => CallDecision::Reject(RejectReason::NotFound),
        }
    }
}

RvoipApp::builder().router(ByDialedNumber)
```

`RejectReason` is `Busy`, `Unavailable`, `Forbidden` or `NotFound`: SIP 486,
503, 403 and 404. The router runs in the caller's own task. It has
`router_timeout` (5 seconds by default) to decide; a router that runs out of
time, panics, or assigns an employee the app does not allow turns the caller
away with 503.

### Your own employee directory

`RvoipAppBuilder::directory` replaces the built-in directory with your
`EmployeeDirectory`. The app asks it with `resolve(employee, policy)` when it
connects an employee, where `policy.transports()` lists the preferred order. It
tells it each contact it learns (`contact_added`: the SIP address of each named
employee, and each `register_employee_connection`) and each connection that
ends (`connection_ended`, which must return at once). A directory that keeps its
own records may ignore both.

## Identifier types

This section is for code that reads or builds the ID types in
`rvoip_core::ids` (also `rvoip_core_traits::ids`), such as `SessionId`,
`TenantId`, `ParticipantId` or `MessageId`.

Their field is private, as `ConnectionId`'s and `ConversationId`'s already
was. Read the text with `as_str()` and build an ID with `from_string`:

```rust,ignore
// Before
let text: &str = &session_id.0;
let id = SessionId(text.to_string());

// After
let text: &str = session_id.as_str();
let id = SessionId::from_string(text);
```

The text, `Display`, the redacted `Debug`, equality, ordering, hashing and the
serde form are the same as in 0.5.

## App events, adopting calls and drains

This section is for applications that read `RvoipApp::subscribe_events`, use
authoritative ingress, or drain an app.

### `AppEvent` is a struct with a `kind`

Every event names its call and when it happened. Match on `kind`, with a
wildcard arm:

```rust,ignore
// Before
match event {
    AppEvent::InboundCallAccepted { connection_id, .. } => { /* .. */ }
    _ => {}
}

// After
match event.kind {
    AppEventKind::CallAccepted { connection_id, .. } => { /* event.call_id */ }
    _ => {}
}
```

- `InboundCallAccepted` is renamed `CallAccepted`. The other kinds keep their
  names and fields.
- New kinds: `CallRejected { connection_id, cause }` for a caller the app
  turned away (it has a `call_id` too), `EmployeeLeft { employee, reason }`
  when a connected employee's leg ends, and `CallEnded { reason, duration }`
  once the app has let go of the call.
- The stream is for observing. A slow subscriber misses events; run per-call
  logic in `on_call`.

### Handing calls to the app in authoritative mode

An owner that reads the admission gate itself can now give a caller to the app,
which runs the call like its own:

```rust,ignore
let app = Arc::new(
    RvoipApp::builder()
        .authoritative_ingress(AuthoritativeIngressConfig::default().with_bounded_lifecycles())
        // ..
        .build()
        .await?,
);
let ingress = app.take_authoritative_ingress().expect("receivers");

// Pass every operational event on, so adopted calls see their connections end.
let observer = Arc::clone(&app);
let mut operational = ingress.operational;
tokio::spawn(async move {
    while let Some(event) = operational.recv().await {
        observer.observe_operational_event(&event);
        // .. and handle it yourself as before
    }
});

let mut admissions = ingress.admissions;
while let Some(admission) = admissions.recv().await {
    let call = app.adopt(admission, CallSetup::new().assign_to("alice")).await?;
}
```

Do not accept or reject an adopted ticket yourself. `adopt` returns
`AppError::CallRefused(cause)` when the app is draining or full, or when the
caller's transport is not allowed for customers, and it has then turned the
caller away.

`AuthoritativeIngressConfig::bounded_lifecycles` is new and off by default.
Turn it on so that adopted calls are released when they end. Core then also
expects your own Conversations to be closed and released. If you build the
config as a struct literal, add the field, or use
`AuthoritativeIngressConfig::new(..)` and `with_bounded_lifecycles()`.

### `calls_remaining` in `DrainOutcome`

`drain` reports how many calls it left running. `drain_for_shutdown` now waits,
within its budget, until every call has been released, and reports
`completed: false` if any is left.

`drain` no longer shuts core's connection handling down. The calls it leaves
running keep working (messages, DTMF, employee legs) until they end, and are
released. After `drain`, new adapters can still be registered; only
`drain_for_shutdown` makes the runtime refuse new connection-side work. If you
relied on `drain` for that, call `drain_for_shutdown`.

### Dropping the app stops it

Dropping an `RvoipApp` now ends its calls (`CallEndReason::AppStopped`), stops
its event loops and its static HTTP server, and releases everything. Keep the
app alive, for example in an `Arc`, for as long as it should take calls, and
prefer `drain_for_shutdown` for an orderly stop.

## New names in 0.6.1

`RvoipApp` now says *caller* and *user* instead of *customer* and *employee*,
because it is not only for contact centers. A user is any named person or
service that your app connects callers to. The rest of this guide describes
0.6.0 and uses the old names. They still work in 0.6.x, are deprecated, and
will be removed in 0.7.

| 0.6.0 | 0.6.1 |
| --- | --- |
| `Role::Customer`, `Role::Employee` | `Role::Caller`, `Role::User` |
| `CustomerPolicy`, `.customers(..)` | `CallerPolicy`, `.callers(..)` |
| `EmployeePolicy`, `.employees(..)` | `UserPolicy`, `.users(..)` |
| `EmployeeDirectory`, `EmployeeContact` | `UserDirectory`, `UserContact` |
| `Call::connect_employee`, `Call::assigned_employee` | `Call::connect_user`, `Call::assigned_user` |
| `ConnectedLeg::employee`, `employee_connection`, `customer_connection` | `user`, `user_connection`, `caller_connection` |
| `RvoipAppBuilder::employee_ring_timeout` | `user_ring_timeout` |
| `RvoipApp::register_employee_connection`, `resolve_employee_voice_contact` | `register_user_connection`, `resolve_user_voice_contact` |
| `RejectCause::Employee` | `RejectCause::User` |

`EmployeeDirectory` gives no compiler warning, because Rust cannot deprecate a
second name for a trait. `Role::Caller`, `Role::User` and `RejectCause::User` are
constants until 0.7, so write them in full instead of importing them with
`use Role::*`.

These keep their names until 0.7, because renaming them would break code written
for 0.6.0: `AppError::EmployeeBusy`, `AppError::EmployeeUnavailable`,
`AppEventKind::EmployeeLeft`, `LegEndReason::EmployeeLeft`, and the
`assigned_employee` fields of events.

## A UCTP listener in the app

This section is for applications that pass a `UctpConfig` to `RvoipApp`.

### `UctpConfig::websocket` replaces `UctpConfig::bind`

In 0.5 `UctpConfig::bind` was a placeholder: `build()` failed with
`AppError::UnsupportedTransport`. The app now starts a real UCTP listener over
WebSocket. Every peer authenticates with a bearer token, which your
`BearerValidator` checks:

```rust,ignore
// Before
RvoipApp::builder().uctp(UctpConfig::bind("127.0.0.1:9443"))

// After
RvoipApp::builder()
    .uctp(UctpConfig::websocket("127.0.0.1:9443", validator))
    .customers(CustomerPolicy::only([Transport::WebRtc, Transport::Uctp]))
```

The listener's address is `RvoipAppAddresses::uctp`. A UCTP customer is a caller
like any other, so `CustomerPolicy` must allow `Transport::Uctp`; the default
allows only WebRTC. `AppError::UnsupportedTransport` is gone, and the new
`AppError::Uctp` reports a listener that failed to start. Code that builds
`RvoipAppAddresses` with a struct literal needs the `uctp` field, or
`..Default::default()`.

### TLS off loopback

`build()` refuses a listener that is not on a loopback address unless it has
TLS. Pass a `rustls::ServerConfig` with `UctpConfig::tls` to serve `wss://`. If
TLS ends in front of the app, for example at a load balancer, say so with
`UctpConfig::allow_plaintext()`.

### Employees over UCTP

Every UCTP peer is a customer unless `RvoipAppBuilder::uctp_role` says
otherwise:

```rust,ignore
RvoipApp::builder()
    .uctp_role(|principal| {
        if principal.scopes.iter().any(|scope| scope == "agent") {
            Role::Employee
        } else {
            Role::Customer
        }
    })
    .employees(EmployeePolicy::named(["alice"]))
```

An employee is known by its principal's subject, which `EmployeePolicy` must
allow. When it invites a Session it is added to the directory, so
`Call::connect_employee` can bridge it into a call, and it leaves the
directory when it disconnects. It never becomes a call and takes no call
slot. A peer the app does not allow as an employee, or one the hook panics
on, is turned away with `RejectCause::Employee`; match `RejectCause` with a
wildcard arm. A custom `EmployeeDirectory` hears about these connections
through `contact_added` and `connection_ended`.

`drain` closes the listener's port and leaves connected peers alone;
`drain_for_shutdown` and dropping the app disconnect every peer.

## UCTP conversations

This section is for applications whose UCTP peers send `conversation.create`,
`conversation.list` or `conversation.close`, and for adapters built on
`rvoip-uctp`.

A Conversation that a peer creates now belongs to that peer's authenticated
principal and carries its tenant. `list` returns only the peer's own
Conversations, and `close`, or a `create` that names an existing `cid`, works
only on them. Any other `cid` is answered `404 not-found`, and a `tenant_id`
other than the principal's own is answered `403`. The QUIC, WebSocket and
WebTransport adapters do this without configuration.

- Clients send an empty `tenant_id`, or their own tenant.
- To let peers reach every Conversation of their own issuer and tenant, call
  `set_conversation_visibility(&orchestrator, ConversationVisibility::Tenant)`.
- `conversation.close` also [hangs up the calls](#end_session-hangs-up-the-calls)
  of the Conversation.
- `UctpError` is `#[non_exhaustive]` and gained `NotFound` and `Forbidden`. Add a
  wildcard arm where you match it.

An adapter of your own says which peer a command comes from:

```rust,ignore
// Before
consume_conversation_event(orchestrator.as_ref(), event).await

// After
let principal = is_conversation_command(&event)
    .then(|| coordinator.authenticated_principal())
    .flatten();
let requester = ConversationRequester::new(principal.as_ref());
consume_conversation_event(orchestrator.as_ref(), requester, event).await
```

If your application chose the `cid`, for example in a create hook, add
`.with_app_chosen_cid()` so that the peer may join that Conversation.

## Principals from a trusted network

This section is for code that builds or inspects an `AuthenticatedPrincipal`.

A SIP caller admitted by its address now always has the method
`AuthenticationMethod::TrustedNetwork`, and the new field `trusted_network` holds
the configured address range. In 0.5 the app's `SipConfig::trusted_trunk` reported
`ApiKey`, and `with_trusted_cidr` kept the method of the principal you gave it.

```rust,ignore
// Before
let from_trunk = principal.method == AuthenticationMethod::ApiKey;

// After
let from_trunk = principal.method == AuthenticationMethod::TrustedNetwork;
```

- Add `trusted_network: None` where you build an `AuthenticatedPrincipal`, or
  start from `AuthenticatedPrincipal::anonymous()`.
- `AuthenticationMethod` is `#[non_exhaustive]`; add a wildcard arm if you match
  it.

The assurance and the ownership key are the same as in 0.5.

## Upgrade checklist

Search your code for what needs attention:

```sh
# SIP errors
rg 'call_rejection|SessionError::|ApiError::' --type rust

# AI agents
rg 'DialogManager|register_dialog_manager|ReferenceDialogManager' --type rust
rg 'attach_ai\(|AttachAi \{' --type rust
rg 'DialogAction::' --type rust
rg 'AiTerminalOutcome|"ended"' --type rust
rg 'AiAttached \{|AiToolIntent \{' --type rust

# Ending a Session
rg 'end_session\(|close_conversation\(' --type rust
rg 'Session \{' --type rust

# Recordings and vCons
rg 'impl RecordingSink|RecordingArtifact \{|VconReady \{|RecordingVconLinked \{' --type rust

# Calls in RvoipApp
rg 'on_message\(|ConversationContext|escalate_assigned_voice|take_inbound_context' --type rust
rg 'AppError::|admits_new_work|impl ConnectionAdapter' --type rust

# Employees on a call
rg 'escalate_to_voice|BridgeEvidence|CallEstablished' --type rust

# Routing and assignment
rg '\.assignment\(|assigned_employee|ConversationStarted|AssignmentPolicy::' --type rust

# Identifier types
rg '\b(SessionId|AiSessionId|StreamId|MessageId|ParticipantId|IdentityId|DeviceId|BridgeId|MediaRouteId|TenantId|RecordingId|ListenerId|AttachmentId|AiAttachmentId|PlaybackId|TranscriptionId|TransferAttemptId)\(' --type rust

# App events, adopting calls and drains
rg 'AppEvent::|InboundCallAccepted|AuthoritativeIngressConfig \{' --type rust

# A UCTP listener in the app
rg 'UctpConfig::bind|UnsupportedTransport|RvoipAppAddresses \{' --type rust

# UCTP conversations
rg 'consume_conversation_event|UctpError::' --type rust

# Principals from a trusted network
rg 'AuthenticatedPrincipal \{|AuthenticationMethod::' --type rust
```

Then build and test with the features you ship, and with `--all-features` if you
can.
