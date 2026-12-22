# `RvoipApp` multi-call design (0.6)

Status: accepted on 2026-12-16 for 0.6. Delivery steps 1 to 5 are
implemented.
Roadmap item: "`RvoipApp` multi-call runtime" (was #108).

## Summary

`RvoipApp` should run many calls at once. Each call gets its own Conversation,
Session, participants, task and cleanup, and the application handles it through
a `Call` value:

```rust
let app = RvoipApp::builder()
    .sip(sip)
    .max_calls(500)
    .on_call(|call| async move {
        let leg = call.connect_employee("alice").await?;
        leg.ended().await;
        Ok(())                       // returning ends the call
    })
    .build()
    .await?;
```

This is a breaking change to `rvoip::app`, which is a developer preview. The
media path does not change.

## What happens today

`build()` opens one Conversation and one Session, and `AppState` holds one
customer connection and one bridge for the life of the process
(`crates/rvoip/src/app.rs`). The points below come from reading the 0.5.11 code.
Tests on that code reproduced points 1 and 10. They are kept as regression
tests in `crates/rvoip/src/app/multi_call_tests.rs`.

| # | Today | Effect |
|---|---|---|
| 1 | The Session ends when its last Connection leaves, and nothing starts another. | After the only caller hangs up, later callers cannot join the ended Session. The app logs a warning and neither accepts nor rejects them. |
| 2 | Every caller joins the same Conversation as the same participant, and the newest caller overwrites `customer_connection`. | With two callers connected, a reply to the first is sent to the second. |
| 3 | `bridge` is set once and never cleared. | A later escalation returns the old bridge and connects nobody. |
| 4 | Escalation and message handlers run inside the only event loop. | One escalation can hold up every other call for 10 seconds or more. |
| 5 | If the employee does not answer within 10 seconds, the outbound leg is not ended. | The employee's phone can keep ringing. |
| 6 | An employee's active connection is added to the directory and never removed. | A reconnected employee can resolve to the old connection. |
| 7 | The app reads core events from a broadcast that drops events under load. | Harmless with one call; with many, a lost "ended" event would leak a call. |
| 8 | Conversations and Sessions are never released. | With one per call, memory would grow without limit. |
| 9 | Dropping `RvoipApp` does not stop its event loop. | An embedded app cannot be shut down by dropping it. |
| 10 | Message text is looked up in the first page of history, which is the oldest 50 messages. | Once the Conversation holds 50 messages, new ones are silently ignored. |

In authoritative mode the owner admits connections itself, and the app's
message, escalation and call state are not connected to those calls at all.

## Goals

- Many concurrent calls, with no state shared between them.
- A call is always cleaned up: on hangup, handler return, error or panic.
- A limit on concurrent calls, with a clear refusal when it is reached.
- One slow call never delays another.
- The single-call examples stay short.

## Not in this design

- Queues, skills routing and wrap-up, beyond leaving a place to plug them in.
- UCTP over QUIC or WebTransport. Step 5b starts a UCTP listener over
  WebSocket only.
- Outbound campaigns, calls that survive a restart, and video.

## Design

### 1. One `Call` per inbound connection

```rust
#[derive(Clone)]
pub struct Call { /* Arc<CallInner> */ }

impl Call {
    pub fn id(&self) -> &CallId;
    pub fn conversation_id(&self) -> &ConversationId;
    pub fn session_id(&self) -> &SessionId;
    pub fn connection_id(&self) -> &ConnectionId;
    pub fn caller(&self) -> &CallerInfo;      // transport, principal, dialed number
    pub fn state(&self) -> CallState;

    pub async fn next_message(&self) -> Option<AppMessage>;
    pub async fn send_text(&self, text: impl Into<String>) -> AppResult<()>;

    pub async fn connect_employee(&self, employee: &str) -> AppResult<ConnectedLeg>;
    pub async fn ended(&self) -> CallEndReason;
    pub async fn end(&self, reason: EndReason) -> AppResult<()>;
}
```

`CallId` is new. A Conversation can outlive a call and a connection can be
replaced by a handoff, so neither can be the call's identity.

`orchestrator()` stays available, so recording, `attach_ai` and provider
adapters work on `call.connection_id()` as they do now.

### 2. The call registry

`AppState` keeps only shared, process-wide parts: the orchestrator, directory,
resolver, policies and a registry. The registry finds a call by `CallId`, by
`ConnectionId` (for lifecycle events) and by `ConversationId` (for messages). It
is a sharded map; no lock is held across an `await`.

`app.call(&id)`, `app.calls()` and `app.call_count()` expose it.

### 3. Admission

For each inbound connection, in order:

1. Refuse it if the app is draining or the call limit is reached.
2. Check transport and role policy, as today.
3. Ask the `CallRouter`, if one is set.
4. Open a Conversation and Session, accept the connection, and start the call's
   task.

Every path that does not accept must reject. A failure in step 4 rejects the
connection and releases whatever was created. This fixes point 1 in the table.

```rust
#[async_trait]
pub trait CallRouter: Send + Sync {
    async fn route(&self, call: &IncomingCall) -> CallDecision;
}

#[non_exhaustive]
pub enum CallDecision {
    Accept { assign_to: Option<String> },
    Reject(RejectReason),
}
```

`AssignmentPolicy::Fixed` becomes the built-in router. Routing runs in the
call's own task under a timeout, so a slow lookup delays only its own caller.
This is the seam #113 builds on. Assignment becomes optional, so an app with
only an AI agent no longer has to invent an employee.

Since step 5a (built as above, with these details):

- `RvoipAppBuilder::router` replaces `assignment`. `IncomingCall` carries the
  connection, the call's tenant and the `CallerInfo`; it holds no message text.
- `RejectReason` is `Busy`, `Unavailable`, `Forbidden` or `NotFound` (SIP 486,
  503, 403, 404), with fixed text.
- `router_timeout` is 5 seconds. A router that runs out of time or panics, or
  that assigns an employee the `EmployeePolicy` does not allow, turns the
  caller away as `Unavailable`; the call is never taken unassigned by
  accident. A fixed assignment is checked when the app is built. Core's
  admission gate waits the router's time on top of its own 10 seconds.
- With no router, admission does no extra work. `Call::assign` changes the
  assignment later and emits `AssignmentChanged`.
- The employee directory is a trait, `EmployeeDirectory`, with the step 4
  directory as the default. The app reports every contact it learns and every
  connection that ends to it; a directory with its own records may ignore
  both. `connection_ended` runs on the dispatcher and must not block.

### 4. One task per call

A single dispatcher reads core events and passes each to its call. It never
waits on application code.

- **End of call** is a cancellation signal plus the final state. It cannot be
  dropped.
- **Messages** are read in order from the call's stored history, which core keeps
  anyway. The dispatcher only sets a flag; the call's own task does the reading
  and holds at most one page. A slow handler therefore misses nothing, and a slow
  message store delays only the call that reads from it. (The first version of
  this design had a queue of 64 messages here, which would have made the
  dispatcher read the store and drop messages when full.)

`on_call` runs in the call's task. The call ends when the handler returns, fails
or panics, or when the caller hangs up. On hangup, `call.ended()` resolves, the
remaining legs are hung up at once, and the handler has a grace period
(`hangup_grace`, 5 seconds by default) to finish before it is cancelled. The call
keeps its slot until then. A handler that ends its own call with `call.end()`
does not wait there, because the call is waiting for the handler.

`on_message` stays as a shortcut. Without `on_call`, a built-in handler reads
the messages, runs the escalation command and calls `on_message`. That keeps the
customer escalation example almost unchanged. Setting both is an error.

### 5. Reliable lifecycle events

A lost "connection ended" event must not leak a call. When the app runs the
calls, it uses core's existing lossless path: the inbound admission gate and the
operational event stream. In authoritative mode both already go to the owner,
which takes the calls itself, so that mode is unchanged.

Every adapter the app registers must therefore support core's fail-closed
inbound admission (`AdapterLifecycleCapabilities::FAIL_CLOSED_INBOUND`). The
SIP and WebRTC adapters do. Core's registration error names what is missing.

Two dedicated tasks read them. One takes each caller from the gate and starts
its call task; the gate holds the call limit plus 256 undecided callers, so a
burst beyond that is refused by core, and a caller beyond the limit gets `503`
from the app. The other reads the operational stream. Core waits for it when the
stream is full, and meanwhile holds every connection's events, so it only looks
up a call and signals it, and ignores everything but `Ended` and `Failed`. The
stream holds four events per call plus 256. A connection that ending the
call's Session hung up ends the call as `SessionEnded` (core lists it in
`Session::hung_up` first); any other end is `CallerLeft`. A failure is
described by fixed text built from core's classification (for example
`SIP 486`), never by what the peer sent.

