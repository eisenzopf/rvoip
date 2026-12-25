# rvoip 0.6.0 Release Notes

<!-- hand-written:summary:start -->
rvoip 0.6.0 makes `RvoipApp` ready to run many calls at once and gives AI agents a full place on the call. Each caller gets its own `Call`, handled in its own task. An AI agent keeps its own state, can call tools while it speaks, learns what the caller did not hear, and can say goodbye and hang up. Ending a Session now hangs up its calls, and a rejected SIP call comes back as a typed error.

This release has breaking changes. Start with [Migrating from rvoip 0.5 to 0.6.0](https://github.com/eisenzopf/rvoip/blob/main/docs/MIGRATING_0.6.md), which shows the code before and after and ends with an upgrade checklist.

The workspace publishes all 50 public crates together; the Rust requirement is 1.95.
<!-- hand-written:summary:end -->

## Highlights

<!-- hand-written:highlights:start -->
- One `Call` per caller: `RvoipApp` runs up to 1,000 calls at a time by default, and `.on_call(..)` handles a whole call in one async function. A slow or panicking handler no longer affects other calls.
- Employees and routing: `Call::connect_employee(name)` brings an employee onto the call, and the caller stays when the employee leaves. A `CallRouter` decides whether to take each caller and who the call is assigned to.
- AI agents: one `DialogSession` per call replaces `DialogManager`. Agents can call tools, follow partial speech results, learn how much of a reply was heard, and hang up after a goodbye.
- Ending calls: `Orchestrator::end_session` hangs up every call of the Session and reports how each one ended.
- App lifecycle: events name their call, `RvoipApp::adopt` takes over calls that your own code admitted, `drain` leaves current calls working for a rolling deploy, and dropping the app stops it.
- UCTP: `RvoipApp` starts a real UCTP listener over WebSocket, and UCTP peers see and close only the Conversations they created.
- SIP errors: a call the far end rejects is `SessionError::CallRejected`, with the status code.
- Recordings: `RecordingComplete` names the vCon of its Session.
<!-- hand-written:highlights:end -->

Each change is listed under "Changes in this release" below.

## Release checks

This release uses the full `release-minor` profile. It runs the workspace unit,
integration, regression, example and doc tests; formatting, Clippy,
feature-bundle builds and package inventory checks; fuzz and dependency checks;
load tests and one-hour and two-hour soaks; interoperability runs against
external PBXs, proxies and test tools; and the RFC 7502 benchmark
confirmation. Final crate archives are built and verified once by the protected
publisher. Signed evidence binds the complete selected gate set to the
qualified source commit. See the qualification record below and the GitHub
release attachments for commands, results, and fresh/reused evidence.

## Performance evaluation

These results come from the candidate's protected qualification run, on the
machines and with the workloads recorded in its evidence:

| Test | Result |
| --- | --- |
| Call setup with real media, 2,000 CPS target, three runs | 65,000 of 65,000 calls succeeded in each run; the achieved rate averaged 1,857 CPS; setup latency p99 was 2.4 to 2.7 ms |
| One-hour soak, 30 calls at a time | 587 of 587 calls succeeded; nothing retained after the drain; memory growth 9.9 MB per hour against a limit of 15 |
| Two-hour soak, 500 calls at a time, caller and receiver in separate processes | 19,655 of 19,655 calls succeeded; nothing retained after the drain; receiver memory growth 5.5 MB per hour against a limit of 15 |
| High-density media burst, 160 CPS | every call succeeded; nothing retained after the drain |

The release qualification also requires the RFC 7502 confirmation of the
recorded session establishment rates on the pinned testbed. The signed
qualification artifact is the authority for every measured result, and the
GitHub release links it. General-user 10,000 CPS full-media capability remains
outside this release's claims.

## Interoperability

The candidate passed the external interoperability matrix:

- Asterisk and FreeSWITCH, including session timers.
- Jambonz OSS 0.9.15 over UDP with plain RTP: `Endpoint`, `StreamPeer` and
  `CallbackPeer`, PCMU/PCMA audio, DTMF, CANCEL, and transfer. G.729, AMR,
  TLS/SRTP, WebRTC and PSTN are outside the Jambonz profile. The transfer
  `Referred-By` header remains optional.
- Kamailio and OpenSIPS over UDP, TCP and TLS, with rvoip before and after the
  proxy.
- SIPp, libsrtp, and AMR-NB and AMR-WB rate changes over UDP and TLS.

The qualification does not place calls through live AI voice or speech
providers.

## Compatibility

<!-- hand-written:compatibility:start -->
0.6.0 is not source-compatible with 0.5.x. The [migration guide](https://github.com/eisenzopf/rvoip/blob/main/docs/MIGRATING_0.6.md) covers every breaking change; where an entry below describes an API that a later entry replaced, the guide has the final form.

These changes alter behaviour even where code still compiles:

- `Orchestrator::end_session` hangs up the Session's calls. Use `end_session_keep_connections` to keep them up. (#679)
- `RvoipApp` accepts at most 1,000 calls at a time unless `.max_calls(n)` is set. Outside authoritative mode it deletes a call's history when the call ends and records no vCon for it. (#667)
- Without a router, `RvoipApp` assigns no employee to a call; before, it picked one. (#685)
- An employee's phone rings for 30 seconds instead of 10. (#682)
- Dropping an `RvoipApp` ends its calls. Keep it alive for as long as it should take calls. (#686)
- An AI dialog call that takes longer than 30 seconds ends the attachment as `TimedOut`, and an agent the application detaches ends as `Cancelled` instead of `Ended`. (#666, #669)
- `rvoip-amazon-a2a` can no longer be registered on an `RvoipApp` that runs its own calls. Register it on its own `Orchestrator`. (#680)
- UCTP peers no longer see Conversations that other peers created. `ConversationVisibility::Tenant` opens them to peers with the same issuer and tenant. (#683)
- Callers admitted by a trusted address range are reported as `TrustedNetwork` instead of `ApiKey`. (#688)
<!-- hand-written:compatibility:end -->

Applications upgrading from 0.4.x must also follow the breaking-change
migrations in the historical 0.5.0 changelog.

<!-- generated:changes:start -->
## Changes in this release

### Breaking changes summary

- AI agents attached with `attach_ai` get one `DialogSession` per call, which keeps
  its own state, can greet the caller from `start`, and is closed exactly once,
  however the attachment ends. `DialogManager` and `register_dialog_manager` are
  removed. To migrate:

  - Implement `DialogProvider`, whose `open` returns a `DialogSession`, and move
    `turn` and `on_input` to the session, where they take `&mut self`.
    `supports_input` stays on the provider. State kept in a map by stream or
    Connection becomes fields on the session. An agent without state can be
    `dialog_fn(|transcript| async move { .. })`.
  - Replace `register_dialog_manager` with `register_dialog_provider`.
  - Replace `attach_ai(id, "name", config)` with
    `attach_ai(id, AiAttachOptions::new("name"))`. The `"asr"`, `"tts"` and
    `"dialog"` map entries become `with_asr`, `with_tts` and `with_dialog`. Other
    values for the agent go in `with_metadata` and arrive in `DialogContext`.
    `Command::AttachAi` carries the same options.
  - Add a wildcard arm when matching `DialogAction`, which is now
    `#[non_exhaustive]`.
  - With the harness `test-reference` feature, `ReferenceDialogManager` is now
    `ReferenceDialogProvider`.

  A dialog call that takes longer than 30 seconds now ends the attachment as
  `AiTerminalOutcome::TimedOut`. Set another limit with
  `AiAttachOptions::with_dialog_timeout`. `AiTerminalOutcome` and
  `AiTerminalFailure` moved to `rvoip-core-traits`; the `rvoip-core` paths still
  work.

  An agent that panics now ends its attachment as `Failed(Provider)`; before, it was
  reported as `Ended`. (#666)
- `rvoip::app` handles many callers at once. Each caller now gets its own `Call`,
  with its own Conversation, Session and cleanup. Before, all callers shared one
  Session: once the first caller hung up nobody else could be connected, two
  callers could get each other's replies, and a conversation stopped seeing new
  messages after its first 50.

  To migrate:

  - `on_message` receives a `Call` instead of a `ConversationContext`. Replace
    `ctx.reply(from, text)` with `call.send_text(text)`; `from` was ignored.
    `assigned_employee()` is on `Call` too, `connect_employee(name)` replaces
    `escalate_to_voice()`, and `conversation_id()` now returns a reference.
  - Replace `app.escalate_assigned_voice()` with `call.connect_employee(name)` on
    the call you mean. Find it with `app.calls()` or `app.call(&id)`.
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
  that it never used. (#667)
- AI dialog sessions learn what the caller did not hear, and can follow speech
  before it is final:

  - `DialogSession::reply_interrupted` receives the text of a reply the caller cut
    off and how many milliseconds of its audio were sent: 0 when the caller cut it
    off before any of it was sent. It is called once, and not for a reply that
    finished.
  - `AiAttachOptions::with_partial_results(true)` asks the ASR provider for partial
    results and passes them to `DialogSession::on_partial`. It is off by default.
    A slow handler sees the latest partial result next, not a backlog.
  - `AiAttachOptions::with_agent_version` sets a version that `Event::AiAttached`
    reports, together with the Participant the agent joined as.

  To migrate:

  - An attachment the application detaches now ends as
    `AiTerminalOutcome::Cancelled` (`"cancelled"` in the cross-crate event) instead
    of `Ended`. Code that treats every outcome except `Ended` as a failure must
    accept `Cancelled`. A hangup or a drain still reports `Ended`.
  - `Event::AiAttached` gained fields and is `#[non_exhaustive]`: add `..` when
    matching it. `RvoipCoreCrossCrateEvent::AiAttached` gained the same
    `participant_id` and `agent_version` fields; add them where you build one, and
    `..` where you match one. (#669)
- AI agents attached with `attach_ai` can ask for tools. A `DialogSession` returns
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
  inside `turn` keep working. (#672)
- Ending a Session now hangs up its calls. `Orchestrator::end_session`, and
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
  `CallEndReason::SessionEnded`, as before, although its caller is now hung up. (#679)
- `RvoipApp` no longer loses a hangup when it falls behind. When the app runs the
  calls, it now takes each caller from core's inbound admission gate and learns
  that a caller left from core's operational event stream, both of which are
  lossless. Authoritative mode is unchanged. What changes, and how to migrate:

  - Every adapter registered on an app that runs its own calls must support
    core's fail-closed inbound admission, which means `lifecycle_capabilities()`
    returns `AdapterLifecycleCapabilities::FAIL_CLOSED_INBOUND`: authoritative
    liveness, an atomic inbound handoff and a terminal fallback. The SIP and
    WebRTC adapters the app starts already do. `Orchestrator::register` on
    `app.orchestrator()` now fails for any other adapter, and the error
    (`FAIL_CLOSED_INBOUND_REQUIRED`) names what it must declare. For your own
    adapter: return that constant, keep `is_connection_live` exact, deliver
    terminal events through the sink given to `install_lifecycle_sink` when the
    event queue cannot take them, and publish an inbound connection before any
    other event for it.
  - `rvoip-amazon-a2a` does not have the atomic inbound handoff (its WebSocket
    server publishes `InboundConnection` as an ordinary event), so it can no
    longer be registered on an app that runs its own calls. Register it on an
    `Orchestrator` of its own until the adapter gains the handoff.
  - `IngressHealth::admits_new_work` now turns false only when core's
    operational stream is lost. A lagging event broadcast used to turn it false
    too; that is now `IngressHealth::observational_loss`, a new field. The app's
    calls lose nothing in that case, because they read their messages again from
    the stored history, so a readiness probe should no longer fail on it. Read
    `observational_loss` if you rely on `subscribe_events` seeing every event.
  - A call that fails is reported with fixed text from core's classification,
    for example `EndReason::Failed { detail: "SIP 486" }`, never with what the
    peer or adapter sent.
  - The app raises core's `max_concurrent_setups` to at least the call limit
    plus 256 and never lowers it. That keeps room for core's per-connection
    media watchers at the call limit, and also allows that many calls to be set
    up at the same moment.

  Calls now have a tenant. A call belongs to its caller's authenticated tenant
  when it has one, and otherwise to the app's tenant, set with
  `RvoipAppBuilder::tenant` (`"default"` unless set; a blank one fails `build`).
  It used to be a random ID per process. Core's tenant quotas, set with
  `Orchestrator::set_tenant_quotas`, therefore apply. A tenant without quotas is
  limited only by `max_calls`, and a caller over a quota gets
  `503 Service Unavailable` like one over the limit. (#680)
- `RvoipApp` connects a caller to any employee by name with
  `Call::connect_employee(name)`, which returns a `ConnectedLeg`. An employee who
  never answers no longer keeps ringing, and the caller stays on the call when the
  employee leaves. What changes, and how to migrate:

  - `ConversationContext::escalate_to_voice()` is removed. Call `call.connect_employee(name)`,
    for example with the assigned employee. `BridgeEvidence` is removed too:
    `ConnectedLeg` has the same IDs as methods (`bridge_id()`,
    `customer_connection()`, `employee_connection()`, `route()`), and
    `AppEvent::CallEstablished` carries `leg` instead of `evidence`.
  - `connect_employee` does not text the caller. The built-in handler (an app
    without `on_call`) still says "Voice bridge established with the assigned
    employee."
  - A SIP employee rings for 30 seconds before the app gives up, instead of 10.
    Set `RvoipAppBuilder::employee_ring_timeout` to keep 10. When the employee
    does not answer, the caller leaves, or the `connect_employee` future is
    dropped, the ringing now stops.
  - An employee who does not answer, declines, or cannot be called gives the new
    `AppError::EmployeeUnavailable` instead of `AppError::Policy`. Add a wildcard
    arm when matching `AppError`.
  - A call has one employee at a time: asking for the same employee again returns
    the same leg, and asking for another while one is connected returns
    `AppError::Policy`.
  - An employee reached through `register_employee_connection` (WebRTC or UCTP)
    is on one call at a time; another call gets the new `AppError::EmployeeBusy`.
    Ending the call or the leg only unbridges that connection. When the
    connection ends it leaves the directory, and an employee's newest connection
    is preferred over older ones.
  - `ConnectedLeg::ended()` resolves with a `LegEndReason` (`EmployeeLeft`,
    `HungUp` or `CallEnded`), and `ConnectedLeg::hang_up()` takes the employee off
    the call. The built-in handler ends a SIP caller's call when the employee
    leaves, and tells a WebRTC chat caller instead.

  The wait for the employee to answer now reads core's lossless operational
  event stream, so a lagging event broadcast can no longer delay or lose it. (#682)
- UCTP conversation operations are scoped to the peer that created them. A
  Conversation opened by `conversation.create` belongs to the peer's
  authenticated principal and carries the principal's tenant.
  `conversation.list` returns only the peer's own Conversations, and
  `conversation.close`, or a `conversation.create` naming an existing `cid`,
  acts only on them. Any other `cid` is answered `error 404 not-found
  unknown-cid`, and a `tenant_id` other than the principal's own is answered
  `error 403 auth tenant-mismatch`. The QUIC, WebSocket and WebTransport
  adapters apply this with no configuration.

  To migrate:

  - `rvoip_uctp::conversation_ops::consume_conversation_event` takes a
    `ConversationRequester` as its second argument. Build it with
    `ConversationRequester::new(principal)` from the peer's
    `UctpCoordinator::authenticated_principal()`; call
    `is_conversation_command` first to look the principal up only for
    conversation commands.
  - Clients should send an empty `tenant_id`, or their own tenant, in
    `conversation.create`. A principal without a tenant keeps the earlier
    behaviour.
  - To let peers reach every Conversation of their own issuer and tenant, call
    `set_conversation_visibility(&orchestrator, ConversationVisibility::Tenant)`.
  - Conversations the application opens through the `Orchestrator` belong to no
    peer. A WebSocket `ConversationCreateHook` that returns a `cid` still lets
    the peer join that Conversation; a custom adapter does the same with
    `ConversationRequester::with_app_chosen_cid`.
  - `UctpError` is now `#[non_exhaustive]` and gains `NotFound` and `Forbidden`.
    Add a wildcard arm to exhaustive matches. (#683)
- `RvoipApp` asks a `CallRouter` whether to take each caller and who the call is
  assigned to, assignment is optional, and the employee directory can be
  replaced. What changes, and how to migrate:

  - `RvoipAppBuilder::assignment` is removed. Pass the same policy to
    `RvoipAppBuilder::router`: `.router(AssignmentPolicy::fixed("alice"))`.
    `AssignmentPolicy` is the built-in `CallRouter` and is now
    `#[non_exhaustive]`.
  - Assignment is optional. Without a router the app takes every caller its
    limits allow and assigns none; before, it picked one of the named employees
    when no assignment was set. Add `.router(AssignmentPolicy::fixed(name))` to
    keep a fixed assignment.
  - `Call::assigned_employee()` returns `Option<String>` instead of `&str`, and
    `AppEvent::ConversationStarted::assigned_employee` is an `Option<String>`.
    `AssignmentChanged` is emitted only when a call has an assignment. The new
    `Call::assign(employee)` changes it and emits `AssignmentChanged`.
  - The built-in handler answers the escalation command with "No employee is
    available." when the call has no assignment.
  - A custom router implements `CallRouter::route(&IncomingCall) ->
    CallDecision`: `Accept { assign_to }` or `Reject(RejectReason)`, where
    `RejectReason` is `Busy` (SIP 486), `Unavailable` (503), `Forbidden` (403) or
    `NotFound` (404). It runs in the caller's own task with
    `RvoipAppBuilder::router_timeout` (5 seconds by default); a router that runs
    out of time, panics, or assigns an employee the app does not allow turns the
    caller away with 503. An app without a router does no extra work per call.
  - `RvoipAppBuilder::directory` replaces the built-in employee directory with an
    `EmployeeDirectory`. The app tells it each contact it learns and each
    connection that ends. `VoiceRoutingPolicy::transports()` lists the preferred
    order. (#685)
- `RvoipApp` events name their call, an authoritative owner can hand callers to
  the app with `RvoipApp::adopt`, and drains count calls. What changes, and how
  to migrate:

  - `AppEvent` is a struct, `{ call_id, at, kind }`, and the old variants are the
    `#[non_exhaustive]` enum `AppEventKind`. Match on `event.kind` with a
    wildcard arm. `InboundCallAccepted` is renamed `CallAccepted`; the other
    kinds keep their names and fields.
  - New kinds: `CallRejected { connection_id, cause: RejectCause }` for each
    caller the app turns away, `EmployeeLeft { employee, reason }` when a
    connected employee's leg ends, and `CallEnded { reason, duration }` once the
    app has released a call.
  - `RvoipApp::adopt(admission, CallSetup)` runs a caller from the authoritative
    admission gate as an app call, and returns it once accepted. Pass each event
    from the authoritative operational stream to
    `RvoipApp::observe_operational_event` so adopted calls end when their caller
    leaves. Do not accept or reject an adopted ticket yourself; a caller the app
    cannot take gives `AppError::CallRefused`.
  - `AuthoritativeIngressConfig` gains `bounded_lifecycles` (off by default,
    `with_bounded_lifecycles()` turns it on) so that adopted calls are released.
    A struct literal of the config must add the field.
  - `DrainOutcome::calls_remaining` reports the calls a drain left.
    `drain_for_shutdown` now waits within its budget until every call is
    released, and reports `completed: false` if one is left. (#686)
- A principal admitted by network location now says so.
  `AuthenticationMethod` gains `TrustedNetwork` (`"trusted-network"`), and
  `AuthenticatedPrincipal` gains `trusted_network: Option<IpNet>`, the configured
  address range the request came from. A SIP listener's
  `with_trusted_cidr` principal, including the app's `SipConfig::trusted_trunk`,
  is now reported with method `TrustedNetwork` and its range, in the same way
  `with_verified_mtls_peer` reports `MutualTls`. Its assurance is unchanged, and
  the range is not part of `ownership_key`, so ownership checks behave as before.

  To migrate:

  - Add `trusted_network: None` to every `AuthenticatedPrincipal { .. }`
    literal, or start from `AuthenticatedPrincipal::anonymous()`.
  - `AuthenticationMethod` is now `#[non_exhaustive]`: add a wildcard arm to
    exhaustive matches.
  - Code that recognized a trusted-trunk caller by method `ApiKey` should check
    for `TrustedNetwork` instead.
  - `IpNet` is re-exported as `rvoip_core_traits::identity::IpNet`. (#688)
- `RvoipApp` starts a real UCTP listener over WebSocket.
  `UctpConfig::websocket(bind, validator)` replaces the placeholder
  `UctpConfig::bind`, whose `build()` always failed. Peers authenticate with a
  bearer token, and core answers their `conversation.*` requests, each scoped to
  the Conversations that peer created. The address is the new
  `RvoipAppAddresses::uctp`, and `RvoipApp::uctp_adapter` returns the adapter.
  The listener needs TLS (`UctpConfig::tls`) unless it is bound to loopback;
  `UctpConfig::allow_plaintext()` is for TLS that ends in front of the app. A
  UCTP customer goes through the same admission as SIP and WebRTC callers. The
  new `RvoipAppBuilder::uctp_role` hook makes a peer an employee, `Customer` by
  default: an employee is added to the directory, can be bridged into calls, and
  never becomes a call. `drain` closes the port; `drain_for_shutdown` and
  dropping the app disconnect every peer. Nothing of this runs unless UCTP is
  configured.

  How to migrate: replace `UctpConfig::bind(addr)` with
  `UctpConfig::websocket(addr, validator)`, add `.tls(config)` or
  `.allow_plaintext()` for an address that is not loopback, and allow
  `Transport::Uctp` in `CustomerPolicy` for UCTP customers.
  `AppError::UnsupportedTransport` is removed and `AppError::Uctp` added;
  `RejectCause` gains `Employee`, so a `match` needs a wildcard arm. A struct
  literal of `RvoipAppAddresses` needs the `uctp` field. See
  docs/MIGRATING_0.6.md, "A UCTP listener in the app". (#689)
- `RecordingComplete.vcon_ref` is filled in. A recording that is part of a
  Session carries `VconRef::Local { uuid }`, the uuid of the Session's vCon,
  fixed when the recording starts. It is a reference, not a finished vCon: the
  vCon is written when the Session ends, so it may not exist yet, and it may
  never exist if the vCon store write fails (`VconFailed`) or the process stops
  first. `vcon_ref` is `None` when the `vcon` feature or
  `Config::capture_session_vcon` is off, and for a recording outside a Session.
  `VconReady` and `RecordingVconLinked` gain the same `uuid` once the vCon is
  stored, and `VconStore::get_by_uuid` looks a stored vCon up by it. The
  cross-crate events carry it as `vcon_uuid`.

  `RecordingSink::try_write_now` is now the required per-frame method and
  `write` the fallback for frames it hands back. `VecRecordingSink` reports
  `duration_ms` (20 ms per frame on its busiest stream) instead of 0.

  To migrate:

  - Match `VconReady` and `RecordingVconLinked` with `..`; both are now
    `#[non_exhaustive]`, and the cross-crate `RecordingComplete`, `VconReady`
    and `RecordingVconLinked` gain `vcon_uuid`.
  - A `RecordingSink` implements `try_write_now`. A sink that can only write by
    waiting returns `RecordingWrite::Pending(frame)`, which keeps the old
    behaviour; one that can take a frame into memory it owns returns
    `RecordingWrite::Done(..)`.
  - `RecordingArtifact` is `#[non_exhaustive]`: build it with
    `RecordingArtifact::new(url)` and `with_bytes_written`, `with_duration_ms`
    and `with_content_hash`.
  - `VconStore::get_by_uuid` has a default that finds nothing; a store that can
    look vCons up by uuid overrides it. `MemoryVconStore` and the Postgres store
    do. (#690)
- The identifier types in `rvoip_core::ids` that had a public field
  (`SessionId`, `TenantId`, `ParticipantId`, `MessageId` and the rest) now keep
  it private, like `ConnectionId` and `ConversationId` already did. Their text,
  `Display`, the redacted `Debug`, equality, ordering, hashing and the serde form
  are unchanged.

  How to migrate: read an ID's text with `as_str()` instead of `.0`, and build
  one with `from_string(text)` instead of `SessionId(text)`. (#691)
- A call the far end rejects with a final response from 300 to 699 now comes
  back from every call wait as `SessionError::CallRejected { rejection }`,
  instead of an `Other` error with redacted text. This covers
  `Endpoint::call_and_wait`, the `SessionHandle` waits (`wait_for_answered`,
  `wait_for_progress`, `wait_for_negotiated_media`, `wait_for_media_security`)
  and the `StreamPeer` waits (`wait_for_answered`, `wait_for_progress`). Its
  text is the status code and its standard reason phrase, such as
  `call rejected: 486 Busy Here`; the phrase the far end sent is never shown.
  Other final codes, and a call that ended or was cancelled before the wait
  finished, are still reported as `Other`: they are not typed in this release.

  `SessionError` and sip-dialog's `ApiError` are now `#[non_exhaustive]`.

  How to migrate:

  - `SessionError::call_rejection()` keeps working. Code that matched the old
    `Other` text for a rejection matches `SessionError::CallRejected { rejection, .. }`
    instead.
  - Add a wildcard arm to every exhaustive `match` on `SessionError` or
    `ApiError`. (#693)
- Dropping an `RvoipApp` stops it. Its event loops and static HTTP server end,
  core refuses new callers, and every call ends as the new
  `CallEndReason::AppStopped`, hangs up its legs and is released. Before, a
  dropped app kept running in the background and its calls with it.

  How to migrate: keep the `RvoipApp` alive for as long as it should take calls,
  for example in an `Arc` shared by your tasks. `CallEndReason` gains the
  `AppStopped` variant; a `match` on it needs a wildcard arm, as it is
  `#[non_exhaustive]`. (#686)
- `RvoipApp::drain` leaves the calls in progress fully working, as a rolling
  deploy needs. It used to stop core's adapter event handling, so a drained
  app's calls lost their messages, DTMF and employee answers, and core could
  keep their connections and Conversations after they ended.
  `drain_for_shutdown` now waits for every call to be released before it stops
  core's connection handling, so a drain followed by `drain_for_shutdown`
  releases everything.

  How to migrate: `drain` no longer makes the runtime refuse new adapters and
  connection-side work. If you relied on that, call `drain_for_shutdown`.
  `DrainOutcome::remaining_tasks` from `drain` now counts only the app's own
  background hang-ups. (#686)

### Added

- `MessageStore::delete_conversation` and
  `Orchestrator::delete_conversation_messages` delete a Conversation's messages
  after it has been released. A message that is still being stored at that moment
  cannot bring them back: core takes back that one message through the new
  `MessageStore::delete_message`, and the send fails with `ConversationNotFound`.

  Releasing a Conversation never deletes its earlier messages; only calling
  `delete_conversation_messages` does. Existing stores keep compiling and keep
  everything until they implement the two methods. (#667)
- In-process AI agents can call tools, with the same `ToolExecutor`, limits,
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
  waited for its time limit. (#673)
- `RvoipApp` can handle a whole call in one place: `.on_call(|call| async move { .. })`.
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
  hung up and `connect_employee` fails with `AppError::CallEnded`. Before, the
  escalation command held up the app until the ringing stopped. (#674)
- An AI agent attached with `attach_ai` can say goodbye and hang up. A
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
  call up. (#681)

### Fixed

- The customer-escalation example (12) chats and calls again. Its page and
  `--auto-proof` client now use one `rvoip-messages` DataChannel with the
  `rvoip.data.v1` subprotocol for both directions. They still expected plain-text
  replies on `rvoip-chat`, which rvoip stopped sending when `rvoip.data.v1`
  framing was introduced. The wire format did not change; `WebRtcConfig` now
  documents what an app chat client has to do.

  The example also enables `rvoip`'s `opus` feature. Without it the bridge between
  a WebRTC caller and a SIP employee is refused. Its media proof now listens while
  the employee speaks, instead of judging the few frames left in the queue after.

  `RvoipApp` now emits `AppEvent::CallFailed` when the employee cannot be dialled
  or bridged. Before, only a missing or unregistered contact was reported. The
  `reason` is now the text of the error that `connect_employee` returns. (#670)
- The Vapi voice-agent example (14) enables `rvoip`'s `opus` feature. Without it
  the bridge between a WebRTC caller who speaks Opus and the Vapi agent is refused. (#674)
- A message that arrives just before the sender hangs up is now delivered. If core
  was still busy with earlier events when the connection ended, for example because
  the message store was slow, it dropped messages it had already received. This
  affected chat over WebRTC and in-dialog SIP MESSAGE, and also the result of a
  transfer followed directly by a BYE. They are now reported before
  `Event::ConnectionEnded`. Events for a connection that core has already ended
  are still refused.

  Two cases remain. An adapter holds at most 256 waiting events and drops new
  messages when that queue is full. And a WebRTC caller's hangup travels on
  another connection than its chat, so it can overtake a message that is still on
  the way; a client should let the chat channel drain before it hangs up. (#678)
- Outgoing SIP calls that continue ringing past the failover retention deadline can now receive a late answer and complete the dialog. (#687)

### Documentation

- The AI harness example (11) is now an agent on a live call: it remembers the
  call, runs a tool while it speaks, and handles being interrupted and a keypress.
  It needs no accounts or keys, and checks itself.

  `docs/MIGRATING_0.6.md` shows the AI agent changes with code from before and
  after. (#675)
<!-- generated:changes:end -->

<!-- generated:qualification:start -->
## Qualification record

The release candidate `cd310502f76c6b49fddad0a01747f71f8d60b07a` passed the protected `remote-release` qualification ([workflow run](https://github.com/eisenzopf/rvoip/actions/runs/51689659387)): 222 of 222 gates (222 run fresh, 0 reused by exact inputs), including the complete crate matrix, feature bundles, CodeQL policy, Asterisk, FreeSWITCH, Jambonz OSS, Kamailio, OpenSIPS, SIPp, strict-UA, security, performance, resiliency, soak, regression and cleanup gates.

Jambonz OSS was tested at the pinned `0.9.15` release line.

`0.6.0` is that candidate plus the version bump. Its requalification reuses these receipts through version-normalized input digests and reruns only the bookkeeping gates; the protected Release Publish workflow accepts only that requalification, bound to the exact release commit, and the `v0.6.0` tag identifies it. The run's Performance evaluation report is attached to the GitHub release.
<!-- generated:qualification:end -->