The operational stream also carries media activity: one event per second for
each connection with a media graph. Core watches each such connection with one
retained task, from a budget of four tasks per concurrent setup. The app raises
`max_concurrent_setups` to at least the call limit plus 256, never lowers it, so
on one CPU 1,000 bridged calls (2,000 watched connections) fit in a budget of
5,024 tasks. Raising it also allows that many calls to be set up at once.

Text messages and Sessions ended directly still arrive on the lossy broadcast.
A connection's end also wakes the call's reader, because core stores every
message that came before it. If the broadcast falls behind, the app signals
every live call, each reads its stored messages, page by page, from the last one
it handled, and a call whose Session is over ends. Messages may then arrive late
but are not lost. This also fixes point 10. The loss is still reported, as
`IngressHealth::observational_loss`, for subscribers of the app's own events;
it no longer makes `admits_new_work` false.

Since step 4, the employee-connected wait reads the operational stream too.

### 6. Cleanup

When a call ends, its task does the following once, in this order:

1. Stop accepting new work for the call.
2. `end_session_bounded`, which hangs up the caller and employee legs within a
   time limit and closes AI, recording and transcription work. If the Session
   had already ended with its connections kept, the legs still up are ended one
   by one.
3. `close_conversation`, `release_closed_conversation`, and delete the
   Conversation's messages from the in-memory store.
4. Remove the call from the registry, return its slot and emit `CallEnded`.

Step 3 needs two things from core. Bounded lifecycle mode must be set before any
adapter is registered; the app sizes it from the call limit (four connections
per call, plus 256 so that excess callers can be refused). And `MessageStore`
has no way to delete a Conversation's messages, so it gains one. An application
that supplies its own message store keeps its history.

Bounded mode also obliges whoever opens a Conversation to release it. The app
therefore turns it on only when it owns the calls. In authoritative mode the
owner opens Conversations itself, and forcing the mode on would make an owner
that never releases them run out of room. `adopt` (step 5) has to settle this.

For the same reason the app turns off core's per-Session vCon capture for the
calls it owns: the records went to an in-memory store that nothing could read or
empty, so it grew with every call.

Core refuses to release a Conversation until its connections are gone, so this
step retries. After 5 seconds the call gives its slot back and keeps retrying
for up to 5 minutes; a SIP peer that never answers a BYE takes 32 seconds.

An RAII guard owns the call's slot, so a cancelled or panicking task still
returns it. If the task stops before cleanup, the guard hands the call to a new
task that does the same cleanup, so the legs are hung up and the Conversation is
released too. A panic inside cleanup itself is not retried: the slot and the
registry entry come back, and core may keep that call's Conversation.

### 7. Employees

`connect_employee` resolves the contact, rings it with a configurable timeout
(`employee_ring_timeout`, 30 seconds by default) and bridges it.

- If it fails, times out or is cancelled, the outbound leg is ended. The leg is
  prepared before it is activated, so the app knows its connection before core
  can report on it. Core's operational stream says when it answers or ends; the
  dispatcher only records that in the leg. A cancelled request hangs up in a
  task bounded to 5 seconds, which a drain waits for.
- A call has one employee at a time. Asking for the same one again returns the
  same leg; another one is refused while the first is connected.
- An employee on an active connection can be on one call at a time; a second
  request returns `AppError::EmployeeBusy`. Ending the call or the leg only
  unbridges that connection. SIP employees are left to their phone, which can
  answer busy itself.
- A directory entry is removed when its connection ends, and an employee's
  newest connection is preferred.
- `ConnectedLeg::ended()` resolves when the employee leaves, with
  `EmployeeLeft`, `HungUp` or `CallEnded`. The caller stays connected and the
  handler decides what happens next. The built-in handler ends a voice-only
  call and keeps a chat open.
- An employee who never answers gives `AppError::EmployeeUnavailable`.
- UCTP (step 5b). `UctpConfig::websocket(bind, validator)` starts a
  `UctpWsAdapter` before the app takes calls, with core answering the peers'
  `conversation.*` requests, each scoped to the Conversations that peer
  created. Its address is `RvoipAppAddresses::uctp`. It needs TLS
  (`UctpConfig::tls`) unless it is bound to loopback; `allow_plaintext()` is
  for TLS that ends in front of the app. Each peer that invites a Session
  goes to the builder's `uctp_role` hook, `Customer` by default. A customer
  is a caller like any other, through the same admission gate, and needs
  `CustomerPolicy` to allow `Transport::Uctp`. An employee, known by its
  principal's subject and allowed by `EmployeePolicy`, is admitted into a
  Session of its own, its desk, and added to the directory as an active
  connection. It is never a call and takes no slot. When it disconnects it
  leaves the directory, and the desk is ended and released. A panicking
  hook or an employee the app does not allow is refused with
  `RejectCause::Employee`. With no UCTP configured nothing of this runs; an
  app with UCTP checks one transport per caller.

### 8. Limits and tenants

- `max_calls(n)` caps concurrent calls. Over the limit, SIP callers get
  `503 Service Unavailable`; other transports get their equivalent.
- A call's tenant comes from the caller's authenticated principal when it has
  one, otherwise from the app's configured tenant (`RvoipAppBuilder::tenant`,
  `"default"` unless set). Existing core quotas then apply: a tenant without
  quotas is limited only by `max_calls`, and a caller over a quota gets `503`
  like one over the limit.

### 9. Events

```rust
#[non_exhaustive]
pub struct AppEvent {
    pub call_id: CallId,
    pub at: DateTime<Utc>,
    pub kind: AppEventKind,          // #[non_exhaustive]
}
```

The kinds are today's events plus `CallEnded { reason, duration }`,
`CallRejected` and `EmployeeLeft`. A rejected call still has a `CallId`. The
stream stays observational and may drop events if a subscriber is slow; the docs
will say so. Per-call logic belongs in `on_call`.

Since step 5c:

- `InboundCallAccepted` is renamed `CallAccepted`; the other kinds keep their
  names and fields.
- `CallRejected { connection_id, cause }` carries a `RejectCause`: `Draining`,
  `CallLimit`, `TenantQuota`, `Transport`, `Router(RejectReason)`,
  `RouterFailed` or `Failed`.
- `EmployeeLeft { employee, reason: LegEndReason }` is emitted once for each
  leg that was connected, after its `CallEstablished`, whatever ended it.
- `CallEnded` is emitted after the call has left the registry and returned its
  slot. `duration` runs from when the app opened the call.

### 10. Authoritative mode

The owner keeps full control of admission. A new `app.adopt(admission, setup)`
lets it hand an accepted caller to the app, which then runs the call like any
other. Owners that do not use it keep their current flow, and the app no longer
opens an unused Conversation for them.

Since step 5c:

- `adopt(admission, CallSetup)` returns the `Call` once the caller is accepted.
  The router is not asked; `CallSetup::assign_to` sets the assignment. The
  call takes a slot under `max_calls`, and the customer transport policy
  applies. Draining, a full app or a forbidden transport turn the caller away
  and return `AppError::CallRefused(cause)`.
- The owner holds the operational stream, so it passes each event to
  `RvoipApp::observe_operational_event`, which costs one map lookup and never
  waits. Without that, an adopted call ends only when its handler returns or
  the app ends it. Interposing on the stream instead would add a channel hop
  to every event for owners that never adopt.
- §6's open question: `AuthoritativeIngressConfig::bounded_lifecycles` (off by
  default) runs core in bounded mode, sized from `max_calls`, and adopted
  calls are then released like the app's own. Off, core keeps every
  Conversation, as it does for the owner's own, and the app skips the release.

### 11. Shutdown

- `drain` stops new calls and leaves current ones running.
- `drain_for_shutdown` ends every call through the cleanup above.
- `DrainOutcome` gains `calls_remaining`. Since step 5c, `drain` reports the
  calls it leaves running, and `drain_for_shutdown` waits within its budget
  until every call has been released; `completed` is false otherwise.
- `drain` used to call core's terminal `drain_connection_lifecycle_tasks`,
  which stops core reading adapter events. The calls it meant to leave
  running then lost their messages, DTMF and employee answers, and their
  ends unless the adapter fell back to its lifecycle sink, so core never
  released them. `drain` now only stops new calls and waits for the app's
  own hang-ups. `drain_for_shutdown` ends the Sessions, waits for every call
  to be released while core still reads adapter events, and drains core's
  lifecycle tasks last.
- Dropping the last `RvoipApp` stops the dispatcher and cancels its calls.
  Since step 5c: dropping it aborts the app's event loops and its static HTTP
  server, which also stops reading core's admission gate, so core refuses new
  callers. Every call ends as `CallEndReason::AppStopped` and its own task
  cleans it up as usual; a call still being opened stops itself. Once the
  last call is released nothing of the app is left. Drop never waits.
- A UCTP listener (step 5b). `drain` closes its port; connected peers stay,
  and an invite from one of them is refused like any new caller.
  `drain_for_shutdown` ends the employees' desks with the other Sessions,
  waits for them to be released, then stops the listener and every peer
  within what is left of the budget. Dropping the app stops the listener
  and closes the desks without waiting.

## Migration from 0.5

| 0.5 | 0.6 |
|---|---|
| `AppEvent::InboundCallAccepted { connection_id, .. }` | `.on_call(\|call\| ..)`, or `AppEventKind::CallAccepted` |
| `match event { AppEvent::X { .. } }` | `match event.kind { AppEventKind::X { .. }, _ => {} }` |
| `ConversationContext` in `on_message` | `Call` |
| `ctx.reply(from, text)` | `call.send_text(text)`; `from` was ignored |
| `ctx.escalate_to_voice()` | `call.connect_employee(name)` |
| `app.escalate_assigned_voice()` | `app.call(&id)` then `connect_employee` |
| `.assignment(policy)` required | `.router(policy)`, optional |
| `BridgeEvidence` | `ConnectedLeg`, with the same IDs |

## Cost

- **Per packet or frame:** nothing. The app is not on the media path.
- **Per call:** one task, one registry entry, one page of unread messages at
  most, one Conversation and one Session.
- **Per core event:** one map lookup.
- **Without `rvoip::app`:** nothing. No core or adapter hot path changes.

## Tests

- Two callers: each gets only its own replies.
- Call, hang up, call again, 1,000 times: every call is accepted, and the
  registry, Conversations and Sessions return to zero.
- 200 concurrent SIP calls, mixed with WebRTC where the runner allows it.
- One handler that never finishes does not delay another call.
- More than 50 messages in one call all reach the handler.
- A handler that errors, panics or outlives the caller is cleaned up.
- Caller cancels at each admission step; employee never answers; employee hangs
  up first.
- At the limit, the next call gets `503`, and a slot frees when a call ends.
- Dropped broadcast events do not leak a call or lose a message.
- Drain during admission and during an active bridge.

## Delivery

Each step is one reviewable pull request.

1. Registry, `Call`, admission and cleanup, including bounded lifecycles.
2. `on_call`, per-call tasks and the built-in `on_message` handler.
3. Lossless lifecycle events and limits.
4. `connect_employee`, `ConnectedLeg` and directory fixes.
5. New events, `CallRouter`, `adopt`, and drain, in three parts: 5a the
   router, optional assignment and the directory; 5b the UCTP listener
   (#113); 5c the new events, `adopt` and `calls_remaining`.
6. Examples, migration guide and the concurrent-call tests in CI.

## To check before coding

- **Bounded lifecycle mode with real adapters.** Done. Tests run
  inbound SIP, outbound SIP, inbound WebRTC and an attached Vapi agent in this
  mode, and core holds nothing once the calls end.
- **Closing while a message is being stored.** Done. Messages are deleted only
  after core has released the Conversation, and each writer looks for the
  Conversation again after its write and deletes the one message it wrote if it
  is gone. Releasing a Conversation alone never deletes earlier messages.
  Neither check adds work to a path that does not store messages.
- **Event volume.** The operational stream also carries media activity and
  quality. Measured in step 3 with 1,000 bridged SIP calls, audio on every
  leg and callers, employees and app in one process
  (`a_thousand_bridged_calls_on_the_operational_stream`): about 2,000
  media-activity events a second, at most 3,001 core lifecycle tasks, and the
  stream stayed healthy. On 16 CPUs the app read each event within 108 ms; on
  one CPU, which the test itself saturates, within 0.7 to 1.0 seconds, against
  a queue that holds about two seconds of these events.

## Decisions (accepted 2026-12-16)

| Question | Decision |
|---|---|
| Default call limit? | 1,000, so an unconfigured app is bounded. |
| Does the call end when `on_call` returns? | Yes. It makes ownership obvious and prevents leaks. |
| What happens to the caller when the employee hangs up? | Stay connected and let the handler decide. The built-in handler ends voice-only calls and keeps chat open. |
| Keep `on_message`? | Yes, as a shortcut. |
| Do repeat callers reuse a Conversation? | Not in 0.6. One per call; add a router option later. |
