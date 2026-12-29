# Changelog

## Unreleased

## 0.6.3 — 2026-12-29

### Fixed

- A SIP application can now limit a call to the addresses of its carrier with
  `Config::dialog_peers`. Requests from other sources are refused, and a peer can
  no longer direct our requests or audio to an internal machine. The setting is
  off by default. List the carrier's networks before you turn it on. (#725)

- A WebRTC audio packet with an empty payload no longer reaches transcription or
  AI attachments as an audio frame. Before, a provider that rejected an empty
  frame stopped the transcription with a generic push failure, about every five
  seconds on a Chromium leg. (#729)

- Parsing a `WWW-Authenticate` header with a folded line no longer keeps a copy
  of the value in memory for the life of the process. (#733)

- A SIP message with a host name that ends in two dots is now refused with a
  parse error instead of a panic in the parser. (#736)

- A transcription no longer loses its final text when it stops, the call hangs up or the audio ends. A provider that hangs while opening a stream no longer blocks starting or draining a transcription, and a stream that opens late is closed. Empty audio frames are no longer sent to the transcription provider. In a per-member Session transcription, one member's ended audio now stops only that member's transcript. (#738)

- Reading the expiry or preference of a contact, as for every answer to a
  REGISTER, no longer keeps memory for the life of the process. (#739)

## 0.6.2 — 2026-12-28

### Fixed

- A phone that is picked up seconds after its dial was cancelled now gets the
  ACK and the BYE that end the call. Before, `SipAdapter` forgot a cancelled
  dial after two seconds, and the person who picked up heard silence until the
  phone gave up. (#710)

- The 2xx to a session refresh by re-INVITE is now ACKed as soon as it arrives.
  Before, only a repeated 2xx was ACKed, so a peer could wait for the ACK and
  hang up a healthy call. (#711)

- An SDP offer with the connection address 0.0.0.0 now puts the call on hold, as
  older phones mean it (RFC 3264 section 8.4). Before, it was answered with
  `sendrecv`. An offer with ICE is not a hold: there, 0.0.0.0 with port 9 means
  that the address is not known yet, and ICE now goes on even when the offer also
  lists candidates (RFC 8839 section 4.2.5). (#712)

- `write_rtcp` on a received WebRTC track now returns `ErrBufferFull` when its
  queue is full and `ErrClosedPipe` when the connection has ended. Before, both
  were `Error::Other` with a debug string. (#720)

- Starting a recording no longer holds the Session while it waits for its
  Conversation. Under load, this could stop the recording, a closing Conversation
  and everybody joining the call for good. (#721)

- A closed WebRTC peer connection is now freed once the application drops its
  handles. Before, each one stayed in memory until the process ended. (#722)

- A lost audio packet no longer changes the frame size that later losses are
  filled with. A loss between two packets with the same timestamp at the start
  of a stream no longer stops its playout. (#726)

- A 422 Session Interval Too Small that demands more than one day between
  session refreshes is no longer followed. Before, any value was accepted, and
  the call ran with a session timer that never came due. (#728)

## 0.6.1 — 2026-12-28

### Added

- `RvoipApp` calls can be controlled from the handler: `Call::hold`, `resume`,
  `send_dtmf`, `next_key`, `transfer` (blind, SIP callers only) and
  `start_recording`. A transport that does not support a control returns an error. (#716)

- `RvoipApp::dial` calls a SIP phone or number and returns a `Call` once it is
  answered, with the same controls as an inbound one. (#717)

- `Call::connect_agent` puts an AI voice agent on an `RvoipApp` call: one built from
  your registered speech and dialog providers, or one hosted by Vapi (feature
  `vapi`). `Call::connect_user` hands the caller over to a person. (#718)

- `Call::add_user` brings more users into an `RvoipApp` call, so that everyone
  hears everyone. (#719)

### Fixed

- A STUN server URL without a port, such as `stun:stun.example.com`, now uses
  the default port 3478. Before, it was skipped and the peer gathered no
  server-reflexive candidate. (#696)

- The track passed to `on_track` now carries the SSRC and the codec that the
  stream was received with. Before, `ssrcs()` was empty. (#697)

- The answering side of a WebRTC call now uses only the RTCP feedback types that
  both sides agreed on. Before, its sender also kept types from the offer that
  rvoip does not support. (#698)

- Every RTCP sender report now goes out together with an SDES CNAME, as RFC 3550
  requires, so receivers can match audio and video of one sender. (#699)

- A WebRTC peer that has been closed no longer reports itself as connected. (#700)

- Audio and video of one WebRTC peer now share a media stream and a CNAME, so
  browsers play them in sync.
  A web page that receives both now sees one `MediaStream` with two
  tracks, instead of two streams. (#701)

- A SIP caller without session timers no longer refreshes a call, or ends it,
  when the 2xx carries `Session-Expires` but names no refresher. (#702)

- An outbound SIP call that the other side hangs up is no longer occasionally
  reported as failed with "SIP media driver failed". It is reported as a
  normal end. (#707)

- A SIP message, transfer result or keypress that the other side sends just
  before hanging up is no longer occasionally lost. The app receives it before
  the call is reported as ended. (#708)

- A SIP call no longer loses its session when the process stood still for longer
  than an operation's time limit. The operation gets its time once more. (#709)

- Keys a caller pressed just before hanging up are no longer lost. (#716)

- An AI attachment that ends while the caller sends no audio is reported at once.
  Before, `Event::AiTerminated` waited for the next audio frame. (#718)

### Deprecated

- `RvoipApp` says *caller* and *user* instead of *customer* and *employee*. The
  0.6.0 names still work and are deprecated; `docs/MIGRATING_0.6.md` lists the new
  ones. The texts the app sends callers by itself changed too: "The other person
  has left the call.", "Nobody is available." and "Voice bridge established." (#714)

### Documentation

- The `rvoip` README says which API to use for what, and what `RvoipApp` does not
  do. The carrier guide and the roadmap no longer list work that 0.6.0 finished. (#714)

- The README starts with a quick start, then says which interface to use for SIP,
  WebRTC and UCTP and shows an example of each. The long capability, interop,
  performance and workspace tables moved to `docs/`. (#715)

- The README shows how to control, record and place calls, bring in a second
  person, and connect an AI agent with `RvoipApp`. (#724)

## 0.6.0 — 2026-12-25

### Breaking changes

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

- Outgoing SIP calls that continue ringing past the failover retention deadline can now receive a late answer and complete the dialog. (#687)

### Documentation

- The AI harness example (11) is now an agent on a live call: it remembers the
  call, runs a tool while it speaks, and handles being interrupted and a keypress.
  It needs no accounts or keys, and checks itself.

  `docs/MIGRATING_0.6.md` shows the AI agent changes with code from before and
  after. (#675)

## 0.5.11 — 2026-12-15

### Added

- `rvoip-testkit` is now published to crates.io. Add it as a dev-dependency to
  test your own adapter, media code or store backend: `FakeConnectionAdapter` and
  `FakeMediaStream` drive a real `Orchestrator` without a network,
  `accepted_inbound_call` sets up one accepted call, and the `conformance` suites
  check `MessageStore`, `ConversationStore` and `VconStore` implementations. (#657)

- `rvoip-client`: `Client::send_message` now sends a plain-text message over
  UCTP instead of returning `NotImplemented`. It uses the client's live
  Connection in the given Conversation and returns the ID of the message sent.
  If the client has no live Connection there, it returns
  `ClientError::SessionNotFound`. If it has several, it returns
  `ClientError::Protocol` and sends nothing; choose one with
  `SessionHandle::send_data_message`. (#658)

- AI agents can receive the keys a caller presses. A `DialogManager` attached with
  `Orchestrator::attach_ai` opts in by overriding `supports_input`, and then gets
  each DTMF keypress once, in order, through the new `on_input`, which returns a
  `DialogAction` as `turn` does. A keypress made during a turn waits for the turn
  to finish, and one made during a reply cuts the reply off. Up to 64 keypresses
  can wait; a further one is dropped with a warning and counted in
  `rvoip_ai_input_dropped_total`. Managers that do not opt in behave as before.

  In `rvoip-harness`, an `InProcessAiSession` opts in with its own
  `supports_input` and reads keypresses from `InProcessAiMedia::take_input`;
  `send_dtmf` on `InProcessAiAdapter` delivers them instead of returning
  `NotImplemented`.

  `ConnectionAdapter::dtmf_input_support` tells an application whether a
  Connection accepts DTMF. `rvoip-vapi` reports `Unsupported`, because the Vapi
  WebSocket transport has no message for it. The new types redact digits from
  `Debug`, and the debug log line for DTMF forwarded across a bridge now gives the
  number of digits instead of the digits. (#660)

### Fixed

- An in-dialog BYE challenged with 401 or 407 no longer intermittently times out
  when the challenge arrives very quickly, as it does from a loopback or LAN peer.
  The challenge could be processed before the BYE's transaction was recorded and
  was then dropped as stale, so no authenticated retry was sent and `send()`
  failed with a timeout after Timer F. Likewise, a fast 200 OK to the
  authenticated retry could be dropped as stale, leaving the call without its
  `CallEnded` event. Both responses are now matched only after the sending
  request has been recorded. (#655)

- Log messages no longer include the DTMF digits sent or received on a call.
  Several did, some at INFO level, so a PIN or card number keyed in by a caller
  could end up in application logs. Events and callbacks still carry the digit. (#659)

- Caller speech now interrupts an AI agent attached with
  `Orchestrator::attach_ai`, as documented. Previously speech during a reply was
  handled only after the reply had finished, and `Event::BargeInDetected` was
  never emitted. Any ASR result with text during playback, partial or final, now
  cancels the playback and emits the event once. One that arrives while the reply
  is still being decided or synthesized drops the reply without the event. A final
  result still gets its `turn` exactly once.

  Results whose text is empty or only whitespace do not interrupt. A final one
  gets its `turn` after the reply, as before. At most 64 are held during replies;
  a further one is dropped and counted in `rvoip_ai_input_dropped_total` with
  `kind="empty_transcript"`.

  Applications will see agents stop talking where they previously finished. If the
  ASR provider transcribes an echo of the agent's own audio, that also interrupts
  the agent. (#661)

- Replacing a bridge destination no longer hangs when one of the connections
  involved ends at the same moment. A media route added while that connection's
  media graph was shutting down could be accepted but never activated, so
  `replace_bridge_destination` waited forever. Such a route is now refused and
  the replacement returns an error. (#662)

- RTP and RTCP no longer keep going to an old address when the peer's address
  changes while a packet is being sent. Before any media arrived from the peer,
  each send recorded its destination as the peer's address. A send that overlapped
  a re-INVITE, a changed `a=rtcp:`, or the first packet from a peer behind NAT
  could put the old address back, and later packets followed it.

  `UdpRtpTransport::set_remote_rtp_addr` and `set_remote_rtcp_addr` now decide the
  remote address. Once one has been called, a raw send to another destination still
  goes there but no longer changes the stored address. A transport with no address
  set still takes it from its sends. (#663)

## 0.5.10 — 2026-12-14

### Added

- `rvoip-auth-core` adds `parse_bearer_authorization`, a strict parser for HTTP
  `Authorization: Bearer` values (case-insensitive scheme, one or more spaces,
  token68 characters only, no parameters, 8 KiB limit), and
  `ensure_principal_binding`, which checks that a principal matches a resource's
  full ownership key (issuer, tenant and subject). (#583)

- `rvoip-ldap` adds `LdapTlsPolicy` and `LdapPasswordVerifier::with_tls_policy`
  to require TLS (refusing plain `ldap://` unless StartTLS is on), upgrade
  `ldap://` connections with StartTLS, trust extra CA certificates from PEM, or
  supply a complete `rustls::ClientConfig`. Without a policy the verifier behaves
  as before. (#585)

- `rvoip-redis` (with the new `moq-publication` feature) adds `RedisMoqPublicationAuthority`, a
  Redis-backed `MoqPublisherPublicationAuthority` that lets one replica at a time
  publish a stream. Replicas `claim`, `renew` and `release` a time-limited lease
  keyed by certificate fingerprint and namespace; each claim gets a new,
  increasing fence, so a replica that lost its lease is rejected on its next
  admission revalidation. (#587)

- `Orchestrator::end_session_bounded` ends a Session together with its transport Connections. The Session stops admitting Connections and Participants, every Connection is ended through its adapter under a per-Connection time bound, and the Session is then finalized as `end_session` does. The returned `SessionShutdownReport` gives each Connection's outcome (`Ended`, `TimedOut` or `Failed`). `end_session` is unchanged. (#589)

- `Orchestrator::drain_ai_attachments`, `drain_transcriptions` and `drain_ai_and_transcriptions` stop new AI attachments or transcriptions, tear down every live one through the bounded provider teardown and wait for the teardowns, so provider streams close and AI quota slots return at shutdown. `ai_attachment_count` and the teardown counts report what is left. `VapiAdapter` gains `begin_drain` and `drain`. The new `RvoipApp::drain_for_shutdown` drains AI work and then does what `RvoipApp::drain` does, reporting `DrainOutcome::ai_teardowns_remaining`. `RvoipApp::drain` is unchanged: calls in progress and their AI work keep running. (#590)

- `Orchestrator::drain_sessions` drains every Session for process shutdown within a budget: new Sessions are refused, each live Session is ended with its transport Connections, recordings stop, transcriptions and AI attachments drain, and `SessionDrainReport` lists any tenant still holding a quota slot. `RvoipApp::drain_for_shutdown` (added) calls it first and reports Session and quota counts in `DrainOutcome`. `RvoipApp::drain` is unchanged: it does not end calls in progress. (#591)

- Applications can read RTCP feedback and media quality for one Connection on
  demand. `MediaStream::feedback_stats` returns a new `MediaFeedbackStats` (NACK,
  PLI and FIR sent and received, plus the leg's local and remote SSRCs); WebRTC
  streams fill it from their stats poll, and other transports return `None`.
  `Orchestrator::connection_quality` and `Orchestrator::connection_feedback_stats`
  read one Connection's streams; across a transcoding bridge each Connection
  reports only its own leg. (#592)

- `rvoip-redis` adds a `saml` feature with `RedisSamlReplayStore`, a shared
  `rvoip_saml::SamlReplayStore` so several SAML service-provider instances refuse
  an assertion that any one of them has already accepted. It writes through a
  `RedisAuthProvider` (single node or cluster) and needs Redis 6.2 or later. (#594)

- A Session can now outlive its last Connection for an opt-in grace window, set with `Config::with_session_grace_period` (off by default, so Sessions still end when their last Connection leaves). During the window a Connection can rejoin the Session; otherwise it ends when the window expires. `Event::SessionGraceStarted`, `SessionGraceRejoined` and `SessionGraceExpired` report each step, and `Orchestrator::session_in_grace` tells whether a Session is waiting. (#596)

- `rvoip-vapi`: `VapiAdapter::list_calls` (and `list_calls_with_api_key`) lists
  Vapi calls through a `VapiCallQuery`. The assistant, creation window and limit
  are sent to Vapi. A metadata marker is matched on the page Vapi returns,
  because Vapi cannot filter on metadata. It is a plain query helper: Vapi has
  no idempotent create, so a listed call is only a probable match for an
  interrupted create. `VapiCallInfo::created_at` reports when Vapi created the
  call. (#597)

- SCIM groups can now be stored durably. users-core adds a `ScimGroupStore`
  trait with SQLite and PostgreSQL implementations on its user stores (a new
  `scim_groups` migration), and `rvoip-scim` adds
  `ScimService::with_group_store`. The default `InMemoryScimGroupStore` keeps
  groups in process memory, as before. (#598)

- A failed call or out-of-dialog request now says which request failed and at
  which stage. `SessionError::request_dispatch_reason()` returns the SIP method
  and a `RequestDispatchReason`, for example `DestinationUnresolved` when an
  INVITE or OPTIONS target host does not resolve. The error's text stays
  redacted: it carries no addresses or headers. REGISTER failures report the
  same reasons, and `register_dispatch_reason()` is unchanged.

  `rvoip-sip-dialog` adds `RequestDispatchKind` and `RequestDispatchError`,
  returned by new `*_classified` variants of `make_call*`,
  `send_invite_with_*`, `send_request_in_dialog`, `plan_initial_invite` and the
  out-of-dialog OPTIONS and MESSAGE sends. A failed initial-INVITE dispatch
  exposes its kind through `InitialInviteDispatchError::dispatch_kind()` and
  `InitialInviteDispatchCompletion::dispatch_kind()`. The existing methods and
  their errors are unchanged. (#601)

- The standard UCTP application profile `conversation-control/1` is specified in
  `docs/CONVERSATION_PROTOCOL.md` §18. New typed payloads and
  `parse_request` live in `rvoip_uctp::payloads::conversation_control`; reply
  types have `new` constructors and `with_*` setters, and fields the profile does
  not define are kept in an `extensions` map on every type. A server
  advertises the profile only when its host installs a handler for it, so
  existing deployments are unchanged. Shared JSON vectors are run by the Rust
  and `sdk/uctp-js` tests. (#602)

- `rvoip-webrtc`: `RvoipPeerConnection::add_local_audio_track_with_id` adds
  another local audio track, with its own SSRC and stream id, next to the
  primary one, so one peer connection can send several audio sources (for
  example one per publisher in a multi-party call). The new track is announced
  at the next renegotiation. `local_audio_track_with_id`, `local_audio_tracks`,
  `local_audio_mid_with_id` and `remove_local_audio_track_with_id` look tracks up
  and remove them. Additional tracks are send-only. `create_renegotiation_offer`
  and `answer_renegotiation_offer` let either side renegotiate an established
  connection, so the side that answered the first offer can add a track and
  re-offer. Existing single-track behaviour is unchanged. (#603)

- rvoip-core reports lost recording, transcription and vCon output as events. `Event::RecordingFailed` is emitted when a recording sink write or close fails, `Event::TranscriptionFailed` when an ASR stream push or close fails or its teardown times out, and `Event::VconFailed` when a Session's vCon cannot be encoded or stored. Each carries a `#[non_exhaustive]` reason (`RecordingFailure`, `TranscriptionFailure`, `VconFailure`) and no media, transcript or vCon content. The cross-crate stream carries them as `rvoip_core.recording_failed`, `rvoip_core.transcription_failed` and `rvoip_core.vcon_failed`. (#604)

- `Event::PeerHandoffStarted` is published when a peer handoff is prepared, and `Event::PeerHandoffFailed` (with a `#[non_exhaustive]` `PeerHandoffFailure` reason: abandoned, timed out, delivery in flight, superseded by a concurrent replacement, or rejected) when a prepared handoff does not commit. Every started handoff is followed by exactly one `PeerHandoffCommitted` or `PeerHandoffFailed`. The cross-crate stream carries them as `rvoip_core.peer_handoff_started` and `rvoip_core.peer_handoff_failed`. (#606)

- `Orchestrator::commit_peer_handoff_with_disposition` commits a prepared peer handoff and, with `HandoffSourceDisposition::End(reason)`, ends the retired source Connection in the same operation: once, and only after the replacement bridge is published, so the retained Connection hears the new peer with no gap. The `timeout` bounds the commit; the end gets what is left of it, and at least a few seconds so the source's hangup is always sent. `HandoffSourceDisposition::Keep` leaves the source up, as the other commit methods do. (#607)

- New workspace crate `rvoip-testkit` (not published yet): `FakeConnectionAdapter`
  and `FakeMediaStream` for driving an `Orchestrator` in tests, an
  `accepted_inbound_call` helper, and conformance suites for `MessageStore`,
  `ConversationStore` and `VconStore` implementations. rvoip-core's integration
  tests now use it, and its in-memory stores pass all three suites. (#608)

- `Orchestrator::attach_broadcast_publisher` feeds a `BroadcastPublisher` from a
  Connection's audio through a managed media route in the publisher's codec. The
  Connection's audio stays shared with bridges, recorders and other publishers,
  and publishers in the same codec share one transcode. The returned
  `ManagedBroadcastRoute` reports the route's status and detaches the publisher
  on `close()` or drop, without shutting the publisher down. (#609)

- `rvoip-websocket`: with `UctpWsConfig::with_webrtc_subscriber_tracks`, a
  WebSocket/WebRTC subscriber in a multi-party session gets one audio track per
  subscribed publisher. The server adds the track, renegotiates with
  `connection.update` `renegotiate-media`, and announces it with
  `connection.update` `subscriber-track` (`mid`, `ssrc`, `stream_local_id`).
  Clients that do not answer the re-offer keep receiving media on their primary
  track. Off by default. `rvoip-core` adds
  `ConnectionAdapter::allocate_subscriber_stream_for`, a default method that
  passes the publisher's stream id to the adapter. (#610)

- The QUIC, WebTransport and WebSocket UCTP adapters implement `hold` and
  `resume`. Each sends `connection.update` with `action: "hold"` or
  `action: "resume"` and stops forwarding server media to the peer while the
  call is held. When the peer sends the same update, the coordinator raises the
  new `UctpSessionEvent::PeerHold` / `PeerResume` events, server media to that
  peer is held the same way, and adapter subscribers see a
  `uctp.peer_hold` / `uctp.peer_resume` native event. Behaviour change: a
  peer that sends `connection.update` with `action: "hold"` now stops receiving
  server media until it sends `action: "resume"`. Before, the update was
  acknowledged and media kept flowing. The acknowledgement itself is
  unchanged. New helpers:
  `rvoip_uctp::substrate::MediaHoldGate`, `send_hold_update` and
  `HoldGatedMediaStream`, plus `is_held` on each adapter. Transfer still
  returns `NotImplemented`. (#611)

- `rvoip-client` call control works over UCTP QUIC: `SessionHandle::accept`
  sends `session.accept`, `reject` sends `session.reject`, `hold` / `resume`
  send `connection.update`, `mute` / `unmute` send `connection.update` and
  record a muted flag (`is_muted`) for the application, and `send_dtmf`
  sends `dtmf.send`. Call control on an ended Session returns
  `ClientError::SessionNotFound`. Apps can
  watch `Client::state()` (`ClientState`) and `SessionHandle::state()`
  (`SessionState`: calling, ringing, active, held, held by peer, ended). On the
  server, the UCTP coordinator now handles `session.reject` for a Session that
  has not been answered (it ends with reason `rejected`) instead of dropping
  it. `Client::send_message` still returns `NotImplemented`, because UCTP
  messages need a Connection ID. (#612)

- Calls can carry opt-in per-packet RTP taps, so a test tool can watch a call
  and degrade it on purpose. A receive tap sees each received RTP packet once,
  in plaintext, after SRTP decryption. A send interceptor sees each sent packet
  once, in plaintext, before SRTP encryption, and can pass, drop, delay (and so
  reorder) or duplicate it. Use `RtpSession::install_packet_taps` in
  `rvoip-rtp-core`, or in `rvoip-sip` `Config::with_rtp_tap_provider` or
  `EndpointBuilder::rtp_tap_provider`, which choose taps per call.
  `RtpTapRecorder` copies packets into a bounded queue without ever holding up
  media. Taps are off by default, and calls without them pay nothing for them. (#613)

- The UCTP coordinator handles `auth.keepalive`. It keeps the `session_token`
  issued in `auth.session` (and the new one after `auth.refresh`), checks the
  keepalive's token in constant time, acknowledges a valid keepalive with
  `ack` and answers a missing or stale token with
  `401 auth/invalid-session-token`. Behaviour change: such keepalives used to
  be dropped silently.
  `UctpCoordinator::last_seen()` reports when the peer was last heard from
  (authentication and valid keepalives; every authenticated envelope only
  while the idle check is on, so the default path does no extra work per
  message). The
  new `UctpCoordinatorCaps::keepalive_idle_timeout` (default `None`, no change)
  turns on an idle check that raises `UctpSessionEvent::ReachabilityChanged`
  when the peer goes silent and when it returns; the QUIC, WebTransport and
  WebSocket adapters surface it as a `uctp.reachability` native event whose
  detail is a JSON object with `reachable`, the peer's `participant_id` and
  the core `connection_ids` it carries. The
  transport is not closed; Session resume after a reconnect is not part of this
  change. (#614)

- The configured `Config::conversation_store` can now hold a live copy of the
  Orchestrator's Conversations. Set `Config::conversation_store_mirroring` (off by
  default) and every Conversation change, from open through participant joins
  and leaves to close and idle close, is written to the store in order;
  releasing closed history deletes it. Writes run in the background and never
  delay or fail a call: failures are logged and counted in
  `Orchestrator::conversation_store_failures`. `Orchestrator::conversation_store`
  returns the configured store. (#615)

- `rvoip-core`: `Event::AiTerminated` reports how an AI attachment ended. It is
  emitted once, right before `AiDetached`, with an `AiTerminalOutcome`: `Ended`,
  `Failed(AiTerminalFailure::Provider | Media)` or `TimedOut`. A provider that
  fails on its own (ASR refuses audio, the dialog manager returns an error)
  reports `Failed(Provider)`. A failed media route reports `Failed(Media)`.
  Detach, the Connection or Session ending, and the agent ending the dialog
  report `Ended`. The outcome is a fixed category with no provider text. The
  cross-crate bus carries it as `rvoip_core.ai_terminated`. (#616)

- `rvoip-core`: new events `AiSpeechStarted`, `AiSpeechStopped`, `AiTranscript`
  and `AiToolIntent` report what an AI provider observed. Each event is
  attributed to the speaker's Participant in the Session. Providers report
  through `Orchestrator::report_ai_activity`. Transcript text and tool arguments
  are included only after `Orchestrator::set_ai_activity_content(true)` (off by
  default), and never on the cross-crate bus. `rvoip-vapi` agents publish Vapi's
  speech, transcript and tool-call messages through these events when the call
  opts in with `VapiCallOptions::with_ai_activity_events(true)` (off by default). (#617)

- `rvoip-testkit`'s `FakeMediaStream` has a configurable channel capacity
  (`with_channel_capacity`, default `DEFAULT_CHANNEL_CAPACITY` = 64 frames per
  direction), and its docs now say that undrained writes past that bound wait or
  return `Full`. (#619)

- The QUIC, WebTransport and WebSocket UCTP adapters implement `transfer`. It
  sends `connection.update` with `action: "transfer"` and a `details` object
  naming the target: a URI, a Session, or a Connection. A Connection target is
  an attended transfer, and `details.replaces` names the consult Connection it
  replaces. The peer reports progress with `action: "transfer-status"`, which
  adapter subscribers receive as `AdapterEvent::TransferStatus`. When a peer
  asks for a transfer, the coordinator raises the new
  `UctpSessionEvent::PeerTransferRequested` event, subscribers see a
  `uctp.transfer_requested` native event, and `take_transfer_request` on the
  adapter returns the request. New helpers in `rvoip_uctp::substrate`:
  `UctpTransferRequest`, `UctpTransferTarget`, `send_transfer_request` and
  `transfer_status_from_code`. The transfer actions are specified in
  CONVERSATION_PROTOCOL.md §7.4. An attended transfer to a consult Connection the adapter does not carry
  fails with `ConnectionNotFound`. Status reports for a Connection with no
  transfer outstanding are acknowledged and dropped. A peer's transfer request
  is untrusted: the application must authorize the target before acting on it.
  The per-route transfer slot allocates nothing until a peer asks for a
  transfer. (#621)

- `rvoip-core`: per-subscriber layer choice in multi-party fan-out.
  `Orchestrator::set_publisher_stream_layer` registers publisher Streams as
  layers of one source (for example simulcast encodings), and
  `Orchestrator::set_subscriber_layer` picks the layer each subscriber receives.
  Each subscriber gets exactly one layer on one stream, so switching layers needs
  no new stream. Streams not registered as layers fan out as before. (#622)

- UCTP clients can reconnect with their session token. A reconnecting client
  sends `auth.response` with `method: "session-resume"` and the
  `session_token` from its latest `auth.session`. The server restores the
  principal and replies with a fresh token. Each token resumes once. Tokens are
  kept in the new `rvoip_uctp::session_token::SessionTokenStore` trait, which
  is shared across connections. `InMemorySessionTokenStore` is the default
  implementation; it keys tokens by digest, indexes them by expiry, and
  limits both the total and the tokens per principal. `auth.bye` and
  `UctpCoordinator::revoke_session_token` (also run by `shutdown`) revoke the
  current token; a dropped transport keeps it. Resume does not re-validate the
  original credential, so a revoked credential can resume until the session
  token expires. Resume is
  off by default. Enable it with
  `UctpCoordinatorCaps::with_session_token_store`, or with
  `with_session_token_store` on the QUIC, WebTransport and WebSocket adapter
  configs. `rvoip-client` adds `Client::session_token` and `Client::resume`. (#623)

- `Event::RecordingParticipantProvenance` reports who a recording heard. After each recording's `Event::RecordingVconLinked`, rvoip-core emits one event per Connection the recording tapped, with the same vCon handle, the participant and Connection, and when the tap started and ended (`ended_at` is `None` if the recording was still running when the vCon was finalized). A participant who changed device during the recording has one event per device. The cross-crate stream carries it as `rvoip_core.recording_participant_provenance`. (#625)

- UCTP adds the `rvoip.push/1` application profile for mobile push. Devices
  register with `push.register` (a platform name and a device token) and
  remove registrations with `push.unregister`. Both require the `uctp:push`
  scope and are safe to repeat. The profile is
  `rvoip_uctp::push::PushProfileHandler`, installed with an adapter's
  `with_application_handler`. It keeps a bounded registry per principal whose
  registrations expire unless renewed (30 days by default,
  `with_registration_ttl`), answers replays with the recorded outcome, and
  its `notify` method wakes a principal's devices through the new
  `PushDeliveryHook` trait. rvoip ships no APNs or FCM implementation. Tokens
  the vendor reports as unregistered are removed. The wire format is
  specified in CONVERSATION_PROTOCOL.md §5.9.
  An adapter has one application-handler slot; push fills it unless the
  application installs a handler that dispatches between profiles. (#626)

- Groundwork for relaying keyframe requests across a future video bridge. A
  stream can surface the keyframe requests (PLI or FIR) its peer sends, through
  `MediaStream::subscribe_keyframe_requests`, and send one with
  `MediaStream::request_keyframe`. A bridge passes each request from the leg
  that sends media on to the leg that produces it. It sends it as a new request,
  at most once every 500 ms in each direction, and never answers a request
  itself.

  Today bridges wire only audio streams, and no transport implements the
  subscription yet, so this changes nothing on existing calls. (#627)

- The QUIC, WebTransport and WebSocket UCTP transports support opt-in mutual
  TLS. `rvoip_uctp::substrate::server_config_requiring_client_certificates`
  builds a server TLS config that verifies client certificates against given
  roots during the handshake. `dev_client_config_with_certificate` is the
  client-side counterpart. `with_client_certificate_required(true)` on each
  adapter config (or `UctpCoordinatorCaps::require_client_certificate`) makes
  the adapter refuse any connection that did not present a client certificate,
  including plain WebSocket. The default is unchanged.
  The client certificate gates the transport only: it is not bound to the
  principal that authenticates over it, and bearer authentication still
  decides who the peer is. The server config uses the process-default rustls
  crypto provider when one is installed, and ring otherwise. (#628)

- A conference's mix can feed a broadcast.
  `Orchestrator::conference_attach_broadcast_publisher` sends the full
  conference mix to a `BroadcastPublisher` as one audio source, in the
  publisher's own codec. The broadcast never adds to the mix and is not listed
  among the conference members. The returned `ConferenceBroadcast` detaches it
  on `close()` or drop without shutting the publisher down. (#629)

- Conversations can be stored with revisions and recovered after a restart. The
  new `VersionedConversationStore` trait stores a `ConversationRecord` (the
  Conversation, its revision and the Sessions that were live) with
  compare-and-swap writes, so a stale writer cannot overwrite a newer revision.
  `MemoryVersionedConversationStore` is an in-memory implementation.
  `Orchestrator::recover_conversations`, called at start-up, restores the stored
  Conversations and marks Sessions that were live as failed, emitting
  `SessionFailed` for each; their media is not revived. (#630)

- `rvoip_core::journal` adds an in-process Conversation journal. Each entry has
  a per-Conversation sequence number, a kind and a JSON payload. A reader holds
  a `JournalCursor`, which is the last sequence number it has seen. It can read
  or subscribe from that cursor and pick up again after a reconnect, without
  gaps or duplicates.

  `ConversationJournal` is the trait. `MemoryConversationJournal` is the
  in-memory implementation, and it has these limits:

  - It keeps the newest entries of each Conversation (10,000 by default).
  - It bounds each subscriber's queue.
  - It holds at most 10,000 Conversation logs by default; change this with
    `with_max_conversations`.

  Nothing removes a journal that has entries for you. Call
  `MemoryConversationJournal::forget` when a Conversation is released.
  Sequence numbers start again at 1 after `forget`. (#631)

- SIP over WebSocket (RFC 7118) toward an outbound proxy. `rvoip-sip` adds
  `WebSocketOutbound`, `Config::with_websocket_outbound` and
  `EndpointBuilder::websocket_outbound`: given a `ws://` or `wss://` URL, the
  endpoint registers and places calls over one WebSocket connection to that
  server, which acts as the outbound proxy, and answers requests the server
  sends back on it. Registrar and call targets stay SIP URIs, `wss://` verifies
  the server in default builds (`dev-insecure-tls` off), and keep-alive uses
  WebSocket ping/pong. As RFC 7118 §5 describes, the client identifies itself in
  Via and Contact by a random `<token>.invalid` host that stays the same for the
  client's lifetime, never by its local address: the Contact is
  `sip:<user>@<token>.invalid;transport=ws` for both `ws://` and `wss://`, and a
  `received`/`rport` the server reports for the connection never rewrites it.
  `Config::contact_uri` still overrides the Contact.
  `rvoip-sip-transport` adds `WebSocketTransport::client_only` (with
  `WebSocketClientTarget` and `WebSocketClientConfig`), an outbound-only
  WebSocket transport that binds no listener, and `rvoip-sip-dialog` adds
  `TransportManager::add_websocket_client_transport`. Nothing changes unless
  the option is set. (#632)

- BYE, REFER, INFO, UPDATE and NOTIFY dispatch failures now report a typed
  reason through `SessionError::request_dispatch_reason()`, as INVITE,
  OPTIONS and MESSAGE already did. `rvoip-sip-dialog` adds the matching
  `send_{bye,refer,info,update,notify}_with_options_classified` methods, and
  request-builder failures now classify as `RequestBuildFailed` instead of
  `Other`. (#633)

### Changed

- `rvoip-vapi`: when Vapi ends a call and reports a provider-side failure as its
  `endedReason` (a pipeline error, a Vapi or upstream provider fault, a call
  start error), `VapiAgentCall::wait()` now returns
  `VapiAgentOutcome::AgentFailed(VapiAgentFailure::ProviderError)` instead of
  `AgentEnded`. A silence timeout (`silence-timed-out`) or the maximum call
  duration (`exceeded-max-duration`) returns `AgentFailed(VapiAgentFailure::Timeout)`.
  Normal and unrecognised reasons still return `AgentEnded`. Only the fixed
  category is reported; the provider's text is never included. (#582)

- The experimental `sdk/uctp-js` package (`@rvoip/uctp-websocket`) now carries
  npm packaging metadata (`files`, `repository`, `publishConfig`) and a license.
  CI checks its `npm pack --dry-run` contents. The package is still private and
  is not published to npm. (#586)

- `rvoip-scim` answers `/Groups` requests with `503 Service Unavailable` when the
  group store fails with a users-core database or internal error, so SCIM
  clients retry instead of treating the failure as a permanent `400`. The
  rustdoc and README note that a group PATCH is a read-modify-write, so
  concurrent PATCHes of one group, on one instance or on several sharing a
  store, can lose an update. (#618)

- By default, when a peer handoff commits and the target Connection belongs to the same participant as the retired source (the same person on a new device), recordings, transcriptions and listeners that observe the source Connection now move to the target Connection. Previously they stayed on the source and stopped when it ended. The target is tapped before the source tap is retired, so they keep receiving audio across the move. This includes a Session transcription started with `start_transcription`, which observes one Connection. A handoff to a different participant leaves them on the source Connection. Session recordings and per-member Session transcriptions already cover every Connection in the Session and are unchanged. (#624)

- `rvoip-vapi`: AI activity events are now opt-in per call with
  `VapiCallOptions::with_ai_activity_events(true)`. A call that does not opt in
  adds no event receiver, task or copy. `rvoip-core`: `AiTerminated` is built only
  when something can receive it. (#636)

- UCTP hold adds no per-frame cost on the WebSocket WebRTC path: the route's
  hold gate now drives the WebRTC stream's own sender state through the new
  `MediaHoldGate::on_change` and `WebRtcMediaStream::set_outbound_held`, in
  place of the relay task and extra channel hop that wrapped every stream.
  `HoldGatedMediaStream`, added in the unreleased hold change, is removed. On
  QUIC and WebTransport the per-frame hold check is now a single relaxed
  atomic load. A held WebRTC sender drops frames and RFC 4733 events without
  an error and without using RTP sequence numbers. (#638)

- `rvoip-core`: multi-party fan-out to subscribers whose adapter does not
  allocate subscriber streams (SIP, WebRTC, WebSocket without subscriber tracks)
  now resolves the subscriber's stream once and reuses it, instead of asking the
  adapter and listing its streams on every frame. Reading a Session's
  subscribers no longer takes a write lock. (#639)

- `rvoip-vapi`: an agent call no longer holds a second receiver on its provider
  event stream to see `endedReason`. The reader records the category as it
  reads the event. Events are no longer copied onto the adapter-wide stream when
  nobody subscribes to it. (#640)

- `rvoip-core`: multi-party fan-out no longer allocates per subscriber to look
  up who subscribes to a Stream or which subscriber-side stream to send on. The
  only per-subscriber copy left is the media frame itself. (#643)

- SIP over WebSocket toward an outbound proxy now writes the client's
  `.invalid` Via host once, when a request is planned, rather than on every
  send. Retransmissions, ACKs and CANCELs reuse the request as it was first
  sent, and the WebSocket transport no longer re-parses outgoing messages that
  are not requests. Endpoints that do not use WebSocket outbound do no extra
  work per request. (#644)

- `rvoip-scim` now answers `/Users` requests with `503 Service Unavailable` when
  users-core fails with a database or internal error, as `/Groups` already does,
  so SCIM clients retry instead of treating the failure as a permanent `400`. (#647)

### Fixed

- With an application profile handler installed, an `auth.hello` or
  `auth.response` whose payload carried a string `profile` field was routed to
  profile dispatch, refused with 401, and failed the handshake. Now `auth.*`,
  `ack` and `error` envelopes never reach a profile handler; on those types a
  `profile` field is ordinary data. (#581)

- `rvoip-saml` no longer keeps every consumed assertion ID for the life of the
  process. Replay records are held in a bounded store and dropped once the
  assertion can no longer be accepted (`NotOnOrAfter` plus the allowed clock
  skew), and are keyed by issuer and assertion ID. Applications running several
  service-provider instances can share replay state through the new
  `SamlReplayStore` trait and `SamlServiceProvider::with_replay_store`;
  `InMemorySamlReplayStore` remains the default. (#584)

- A Session that ends automatically, because its last Connection left, now finalizes its vCon like `Orchestrator::end_session` does: `VconReady` is emitted, followed by one `RecordingVconLinked` per recording, and the Session no longer keeps its vCon builder or recording list, so its closed Conversation can be released. (#588)

- Session recordings (`RecordingTarget::Session`) now cover every Connection in the Session, including Connections that join after the recording starts, as documented. Previously a Session recording tapped only the Connections present when it started. When a member hangs up, a Session recording stops covering that Connection and keeps running; previously the recording stopped.

  A Session transcription keeps its previous default: one ASR stream, on one Connection of the Session. The new `Orchestrator::start_session_transcription_per_member` opens one ASR stream per Connection instead, including Connections that join later, so provider usage grows with the number of members. When a member hangs up, only that member's stream closes.

  `pause_recording` is now strict: once it returns, no frame reaches the sink until `resume_recording`, whether through `RecordingSink::write` or the `try_write_now` fast path, and frames already queued are dropped rather than written. Previously a write already under way, and frames already queued, could still reach the sink after it returned. To give that guarantee it now waits for each per-Connection writer to finish its current write, for up to 3 seconds; previously it returned at once. (#605)

- `ManagedBroadcastRoute::close` now returns `Ok(())` when the Connection's
  media graph has already shut down, so you can call it after teardown.

  When Conversation store mirroring is on, the activity update made when a
  Session ends is now written to the store too. If a store call panics, the
  write it was handling and the writes queued behind it are counted in
  `Orchestrator::conversation_store_failures`. Each mirrored change copies the
  whole Conversation, so a change costs more as the Conversation grows. (#634)

- The RTP tap allocation test now fails after a bounded number of retries
  instead of hanging when the synchronous send path keeps deferring a frame. (#645)

### Performance

- Media graph routing no longer allocates for every frame. Each codec group
  reuses a buffer for its output, and each frame moves into the last group and
  the last sink that take it instead of being cloned. A single-sink bridge now
  routes a frame with no allocation, down from four. Other routes allocate
  roughly half as often as before. Delivery order and backpressure are
  unchanged. (#641)

- `RecordingSink` gains `try_write_now`, a non-blocking fast path. It returns
  the new `RecordingWrite`. The recorder tries it before `write`, so a sink that
  takes frames into memory it owns avoids an allocated future for every frame.

  The default sends every frame through `write`, as before. Frames stay in
  order. `VecRecordingSink` uses the fast path. (#642)

- A new allocation-count test holds media graph routing to its measured
  allocations per frame: none for a passthrough route to one sink, and only
  the transcoded payload and one frame clone per extra sink otherwise. (#648)

### Documentation

- `docs/CONVERSATION_PROTOCOL.md` §17 now specifies UCTP application command
  profiles: the `application_profiles` advert in `auth.challenge`, opt-in with
  `payload.profile`, the `uctp:conversation-control` scope, the 401, 403, 409,
  429, 500, 501 and 504 replies, and the replay rules. Shared JSON vectors in
  `crates/uctp/rvoip-uctp/tests/vectors/application_profile/` are run by the
  Rust coordinator tests and by the `sdk/uctp-js` client tests. (#581)

- `docs/CONVERSATION_PROTOCOL.md` §7.7 now specifies subscriber tracks on the
  WebSocket+WebRTC fallback. The server re-offers with `renegotiate-media`, and
  after the answer it announces each track (`mid`, SSRC, `stream_local_id`) with
  the `connection.update` action `subscriber-track`, or `removed: true` when the
  track goes away. Glare follows perfect negotiation, with the server as the
  impolite peer. A `488`, `501` or plain `ack` reply to the re-offer means the
  client does not support subscriber tracks. Shared Rust and JavaScript wire vectors pin the format. (#595)

- `rvoip-webauthn` documents that ceremony state is held on the node that
  started the ceremony, so multi-node deployments need sticky routing between
  `start_*` and `finish_*`. Passkey credentials themselves are shared through
  users-core. (#599)

- The `rvoip_uctp::push` docs now say a connection serves exactly one
  application profile: the coordinator answers any other profile with `501`, so
  one handler cannot serve push and another profile. The protocol docs now name
  the codec re-negotiation `connection.update` action `renegotiate-media`, as the
  coordinator handles it, instead of `codec-renegotiate`. (#646)

## 0.5.9 — 2026-12-13

### Fixed

- `rvoip-amazon-a2a` no longer refuses calls when many set up at once. All
  connections on an adapter share one lifecycle event queue, which was sized by
  the per-connection `queue_capacity` (64 by default), so a burst of more
  simultaneous setups than that failed with `A2aError::Capacity` while slots
  were free. The queue now holds four events per `max_connections` slot. (#580)

## 0.5.8 — 2026-12-11

### Added

- `rvoip-vapi`: a supervised Vapi call that fails now ends as
  `VapiAgentOutcome::AgentFailed(VapiAgentFailure)` instead of `AgentEnded`. A
  failure is a broken provider connection (`ConnectionFailed`) or the Vapi leg
  ending with `EndReason::Failed` (`Failed`) or `EndReason::Timeout` (`Timeout`).
  The reason is a fixed category and carries no provider text, URLs or keys. Use
  it to fall back to another provider or a human. Normal ends are still
  `AgentEnded`. Code that matched `AgentEnded` to catch every Vapi-side end
  should also match `AgentFailed`. (#574)

- A rejected outgoing call now reports its final SIP status through the returned
  error. `SessionError::call_rejection()` returns a `CallRejection` with the
  status code (for example 486) and `standard_reason_phrase()`, the standard
  phrase for that code. It works for errors from `Endpoint::call_and_wait`,
  `SessionHandle::wait_for_answered` and the other call waits, and
  `StreamPeer::wait_for_answered`. The peer's own reason text is not exposed, and
  the error's `Display` and `Debug` text stay redacted. (#575)

- `Orchestrator::tenant_recording_usage` and `Orchestrator::tenant_ai_usage` report
  configured, in-use and available capacity for a tenant's recording and AI
  quotas. `Orchestrator::tenant_quota_usage` reports these together with Session
  usage. (#576)

### Changed

- `Orchestrator::attach_ai` now joins the AI to the Connection's Session as its own
  Participant, with kind `Ai` and role `Agent`. The Participant leaves the Session when
  the attachment is detached or torn down. The Session's vCon therefore lists the
  AI as a separate party. `Orchestrator::ai_attachment_participant` returns the
  Participant id. (#576)

### Fixed

- `rvoip-core`: ending a Session, including through
  `close_conversation(.., true)`, now tears down the AI attachments on its
  Connections. TTS is cancelled and the ASR stream is closed under the
  provider teardown bound, followed by `AiDetached` (and `AiTeardownFailed` on a
  slow or failed close). Before, the AI providers kept running after the Session
  and Conversation had ended. (#574)

- `rvoip-amazon-a2a` accepts the messages live Amazon Connect sends. Connect
  streams caller audio as soon as it has the `INIT_SESSION_RESPONSE`, before
  `CHANNEL_STATE READY`; that audio is now dropped instead of being answered
  with `INVALID_REQUEST` and closing the session. Data parts marked
  `connectInternalData`, which Connect adds to audio messages and may add next
  to an event's data part, are ignored. Anything else before READY is still a
  state error. (#578)

## 0.5.7 — 2026-12-11

### Added

- `EndpointIncomingCall::state()` and `IncomingCall::state()` return the current
  `CallState` of the session that delivered an unanswered offer. Use it to tell
  whether the caller is still ringing or has cancelled. The state is read
  through that exact session. Once the session is retired, the methods return
  `None`, even if a later call reuses its Call-ID. Reported by Nick6489. (#572)

### Fixed

- A REGISTER that cannot be dispatched now reports why.
  `SessionError::register_dispatch_reason()` returns a `RegisterDispatchReason`:
  `DestinationUnresolved`, `RequestBuildFailed`, `TransactionCreateFailed`,
  `SendFailed`, `Timeout` or `Other`. For example, a registrar host that does not
  resolve gives `DestinationUnresolved`. The registration API returns the error
  as it is, no longer wrapped in `InternalError`. The error text stays redacted.
  sip-dialog adds `UnifiedDialogApi::send_register_classified`, which returns the
  matching typed `RegisterDispatchKind`. Reported by Nick6489. (#572)

## 0.5.6 — 2026-12-11

### Fixed

- Executing a session state-machine action no longer needs about 1 MiB of
  stack in unoptimized builds. Debug builds could overflow a 2 MiB tokio
  worker or test thread on a TLS call path; each action now runs in its own
  small stack frame. (#549)

- Closing a call's decoded-audio channel no longer ends RTP reception for that
  call on either media executor. Only the closed channel is retired, and a
  channel registered later receives the frames that follow (#553, reported by
  Nick6489).

  On hold, the first RTP packet after a pause in sending is no longer learned
  as the frame size, so a packet lost right after resume is concealed with one
  frame instead of up to a second of filler. Decoded frames queued before a
  hold are discarded when receive is disabled, so they no longer play after
  resume (#555, reported by Nick6489). (#560)

- `CancelBuilder::send()` is accepted once an outgoing call is `Ringing` or
  `EarlyMedia`, not only in `Initiating`; the CANCEL follows the same
  transition as a hangup from those states. `CancelBuilder::with_sip_reason`
  attaches an exact `Reason` header (for example `Q.850;cause=16`), and
  `with_reason` is documented as rendering `SIP;cause=200`, which on a CANCEL
  means the call was completed elsewhere. Reported by Nick6489. (#561)

- On Windows, `HickoryResolver` built from the system DNS configuration falls
  back to the operating-system resolver when RFC 3263 resolution of a domain
  fails, so names that only the Windows DNS client resolves (hosts file,
  split-DNS rules, suffix search) can be reached. The fallback keeps the URI
  port or scheme default, the URI's transport and the resolver's address
  family. Other platforms and resolvers built from an explicit configuration
  are unchanged. Reported by Nick6489. (#562)

- Shutting down an `Endpoint` or `UnifiedCoordinator` now frees its SIP stack.
  Four reference cycles had kept the dialog and media adapters, the media
  controller, the dialog and transaction managers and the event bus alive after
  shutdown, so each create/shutdown cycle leaked memory sized by the
  transaction manager's retention tables. Three background tasks per
  coordinator also outlived shutdown on a long-lived runtime; they now exit.
  `MediaSessionController::clear_event_hub` is new and releases the
  controller's event hub. Reported by Nick6489. (#563)

### Security

- The `p521` dependency is updated to 0.14.1, which addresses RUSTSEC-2026-0662.
  Applications that build rvoip get the fixed version with no code changes. (#558)

## 0.5.5 — 2026-12-08

### Added

- Application-profile handlers can run concurrently on one connection with `UctpCoordinatorCaps::application_handler_concurrency`. The default of `1` keeps the existing inline behaviour, so a cancellation sent during a long handler waits for it. Above `1`, each handler runs on its own task, is bounded by that limit (a request arriving with every slot taken gets `429`), and is dropped when the connection closes. A panicking handler now receives a `500` error reply instead of leaving its request unanswered. (#506)

- Wideband calls negotiate RFC 4733 DTMF on the 16 kHz clock. With
  telephone-event (`101`) and a 16 kHz codec (wideband G.711 `120`/`121`,
  AMR-WB `104`/`105`) in `Config::offered_codecs`, offers also carry
  `122 telephone-event/16000`, and answers keep the telephone-event format
  on the chosen codec's clock (RFC 4733 §7.1.1), on the payload type the
  offer used. DTMF is sent on the negotiated telephone-event payload type
  (new `DtmfTransmitter::with_payload_type` in `rvoip-media-core`), and
  received durations are read at its clock. Calls on 8 kHz codecs and the
  default configuration are offered and answered exactly as before. (#533)

- `rvoip-webex-byova` adds WebSocket playback controls. `Session::with_playback_framing`
  and `Session::with_answer_playback_framing` select a new `PlaybackFraming`:
  8,000-byte or fixed-size PCMU chunks, per-frame PCMU passthrough, and, with
  `wav-compat`, headerless PCM16/16 kHz. `with_stripped_wav_header` omits the
  WAV header while keeping WAV framing, and `with_dtmf_config` and
  `with_barge_in` turn off the DTMF collection settings and the per-prompt
  barge-in flag. `Session::audio_output`, `Session::playback_framing` and
  `MIN_PCMU_CHUNK_BYTES` are also new. `AudioOutput` and the default output are
  unchanged. (#536)

- `rvoip-infra-common` adds redacted secret handling to its configuration
  module. `SecretString` never shows its value in `Debug`, `Display` or
  serialized output, and it is zeroized on drop. `SecretRef` accepts a
  literal or `env:NAME`, where `NAME` takes precedence over a bounded
  `NAME_FILE` secret file. `redacted_view` gives an effective-config view
  that is safe to log. `ConfigLoader::with_strict_unknown_fields(true)` makes
  loading fail on unknown keys. Strict mode is off by default. (#537)

- `rvoip-vcon` can encrypt signed vCons with JWE behind a new opt-in `jwe` feature. It uses the General JWE JSON form from the vCon draft. You choose the key management algorithm (`RSA-OAEP`, `RSA-OAEP-256`, `A256KW`, `ECDH-ES+A256KW` or `dir`) and the content encryption (`A256CBC-HS512` or `A256GCM`).

  Decryption calls a key resolver that you supply, so you pick keys per tenant or per `kid` and handle rotation. It rejects oversized input before parsing it, and it rejects any tampering. Its error messages never include keys or plaintext. This first version supports one recipient per document, and default builds are unchanged. (#538)

- `rvoip-vapi` can now recover provider calls.
  `VapiAgentCall::external_reference` returns the Vapi call reference, which
  is redacted unless you reveal it explicitly. `VapiAdapter::get_call` looks a
  call up without creating one, and `VapiCallInfo::existing_call` rebuilds it
  for `attach_existing_agent`. `VapiAdapter::terminate_call` ends an existing
  call through Vapi's live control URL. Vapi does not support idempotent call
  creation, so `VapiCallOptions::with_operation_key` makes creation fail with
  `VapiError::IdempotencyUnsupported` before any request is sent.
  `VapiAdapter::supports_idempotent_create()` reports `false`. (#539)

- `rvoip-harness`: `mute` and `unmute` now work on an in-process AI
  connection. They previously returned `NotImplemented`. `Receive` silences
  the AI's output while the AI keeps hearing the caller. `Send` stops caller
  audio reaching the AI, and nothing is replayed after unmute. `Both` does
  both. Mute uses the same media fence as hold and resume, does not pause the
  AI session, and stays in effect across hold and resume.
  `InProcessAiMedia::is_output_muted` and `is_input_muted` report the current
  state to providers. (#540)

- Session vCons can now carry the `rvoip-conversation` extension (version 1). It lets a vCon from any channel (voice, chat, SMS, email or social) show which logical Conversation it belongs to, with no side database. The extension is named and versioned, and it does not use the reserved `group` field.

  Build the link with `rvoip_core::vcon::VconConversationLink::derive` from a per-tenant `ConversationLinkKey`, then add it with `encode_snapshot_with_conversation_link` or `apply_to`. The extension holds opaque, tenant-keyed handles for the Conversation and the Session, plus optional content hashes of related vCons. It never exposes local ids, and equal ids in different tenants cannot be linked. It is part of the signed payload. It still works when vCons are exported partially, out of order, redacted or amended. (#541)

- `Event::RecordingVconLinked` links each recording to its Session's finalized
  vCon. It is emitted once per recording started under the Session, right after
  that Session's `VconReady`, with the Session id, the Connections the recording
  tapped, and the same vCon handle. Applications no longer need their own
  Recording-to-Session index to correlate recordings with vCons. The cross-crate
  event stream carries it as `rvoip_core.recording_vcon_linked`. (#544)

- Inbound OPTIONS can now be answered `503 Service Unavailable`, with
  `Retry-After`, while the application is not ready. `rvoip-sip-dialog` adds
  `OptionsPolicy` and `OptionsReadiness` with `DialogConfig::with_options_policy`.
  `rvoip-sip` adds `Config::with_options_policy`, the opt-in
  `Config::with_options_unavailable_while_draining` (503 once a graceful
  shutdown or adapter drain starts), and matching `EndpointBuilder` setters.
  Without a policy, OPTIONS is answered `200 OK` exactly as before. (#547)

### Changed

- Dependency refresh for 0.5.5 with semver-compatible updates only, among
  them hyper 1.13, tonic 0.14.9, hickory 0.26.4, redis 1.8.3 and
  webauthn-rs 0.6.2. webauthn-rs 0.6.2 moves its crypto stack to
  crypto-glue 0.2, which takes `rsa` 0.9 out of the dependency graph.
  `rvoip-amazon-connect` now pins aws-sdk-connect 1.227.0 and
  aws-smithy-types 1.9.5. web-transport, metrics and sansio stay on their
  current major lines, so the public API is unchanged. (#534)
- The workspace now requires serde_json 1.0.157 or later, which fixes
  RUSTSEC-2026-0649 (`RawValue` deserialized from a `Map` skipped JSON
  validation) and RUSTSEC-2026-0650 (deeply nested input could overflow the
  stack when parsing a `Value`).

### Fixed

- A local hangup now always reports the end reason "Local hangup" in
  `CallEnded` and from `hangup_and_wait`. A peer that answered the BYE very
  quickly (loopback, LAN) could make it read "Local BYE", the reason for a
  BYE sent with `call.bye()`. (#531)

- Outgoing `Reason` headers no longer carry control characters from
  application text. Each run of CR, LF or another control character (HTAB
  excepted) in the `text` parameter or the protocol token is written as one
  space, so `SipReason::q850(16, Some("a\r\nb"))` goes out as
  `Q.850 ;cause=16 ;text="a b"` instead of splitting the header line.
  Values without control characters are unchanged. (#532)

- Detaching an AI attachment, or ending its Connection, now closes the ASR
  stream instead of aborting the attachment first. Teardown signals the
  attachment, cancels any in-flight TTS playback through the provider, and waits
  for `AsrStream::close` under a bounded timeout (default 5 seconds, set with
  `Orchestrator::set_provider_teardown_timeout`) before releasing the admission
  permit and emitting `AiDetached`. If the close fails or times out,
  `Event::AiTeardownFailed` is emitted first. Transcriptions now close their ASR
  stream the same way. (#542)

- Per-tenant `max_concurrent_sessions` admission is now atomic, so concurrent
  `start_session` calls can no longer exceed the limit. A Session holds its slot
  from `Initiating` through `Ending` and returns it exactly once when it ends or
  is removed. Lowering the limit no longer requires live Sessions to drain: new
  starts wait until usage is under it. `Orchestrator::tenant_session_usage`
  reports the configured limit, Sessions in use and slots available. (#543)

- A received RFC 4733 DTMF digit no longer delays the audio after it by one
  45 ms reorder hold on the inline receive path. The digit's sequence numbers
  are consumed by the playout buffer instead of being treated as lost packets.
  `InlineMediaSink` gains a provided `on_telephone_event` method; existing
  implementations are unaffected. (#545)

## 0.5.4 — 2026-12-06

### Added

- New crate `rvoip-sip-policy`: transport-independent SIP policy evaluation.
  Build a rule pack in Rust or load a versioned JSON pack, compile it with
  `PolicyEngine`, and reload it atomically at runtime. Ingress rules screen
  requests by User-Agent product per listener (initial requests only by
  default), authorization rules require verified route permissions, and
  observe mode records decisions without rejecting. It is an optional
  dependency of `rvoip-sip` and `rvoip-sip-transport` behind the `sip-policy`
  feature; attach a policy to a listener with `with_ingress_policy`. (#516)

- Wideband G.711: PCMU and PCMA sampled at 16 kHz on a dynamic payload type
  (`121 PCMU/16000`, `120 PCMA/16000`). It is opt-in: list `120` and/or `121`
  in `Config::offered_codecs`. An answer matches it by rtpmap and, without an
  inbound trunk policy, prefers it over every other codec in the offer: 8 kHz
  G.711, and also Opus and AMR-WB. Set an inbound trunk policy to rank those
  above it. `EndpointCall::negotiated_media()` reports the negotiated
  sample rate, so frames can be sent at 16 kHz. This is not G.711.1
  (`PCMU-WB`/`PCMA-WB`). (#491)

- `EndpointBuilder::trace_passthrough_for_development()` turns on an unredacted
  SIP trace in one call. It enables the trace and sets both the verbatim trace
  policy and the passthrough trace redactor. Setting only
  `SipTraceConfig::verbatim_for_development()` still left the transport's
  default redactor in place. Use it for lab and test work only: verbatim traces
  can contain credentials, phone numbers and SDP keys. Failed state-machine
  actions are now logged with a class for each action (for example
  `action=send-bye-with-options`) instead of the generic
  `action=state-machine-action`. (#523)

- SIP `Reason` header support for carrier interop (RFC 3326, RFC 6432).
  `SipReason::q850(cause, text)` builds a Q.850 value. Named Q.850 cause values
  are in `rvoip_sip_core::types::q850` (for example `NORMAL_CLEARING`,
  `USER_BUSY`, `NO_ANSWER`). Reason parsing now handles headers with several
  comma-separated values, such as
  `Reason: SIP;cause=200;text="Call completed elsewhere", Q.850;cause=16`, and
  quoted text that contains `;`, `,` or `\"`. Use `Reason::parse_all` or
  `Reason::all_from_headers` to read every value; `Reason::from_str` still
  returns one value, the first. Applications can read the Reason values the
  remote party sent: `IncomingResponse::reasons()` on a final failure response
  (`Event::CallFailedDetailed`), and the new `DiagnosticEvent::RemoteReason` for
  an inbound BYE or CANCEL. (#524)

### Changed

- Default-path changes that arrive with `rvoip-sip-policy`:

  - TCP and TLS close a connection whose partially received SIP message is not
    completed within 10 s of socket wait time. Change it with
    `TcpFlowConfig::with_pending_read_timeout` or
    `TlsFlowConfig::with_pending_read_timeout`.
  - WebSocket connections close on an oversize message or a WebSocket protocol
    error.
  - The sip-core User-Agent parser accepts a comment between products, as in
    `Product (comment) Product`.
  - The proxy sends no further forked INVITE once the request is cancelled or a
    branch returns a 2xx.
  - Overload admission keeps a TLS decision cache (4,096 entries, 32 s) and
    replays a cached 503 to a repeated request. Early marking stops above about
    128 new TLS INVITEs per second.
  - `ProxyCoordinator::new` returns an error instead of panicking when it cannot
    start. (#526)

### Fixed

- An answered outbound SIP call that the far end hangs up with a BYE now reaches
  the Orchestrator as `Event::ConnectionEnded` with a normal end, whether or not
  the call went through early media first. The BYE stops the call's media before
  the session layer reports the end, and the adapter reported that media stop as
  `ConnectionFailed` ("SIP media driver failed") instead, so an application
  waiting for `ConnectionEnded` (for example to end a bridged peer leg) never saw
  it. Inbound calls already reported a peer BYE this way. (#520)

- TCP and TLS no longer count time spent waiting on the application against the
  partial-frame deadline. A TLS receive backpressure pause longer than the
  deadline (10 s by default) with part of the next message already buffered
  used to close the connection; the pause now leaves the deadline untouched, and
  the same holds for a slow caller of `TcpConnection::receive_frame`.

  A `user_agent_product` rule in a JSON policy pack now screens only initial
  INVITE, REGISTER and OPTIONS requests by default, so in-dialog BYE, ACK,
  re-INVITE and CANCEL from a matching product still complete. Set the new
  optional rule field `"initial_request_only": false` to screen every request.

  An ingress policy configured for `0.0.0.0` or `[::]` now also applies to a
  listener on a concrete address of the same family, port and transport, unless
  an exact policy exists for that listener. A policy that matches no listener is
  reported with a warning instead of being ignored silently. (#526)

- `rvoip-webex-byova` WebSocket responses that advertise `INPUT_VOICE_DTMF`
  now include `input_handling_config.dtmf_config`, with the same collection
  settings as the gRPC transport: a 3 s inter-digit timeout, `#` to finish and
  up to 32 digits. (#525)

### Documentation

- `PolicyEngine::reload`, `ReloadError::RevisionCapacity` and the
  `rvoip-sip-policy` README explain when the live-revision bound is reached
  (callers that keep a request snapshot, such as the proxy for up to 64 s, keep
  its revision alive), that the error leaves the active pack serving, and how to
  retry. (#526)

## 0.5.3 — 2026-12-03

### Changed

- `rvoip-stir-shaken`: `ShakenVerifier` now requires the PASSporT `x5u` header
  to equal the `Identity` header's `info=` URI, as RFC 8224 §4.1 specifies
  (exact string comparison). A PASSporT whose `x5u` is missing or names a
  different URI is reported as `BadInfo` (436 Bad Identity Info) before any
  certificate is fetched. With the default `VerificationPolicy::Annotate` the
  call still proceeds and the application sees the outcome; only
  `RequireValid` or `StrictReject` reject it. To turn the check off, build the
  verifier with
  `ShakenVerifier::new(resolver, config).danger_allow_x5u_info_mismatch(true)`. (#508)

- The `rvoip-webrtc-stack` examples and interop tests no longer depend on
  `rtc-signal` or `hyper` 0.14. Their SDP signaling helpers (base64 SDP blobs,
  stdin input, local IP discovery and the `POST /sdp` server) now live in the
  crate as `examples/util/signal.rs`, and the HTTP examples run on `hyper` 1.
  Routes, ports and flags are unchanged. This drops `hyper` 0.14 and `h2` 0.3
  from the lockfile, so the release gate's `cargo audit` no longer accepts
  RUSTSEC-2026-0258. Development-only; no library code changes. (#513)

### Fixed

- The RTP transmit buffer no longer panics or mis-sizes its congestion
  window during congestion avoidance when the window is 0 or at least
  65,536 packets. The growth check used to truncate the window to 16 bits. (#507)

- The SDP parser now applies RFC 8866 typed-time units on `r=` lines: `d`, `h`
  and `m` scale the value to seconds (86400, 3600 and 60), so `r=7d 1h 0 25h`
  parses to the same `RepeatTime` as `r=604800 3600 0 90000`. Before, the unit
  was dropped and `7d` read as 7. `parse_time_with_unit` and
  `parse_repeat_time_line` return seconds as documented, and reject an unknown
  unit, trailing characters (`25x`) or a value that overflows u64 once scaled.

  A malformed `r=` line no longer fails a whole SDP body by default. Lenient
  parsing (`parse_sdp`, `SdpSession::from_str`, and so inbound offers) drops the
  line, logs its line number and length at debug level without its value, and
  parses the rest. `parse_sdp_strict` and `SdpParseMode::Strict` still reject it. (#509)

- NOTIFY requests for an accepted subscription now go to the subscriber's
  `Contact` and follow the SUBSCRIBE's `Record-Route` as their `Route`
  (RFC 6665 §4.1.2, RFC 3261 §12.1.1), instead of being sent to the
  subscriber's `From` URI. A re-SUBSCRIBE with a new `Contact` moves later
  NOTIFYs to it. A SUBSCRIBE without a `Contact` keeps the `From` URI as its
  target, and a SUBSCRIBE in a SIPS dialog whose `Contact` is not a SIPS URI is
  answered `400 Bad Request` without keeping any state. (#510)

- The `rvoip-sip` integration tests bind OS-assigned loopback ports instead of
  fixed ones, so two runs of the suite on one host (or tests in different test
  binaries) no longer collide with `Address already in use` or time out talking
  to another run's listener. Library behaviour is unchanged. (#511)

- `rvoip-ice-core` no longer writes a malformed STUN message when a USERNAME
  or other attribute is too long for its 16-bit length field: the length used
  to be cast and wrap. The new `StunMessage::try_encode` returns
  `StunError::Malformed` for a USERNAME over 513 bytes (two maximum-length RFC
  8445 ufrags and the colon), an attribute value over 65,535 bytes, a message
  body over 65,535 bytes, or an ERROR-CODE outside 300-699; `encode` returns an
  empty buffer in those cases. `IceAgent::try_set_remote_credentials` rejects a
  remote ufrag or pwd longer than the RFC 8445 maximum of 256 characters, and
  `set_remote_credentials` ignores such credentials with a warning instead of
  building checks from them. `Credentials::validate` checks the full RFC 8445
  bounds (ufrag 4-256 characters, pwd 22-256). Ordinary WebRTC and SIP ICE
  peers are unaffected. (#512)

- The `rvoip-core` bridge (the media graph and the cross-transport frame pump)
  now treats a frame as RFC 4733 telephone-event (DTMF) only on its source leg's
  negotiated telephone-event payload type, the rule `rvoip-media-core` applies to
  an RTP session's receive path. With telephone-event negotiated on a payload
  type N, frames on N pass through untranscoded and a frame on 101 is the leg's
  media. With none negotiated, 101 is DTMF as before, unless 101 is the leg's
  audio codec: its frames are then routed as that codec's media instead of being
  forwarded as DTMF, and the media graph now admits a codec negotiated on
  dynamic payload type 101.

  `MediaGraphHandle::set_source_telephone_event(Option<TelephoneEventFormat>)`
  records the format a source leg negotiated, and
  `frame_pump::spawn_pump_with_telephone_event` does the same for a frame pump.
  The rule is `frame_pump::bridge_telephone_event_payload_type`, and
  `TelephoneEventFormat` is re-exported from `rvoip_core::bridge`. Recording
  telephone-event on 101 restores the earlier handling of 101 for a leg whose
  audio codec is on 101. (#514)

## 0.5.2 — 2026-12-02

### Changed

- `rvoip-sip-proxy` now applies a configurable policy to an initial
  (out-of-dialog) request that carries a preloaded Route: a Route value that
  remains after the proxy removes its own entry and that names neither a
  configured local URI nor the proxy's Record-Route identity. The default,
  `PreloadedRoutePolicy::Reject`, answers such a request with
  `403 Forbidden`, so the route function always chooses the next hop of a new
  request. `PreloadedRoutePolicy::Strip` removes the foreign Route values and
  forwards to the route function's target. To keep the previous behaviour of
  forwarding to the first preloaded Route, use
  `ProxyRuntimeOptions::with_preloaded_route_policy(PreloadedRoutePolicy::Follow)`,
  or `StatefulProxy::set_preloaded_route_policy` at runtime (for example on
  `ProxyCoordinator::proxy()`). `ProxyRuntimeOptions::with_preloaded_route_hook`
  and `StatefulProxy::set_preloaded_route_hook` decide per request. In-dialog
  requests and Route values produced by the proxy's own Record-Route are
  unchanged. (#495)

- `rvoip-sip` now answers an inbound REFER that the application neither
  accepts nor rejects within the 500 ms decision window with `603 Decline`
  instead of `202 Accepted`. Applications that call `accept_refer` after
  `Event::ReferReceived`, or return `true` from a `CallbackPeer`
  `on_refer_received` hook, are unaffected. To keep the previous behaviour, set
  `Config::auto_accept_unanswered_refer` to `true` (or use
  `Config::with_auto_accept_unanswered_refer(true)`). The `refer_to` reported
  for a SIP or SIPS Refer-To, and used when the REFER is accepted, no longer
  carries embedded URI headers (`?name=value`) other than `Replaces`; the
  unmodified header is still available on the event's `request`. (#495)

- SIP TCP and TLS connections now buffer at most 1 MiB for a single inbound
  message (start line, headers and body). A connection whose next message
  declares or reaches a larger size is closed and its receive buffer released;
  other connections are unaffected. This is a changed default: the previous
  ceiling was the framing limit of 64 KiB of headers plus a 16 MiB body. UDP
  datagrams and WebSocket messages keep their own 64 KiB limits. Set the limit
  with `Config::with_sip_stream_max_message_bytes`, or per transport with
  `TcpFlowConfig::with_max_message_bytes` and
  `TlsFlowConfig::with_max_message_bytes`; pass
  `rvoip_sip_core::framing::MAX_SIP_MESSAGE_BYTES` to restore the earlier
  behaviour. The default is exported as
  `rvoip_sip_transport::DEFAULT_MAX_STREAM_MESSAGE_BYTES`.

  A UDP parse worker now keeps running when handling one datagram panics: the
  datagram is dropped, counted as a parse failure, and logged at warn without
  its contents. Later datagrams are still received. This applies to builds
  where panics unwind; under `panic = "abort"` (the workspace release profile)
  a panic still ends the process.

  The SIP URI, Error-Info and Contact parsers, the Content-Disposition builder
  and the JSON path accessor no longer print to stdout or stderr. The URI and
  Error-Info paths used to write rejected input there; the remaining notes are
  `tracing` debug events that carry no message content. (#496)

### Fixed

- The SIP header parser now limits how deeply comments may nest in headers
  such as `Server`, `User-Agent` and `Retry-After`. A comment nested deeper
  than `MAX_COMMENT_DEPTH` (32 levels, in `rvoip_sip_core::parser::quoted`) is
  rejected instead of being parsed recursively without limit. The rest of the
  message still parses; the affected header is kept as received
  (`TypedHeader::Other`) rather than as a typed value. Real comments nest one
  or two levels, so valid headers are unaffected. (#486)

- SDP parsing now returns an error, instead of panicking, when a number does
  not fit its type. This covers `r=` repeat times and other typed-time values
  (including the `d`/`h`/`m`/`s` unit conversion, which is now checked) and the
  layer counts in a video `scalability-mode` value. An inbound offer with such a
  value is rejected like any other malformed SDP. Values that fit, up to
  `u64::MAX` seconds and `u32::MAX` layers, parse as before. (#487)

- Malformed DTLS handshake and record input to the retained in-house DTLS
  parsers in `rvoip-rtp-core` (`rvoip_rtp_core::dtls`) now returns an error
  instead of panicking. Every handshake, handshake-header and extension parser
  checks each length field before reading it. ClientHello and ServerHello parse
  extensions only inside the declared extensions block. Handshake bodies with
  trailing bytes, and a ServerKeyExchange with a truncated signature, are
  rejected. The CBC record decryptor returns an error for an empty record, a
  record shorter than its MAC, or a key or IV of the wrong length. The
  `dtls-webrtc` DTLS-SRTP path is unchanged. (#488)

- `media_quality()` no longer reports received RFC 4733 telephone-event (DTMF)
  packets as lost. They share the stream's RTP sequence numbers, so they now
  count in `packets_received` and take part in loss, duplicate and reorder
  tracking, on both media executors. They are still kept out of audio decoding,
  are not used as jitter samples, and DTMF events are delivered as before.
  Previously every digit received read as a few percent of packet loss and a
  lower MOS. (#492)

- `AudioSender::send` and `EndpointAudioSender::send` apply back-pressure
  instead of ending outbound audio. When a call's bounded outbound queue (nine
  20 ms frames plus the one being sent) is full, `send` now waits for room for
  up to the new `Config::audio_send_timeout` (default 60 ms, three frame
  periods), so a producer faster than real time, such as TTS or a file reader,
  is paced instead of refused. A queue that stays full past the wait refuses
  only that frame, with `SessionError::Timeout` instead of a redacted
  `SessionError::Other`, and the stream stays open: previously the first full
  queue closed and flushed it, and every later `send` failed for the rest of
  the call. New `send_timeout` and `try_send` methods on both senders return
  the typed `AudioSendError::Overloaded { capacity_frames, pending_frames }`.
  In `rvoip-audio-send-queue`, a full queue no longer closes it: `try_send`
  returns `Overloaded` and stays open, and the new `Sender::send` /
  `Sender::send_timeout` wait for capacity. A media failure or the end of the
  call still ends the stream as before. (#493)

- The `rvoip-rtp-core` adaptive jitter buffer (`AdaptiveJitterBuffer`) now
  compares RTP sequence numbers and timestamps with serial-number arithmetic
  (RFC 3550, RFC 1982). Wrap-around at 65535 -> 0 and `u32::MAX` -> 0, and
  extreme values, no longer overflow in debug builds or mis-order packets: a
  packet from before a wrap plays before one after it, a full buffer drops its
  oldest packet rather than its numerically lowest one, and the jitter estimate
  across a timestamp wrap is the real step. A sequence-number jump backwards
  beyond the reorder window is confirmed by a second consecutive packet, after
  which the buffer resynchronizes on the new numbering (RFC 3550 §A.1).

  The RTP payload type decoded as RFC 4733 telephone-event (DTMF) is now
  configurable. `UdpRtpTransport` and `RtpSession` gain
  `set_telephone_event_payload_type(Option<u8>)` and
  `telephone_event_payload_type()`; the `rvoip-rtp-core` default stays 101.
  `rvoip-media-core` sets it per session from its negotiated media: the
  telephone-event payload type recorded with `MediaConfig::with_telephone_event`
  (which `rvoip-sip` sets from the SDP answer) when there is one, otherwise 101
  as before, except when 101 carries the session's negotiated audio codec.
  Telephone events on a negotiated payload type other than 101 are now decoded
  as DTMF, and payload type 101 carrying a negotiated codec is now delivered as
  that codec's media instead of being decoded as DTMF. Opus and AMR accept 101
  as their dynamic payload type. Telephone events on the decoded payload type
  are still counted in the stream statistics. Sessions that negotiate
  telephone-event on 101, or none, are unchanged. (#497)

### Security

- Dependency policy accepts RUSTSEC-2026-0620 (`curve25519-dalek` 4.1.3, AVX-512
  backend) in `deny.toml` and the release gate's `cargo audit`. The crate arrives
  only through `dtls` -> `x25519-dalek` 2.0.1. The affected backend is selected
  only by nightly builds on AVX-512IFMA/VL CPUs, rvoip builds on stable, and the
  x-only multiplication that x25519 key agreement uses is unaffected. The entry
  goes once `dtls` ships on `curve25519-dalek` >= 5.1.

  The release gate's `cargo audit` also accepts RUSTSEC-2026-0258 (`h2` 0.3.27,
  a low-severity HTTP/2 denial of service). It arrives only through the
  `rtc-signal` dev-dependency of `rvoip-webrtc-stack`, via `hyper` 0.14, which
  cannot use the patched `h2` 0.4.16; nothing that ships depends on it. The entry
  goes once that dev-dependency is replaced or moves to `hyper` 1. (#498)

- `rvoip-stir-shaken` no longer trusts any certificate by default, and its
  certificate fetch can no longer be pointed at internal addresses.

  **Behaviour change.** A `ShakenVerifier` with no STI-CA trust anchors (the
  `ShakenVerifierConfig::default()` case) now returns
  `VerificationOutcome::BadChain` for every PASSporT; restore the old
  behaviour with `ShakenVerifierConfig::default().danger_accept_any_certificate()`.
  `ReqwestCertResolver` no longer follows redirects (allow them with
  `with_max_redirects(n)`) and refuses non-public addresses (allow them with
  `danger_allow_non_public_addresses(true)`). It fetches over https only and
  ignores system proxies. With no host allow-list set, any public host is
  allowed; an explicitly empty `with_allowed_hosts` list refuses every host.

  `ShakenVerifier` now fails closed. With no trust anchors configured it
  fetches nothing. Previously an empty trust store skipped chain validation,
  so a PASSporT signed with any self-signed certificate verified as `Valid`
  at any attestation level. Install anchors with
  `ShakenVerifierConfig::with_trust_anchors`. The opt-out is also available as
  `TrustStore::danger_accept_any_certificate()`. The verifier also checks the
  `orig`/`dest` claims and `iat` freshness before it fetches the certificate,
  so a stale or mismatched PASSporT never triggers a fetch.

  `ReqwestCertResolver` treats the `info=` URL as untrusted. It refuses
  loopback, private, link-local, unique-local, multicast, unspecified and
  other non-public addresses, including IPv4-mapped and IPv4-compatible IPv6
  forms. It checks the addresses it actually connects to, so DNS rebinding
  does not get around the check. It applies a 2 s connect timeout and a 5 s
  total timeout, and aborts a body over the 256 KiB cap while reading it
  instead of after buffering it. New builder methods make each limit
  configurable: `with_timeout`, `with_connect_timeout`, `with_max_redirects`
  (every hop is re-validated), `with_allowed_hosts`, and
  `danger_allow_non_public_addresses` for a certificate repository on a
  private network. (#499)

- rvoip-ice-core's STUN parser now ignores every attribute that follows
  MESSAGE-INTEGRITY, apart from MESSAGE-INTEGRITY-SHA256 and FINGERPRINT, and
  every attribute that follows MESSAGE-INTEGRITY-SHA256, apart from FINGERPRINT
  (RFC 8489 §14.5/§14.6). Before, such attributes (USE-CANDIDATE, PRIORITY,
  ICE-CONTROLLING/CONTROLLED, USERNAME, XOR-MAPPED-ADDRESS) were treated as
  authenticated even though the HMAC does not cover them. ERROR-CODE values
  outside class 3-6 / number 0-99 are now dropped instead of being folded into
  another code. The ICE agent also caps the peer-reflexive candidates it learns
  from inbound checks at 64 by default
  (`DEFAULT_MAX_PEER_REFLEXIVE_CANDIDATES`); past the cap, checks from further
  unknown sources are still answered but learn nothing, and `0` disables
  learning. Set it with `IceAgent::set_max_peer_reflexive_candidates`, or in
  rvoip-sip with the new `Config::ice_max_peer_reflexive_candidates` field; to
  keep the previous unbounded behaviour, set it to `usize::MAX`. (#501)

- **Behaviour change: symmetric RTP now latches by policy.** The new default,
  `SymmetricRtpLatchPolicy::LearnAtSetup`, changes two things:

  - plain RTP from a source other than the exact signalled address now needs a
    three-packet same-SSRC probation run before it is delivered and becomes the
    outbound destination, and learning happens only at call setup or after the
    signalled address changes;
  - a latched call no longer moves to another IP until the signalled address
    changes, or `SymmetricRtpPolicy::allow_ip_change` is set. Same-IP port
    rebinds keep the existing `SymmetricRtpPolicy` limits (probation and
    `max_rebindings`).

  To restore the old first-packet-wins behaviour, set
  `SymmetricRtpLatchPolicy::Any`, for example
  `SipRuntimeConfig::default().with_symmetric_rtp_latch_policy(SymmetricRtpLatchPolicy::Any)`.

  Before this change, the first packet from any source could set a call's
  symmetric-RTP latch and become the outbound destination, and every re-INVITE
  reopened that window. The default `LearnAtSetup` latches:

  - the signalled address at once;
  - any source whose packets pass SRTP authentication at once;
  - plain RTP from any other port or IP only after the same-SSRC probation run
    (three packets by default, which are not delivered).

  Learning happens only at call setup and after the signalled address really
  changes, as with Asterisk's `strictrtp`. A re-INVITE that repeats the
  signalled address keeps the established latch and does not reopen learning.
  The signalled address reclaims a latch learned elsewhere. With nothing
  signalled yet, the first valid packet still latches, and the latch is checked
  again as soon as an address is signalled.

  Unencrypted RTP can still lose a race during the setup-time learning window
  to an off-path sender that completes probation before the real peer's first
  packet arrives; a packet from the exact signalled address then takes the
  latch back. SRTP or ICE closes this window.

  Stricter policies are opt-in:

  - `NatAware` learns plain RTP from another IP only when the signalled address
    is private, shared (CGNAT), link-local or unspecified;
  - `SignalledOrAuthenticated` learns only the signalled IP or SRTP-authenticated
    sources;
  - `SignalledIpOnly` learns only the signalled IP.

  `Any` is the old first-packet-wins behaviour.

  Set the policy with `SipRuntimeConfig::with_symmetric_rtp_latch_policy` in
  rvoip-sip, `MediaSessionController::with_symmetric_rtp_latch_policy`,
  `RtpSession::set_symmetric_rtp_latch_policy` or
  `UdpRtpTransport::set_symmetric_rtp_latch_policy`.

  Inbound SRTP now commits its replay window only after the source check, so a
  replayed copy from another source no longer consumes the genuine packet's
  index or passes rebinding probation. RTCP from unexpected sources, both on
  the RTCP port and multiplexed, is now dropped before SRTCP or the session
  sees it, so off-path RTCP (a BYE, for example) no longer ends the stream. (#502)

- **Behaviour change: inbound SUBSCRIBE is now refused (`403 Forbidden`) by
  default.** To restore the previous behaviour, set
  `SubscriptionPolicy::accept_all()` (add `.with_max_expires_secs(86400)` for the
  old one-day maximum) with `Config::with_sip_subscription_policy` (`rvoip-sip`)
  or `DialogConfig::with_subscription_policy` (`rvoip-sip-dialog`), or opt in per
  event package with `SubscriptionPolicy::default().accept_event_packages(["presence"])`.

  Inbound SUBSCRIBE requests are now admitted by a policy, and the subscriptions
  they create are freed when they end. Before, any party that could reach a
  `UnifiedCoordinator` (or a `rvoip-sip-dialog` `SubscriptionManager`) got
  `200 OK` for the `presence`, `dialog`, `message-summary` and `refer` event
  packages with up to a one-day `Expires`, and the subscription dialog stayed in
  memory after it was unsubscribed, expired or terminated, so a stream of
  anonymous SUBSCRIBEs grew memory without bound.

  The new `Config::sip_subscription_policy` (`rvoip-sip`), also
  `DialogConfig::subscription_policy` and `SubscriptionManager::set_policy`
  (`rvoip-sip-dialog`), takes a `SubscriptionPolicy`. Its default rejects every
  new subscription with `403 Forbidden` and keeps no state, caps a granted
  `Expires` at 3600 seconds, and holds at most 1024 subscriptions, 64 per source
  IP, answering `503` with `Retry-After` beyond a cap. An in-dialog SUBSCRIBE now
  refreshes the existing subscription, and `Expires: 0` removes it; neither
  creates a second dialog. Applications can decide each request with
  `SubscriptionManager::set_subscribe_authorizer`. REFER transfers (RFC 3515
  implicit subscriptions) and outbound subscriptions are unchanged. The API is
  unchanged; only the default admission differs. (#503)

## 0.5.1 — 2026-11-25

### Fixed

- Correct the managed MoQ relay test's assumption that the first subscriber
  always sees an empty cache. It accepts either valid startup mode while
  retaining exact audio, retained-fetch, and cleanup assertions. Runtime
  behavior is unchanged; deterministic transport tests cover cold fallback.

### Added

- Add UDP TURN allocation and relay media transport, per-contact Amazon Connect
  credentials from Chime JOIN_ACK or the configured control endpoint, configurable
  relay-only ICE, bounded allocation/send/close operations, and allocation cleanup.
  Regular regression tests and runnable examples check relay nomination, exact
  bidirectional packets, invalid credentials, fallback, cleanup, and direct ICE
  with an empty ICE-server list. TCP/TLS TURN and credential replacement during an
  established contact remain outside this implementation. (#482)

- Patch releases can explicitly select `release-patch-smoke` to run regular unit,
  integration, regression, example, and doc tests, including direct ICE and TURN
  relay checks, without benchmark, soak/load, or extended release jobs. Package
  verification and signed exact-commit evidence remain required. Reports disclose
  the reduced scope and mark performance qualification NOT RUN; feature and
  breaking releases retain full qualification. (#484)

### Documentation

- The rvoip-sip README, release checklist, compatibility and RFC matrices,
  security posture, topology profiles, interop plan, PBX lab README, and
  `docs/CARRIERS.md` now cite the published 0.5.0 qualification (run
  45304004340), including the first protected evidence for the Asterisk and
  FreeSWITCH RTCP and session-timer cells and the RFC 7501/7502 benchmark rates.
  Its reports are archived under
  `crates/sip/rvoip-sip/docs/releases/qualification/20261124T012650Z-45304004340`. (#474)

- The 0.5.0 RFC 7501/7502 benchmark report (IETF format) is now in the
  repository, in the 0.5.0 qualification archive, and linked from the README,
  the rvoip-sip README and `RFC7502_BENCHMARK.md`. It covers the sustained
  Session Establishment Rates of rvoip-bench-uas on one c8i.4xlarge, the test
  setup, every search trace, the RFC 6076 metrics, and the R4 overload and
  recovery trial. The README adds a short "Performance at a glance (0.5.0)"
  table from the same evidence. (#481)

## 0.5.0 — 2026-11-23

### Highlights

0.5.0 is a breaking minor release about carrier-scale throughput and overload
behaviour, and it moves the whole dependency set forward. A new opt-in media
executor, `MediaExecutorConfig::v2()`, runs
media on dedicated, CPU-pinned lanes sized by a host plan. Receive loops and
paced sends run inside one poller per lane; inbound SRTP is authenticated,
decoded and delivered inline on the socket owner and RTP is sent
synchronously; lanes wake on a 2 ms tick and keep their deadlines in a timing
wheel; SRTP, RTCP and receive statistics stay with the socket owner; per-call
hot state is packed into a few cache lines; per-call sends and receives are
fired from a per-lane call table; and the SIP inbound pump runs fused on the
socket owner with zero-copy playout. `MediaExecutorConfig::v1()`, the per-call
task graph, remains the default: nothing changes unless an application
installs v2. SIP is hardened for overload and call lifecycle: TLS flows apply
back-pressure instead of dropping responses or closing, transaction/TU
deadlocks are fixed, new dialog-forming INVITEs can be shed with a stateless
503 before any state exists, hangup and crossed-BYE races end calls cleanly,
ownerless sessions are swept, and overload rejections carry `503` with
`Retry-After`. Signaling and media hot paths copy, lock and scan less per
call, and media graphs that bridge a SIP leg to an in-process AI run on that
leg's media lane. The executor v2 CPU-per-call figures below were measured on
Xeon 6 SMT in production; load qualification of executor v2 is part of the
0.5.0 release run.

0.5.0 is the first release gated on an RFC 7501/7502 SIP benchmark. Every
release confirms the recorded Session Establishment Rates and RFC 6076
latencies of `rvoip-bench-uas`, a terminating UAS on executor v2, on a
pinned AWS testbed. On a c8i.4xlarge (16 vCPU) device under test, the rates
are R1 8,348, R5 8,256 and R2 1,124 sessions/s. They come from
a full search on an earlier 0.5 candidate (run 45065590604), re-scored after
harness fixes; its RFC 7502-style report is in that run's evidence.

Two contact-centre adapters arrive: the experimental `rvoip-webex-byova` for
Webex Contact Center BYOVA, and the developer-preview `rvoip-amazon-a2a` for
Amazon Connect external agents (A2A). Neither has been qualified against live
Cisco or Amazon traffic yet.

The minimum supported Rust version is 1.95 (was 1.91), and the dependencies
held back in 0.4 move in this release, among them nom 8, axum 0.8, the
RustCrypto wave with rand 0.10, prost and tonic 0.14, jsonwebtoken 12,
reqwest 0.13, sqlx 0.9 and web-transport 0.13. Where their types are in
rvoip's public API, Breaking changes has an entry with the migration. Three
changes matter even to code that never names those crates:

- **metrics 0.24 and OpenTelemetry 0.33.** rvoip emits into the recorder and
  global provider the application installs. Install a metrics 0.24 recorder
  and an OpenTelemetry 0.33 provider, or rvoip's metrics and spans silently
  disappear.
- **WebRTC on `rtc` 0.21.1.** `rvoip-rtc` is rebased onto upstream `rtc`
  0.21.1. Create data channels before the offer, and give the relay-only ICE
  policy a TURN server.
- **An explicit rustls provider.** Every rustls client and server rvoip
  builds names ring, so an application that links both rustls providers no
  longer panics at its first TLS connection.

CI now runs every feature-gated test. Every `required-features` target and
cfg-gated test file is run or built by a CI gate (51 such targets had none),
a policy test fails on any new gap, and a workspace-wide `--all-features`
clippy gate runs on every PR and on main. `cargo test --workspace
--all-features` passes.

### Breaking changes

Each item has a one-line migration.

- **`Require: replaces` is answered with 420 Bad Extension** (#379). rvoip
  does not perform RFC 3891 dialog replacement, so the default
  `Config::uas_capabilities` no longer claims the `replaces` option tag. A
  request that requires it, such as an INVITE that asks to replace one of
  this endpoint's dialogs, is rejected as RFC 3261 §8.2.2.3 requires. It
  used to be processed as an unrelated new call. Attended transfer where
  rvoip is the transferee (an inbound REFER, then an INVITE with Replaces
  sent to the target) is unaffected. Migration, for an application that
  performs the replacement itself:
  `config.uas_capabilities.supported_extensions.push("replaces".into());`.
- **`RejectReason` gains `ServiceUnavailable { retry_after_secs }`** (#355).
  `rvoip-core-traits`' `RejectReason` is not `#[non_exhaustive]`. rvoip-sip
  answers it with `503 Service Unavailable` and `Retry-After`; QUIC,
  WebTransport and WebSocket map it to 503. Migration: add an arm (or a
  wildcard) to exhaustive `match`es on `RejectReason`.
- **`rvoip_sip::state_table::EventType` gains `Dialog100Trying` and
  `CancelAfterTrying`** (#348). The enum is not `#[non_exhaustive]`.
  Migration: add the two arms to exhaustive `match`es; custom state tables
  without the new rows keep their behaviour, and `CancelAfterTrying` is
  derived by the executor and cannot be submitted as an event.
- **`rvoip_sip_dialog::transaction::transport::TransportManagerConfig` gains
  the public fields `tls_flow` (#338), `new_call_admission` (#350) and
  `tcp_flow`.**
  Migration: add them to struct literals, or end the literal with
  `..Default::default()`.
- **`rvoip_sip_dialog::dialog::Dialog` gains the public field
  `tls_proxy_flow`**, a process-local `Option<TlsProxyFlowBinding>` that is
  never serialized. Migration: add `tls_proxy_flow: None` to struct
  literals, or construct dialogs with `Dialog::new`.
- **`rvoip_harness::InProcessAiConfig` is `#[non_exhaustive]`** and gains
  `gated_input` (#349). Code outside the crate can no longer build it with a
  struct literal, `..Default::default()` included. Migration: start from
  `InProcessAiConfig::default()` and set fields, or chain `with_codec`,
  `with_media_queue_capacity`, `with_event_queue_capacity`,
  `with_lifecycle_ack_timeout`, `with_terminal_history_capacity` and
  `with_gated_input`.
- **`CrossBridgeHandle::new` and `CrossBridgeHandle::with_swap_channels` take
  the pumps' `JoinHandle<()>`s** instead of `AbortHandle`s, so `stop()` can
  await the pumps' exit (#340). Migration: pass the `JoinHandle`s that
  `bridge::frame_pump::spawn_pump` returns instead of calling `abort_handle()`
  on them.
- **rvoip-sip's inbound `ConnectionAdapter::end` can return an error after the
  call ended** (#355). Once its hangup join passes the configured bound it
  fails; `Ended` has already been delivered and the call is reclaimed in the
  background. On a draining adapter, `end` now fails before it retires the
  route. Migration: treat that error as "ended, cleanup continuing", and tune
  the bounds with `Config::with_session_cleanup`.
- **A call whose media a peer BYE stopped first now ends as
  `AdapterEvent::Ended { Normal | Cancelled }`** instead of `Failed { "SIP
  media driver failed" }` (#355). Migration: stop treating that failure as a
  remote hangup; for a genuine media failure the terminal is now published
  before the BYE confirmation is joined.
- **`rvoip_webrtc::WebRtcConfig` gains the public field
  `inbound_frame_queue_capacity`.** Migration: add it to struct literals, or
  end the literal with `..WebRtcConfig::default()`.
- **rvoip-core may publish terminal events of different connections in a
  different order than the adapter reported them** (#345). Per-connection
  order is unchanged, and `AdapterLifecycleSink::deliver_terminal` now returns
  once core has retired the connection and owns its teardown, rather than
  after media cleanup. Migration: do not rely on terminal ordering across
  connections, or on media cleanup having finished when `deliver_terminal`
  returns.
- **`RvoipError` gains `OutboundTerminalPublishedDuringActivation`.** The
  enum is not `#[non_exhaustive]`. rvoip-sip returns it from outbound
  activation (and so from `PreparedOutboundConnection::commit` and
  `originate_connection`) when the call ended during activation and its own
  terminal event was already published. Migration: add an arm (or a
  wildcard) to exhaustive `match`es on `RvoipError`, and do not report a
  second failure for that connection.
- **`RvoipError` gains `OutboundPeerUnavailableBeforeWrite`.** The enum is
  not `#[non_exhaustive]`. rvoip-sip returns it when an outbound call's
  `OutboundPeerLease` refuses dispatch, before any INVITE is sent.
  Migration: add an arm (or a wildcard) to exhaustive `match`es on
  `RvoipError`.
- **`Transport` gains `WebexByova` and `AmazonA2a`** for the new Webex
  Contact Center BYOVA and Amazon Connect A2A adapters. Migration: add a
  wildcard arm to `match`es on `Transport`, which is now
  `#[non_exhaustive]`.
- **`rvoip_vapi::raw_session` is removed** (`RawVapiSession`,
  `RawVapiItem`). It opened an ordered, unpaced Vapi socket outside the
  Orchestrator. Migration: originate or attach the call through
  `VapiAdapter` with `VapiCallOptions::with_media_delivery(VapiMediaDelivery::Ordered)`,
  bridge it through the Orchestrator, and read `VapiOrderedEvent`s from
  `VapiAdapter::take_ordered_events` (or `VapiAgentCall::take_ordered_events`);
  audio arrives unpaced and in order on the bridged media path.
- **`rvoip_core::MediaGraphPolicy` gains the public field
  `backpressure_stall_timeout`** (default `None`, unchanged behaviour).
  Migration: add `backpressure_stall_timeout: None` to struct literals, or end
  them with `..Default::default()`.
- The unreleased `rvoip-webex-byob` prototype crate is renamed
  `rvoip-webex-byova` (Cisco's term) before its first release. Migration for
  path or Git users: rename the dependency and `rvoip_webex_byob` paths.

- **The minimum supported Rust version is 1.95** (was 1.91). The toolchain
  file, every CI and release workflow, and the AWS release workers move to
  Rust 1.95.0. Migration: build with Rust 1.95 or newer. (#415)

- **parking_lot 0.12 → 0.13 in public fields.** `rvoip-media-core`'s
  relay-controller `vad`/`agc`/`aec` handles, `rvoip-websocket`'s adapter
  `bridge` and `rvoip-webrtc`'s media-source `last_payload` are
  `parking_lot` 0.13 locks. Migration: depend on parking_lot 0.13 where you
  name those types. (#415)

- **`rvoip-amazon-connect`'s `aws-control` feature moves to aws-config
  1.13 / aws-sdk-connect 1.226 / aws-smithy-types 1.9** (still exact pins).
  `AwsConnectStarter::new` takes an aws-config 1.13 `SdkConfig`.
  Migration: load your `SdkConfig` with aws-config 1.13. (#415)

- **`rvoip-users-core` and `rvoip-vcon-postgres` move to sqlx 0.9.**
  `SqliteUserStore::pool`/`from_pool`, `PostgresUserStore::pool`,
  `AuthenticationService::set_pool`, `PostgresVconStore::new`/`pool` and
  `users_core::Error::Database` now carry sqlx 0.9 types. Migration: move
  your own sqlx dependency to 0.9 when you pass pools in or match on the
  database error. (#415)

- **jsonwebtoken 10 → 12** (security). jsonwebtoken types are part of these
  APIs: `rvoip-vcon`'s `TrustedKey`, `JwsProtectedHeader::alg`, `sign_jws`
  and `verify_jws`; `rvoip-auth-core`'s `JwtValidator::from_decoding_key` /
  `with_algorithm`, `JwksJwtValidator::new_with_validation` /
  `with_algorithms` and `DpopValidator::with_algorithms`; `rvoip-users-core`'s
  `JwtIssuer::algorithm` / `decoding_key`; and `rvoip-webex-byova`'s
  `WebexJwsConfig::algorithms`. `jsonwebtoken::Algorithm` is now
  `#[non_exhaustive]`. Migration: move your own jsonwebtoken dependency to 12
  and add a wildcard arm to `match`es on `Algorithm`. (#420)

- **`rvoip_auth_core::JwtValidator::from_hmac_secret` returns
  `Result<Self, BearerAuthError>`.** jsonwebtoken 12 refuses empty HMAC
  keys, so an empty secret is now `BearerAuthError::Unavailable` at
  construction instead of a validator that accepts tokens signed with an
  empty key. `rvoip-users-core`'s `JwtIssuer::new` likewise returns
  `Error::Config` for an empty HS256 `signing_key`. Migration: add `?` (or
  handle the error) after `from_hmac_secret(...)`. (#420)

- **prost 0.13 → 0.14 and tonic 0.12 → 0.14.** The generated types in
  `rvoip_webex_byova::grpc::wire` (feature `grpc`) and
  `rvoip_amazon_connect::signaling::proto` implement prost 0.14's `Message`,
  and `WebexByovaGrpcService::into_server` returns a tonic 0.14
  `VoiceVirtualAgentServer`. Migration: move your own prost / tonic
  dependencies to 0.14 (tonic 0.14 needs `tonic-prost` next to it for
  generated clients); `tonic::transport::server::TcpIncoming::from_listener`
  is now `TcpIncoming::from(listener)`. (#421)

- **axum 0.7 → 0.8 and axum-server 0.8 → 0.9.** `rvoip-users-core`'s
  `api::create_router` / `create_router_with_state` /
  `into_peer_aware_make_service` / `ApiMakeService` and `rvoip-scim`'s
  `ScimService::router` return axum 0.8 types. Routes now use axum 0.8's
  `{id}` path syntax; the old `/:id` form panics when a router is built.
  Migration: move your own axum dependency to 0.8 (and axum-server to 0.9)
  before merging or nesting these routers, and write any routes you add as
  `/{param}`. (#422)

- **cpal 0.15 → 0.18.** `rvoip-webrtc`'s `CpalAudioSource::new_with_device`
  and `CpalSpeakerSink::new_with_device` (feature `client-cpal`) take a
  cpal 0.18 `Device`. Migration: depend on cpal 0.18; `Device::name()` is
  now `Device::description()?.name()` and `SampleRate` is a plain `u32`. (#426)

- **metrics 0.23 → 0.24 and OpenTelemetry 0.32 → 0.33.** rvoip emits into
  whatever metrics recorder and OpenTelemetry global provider the
  application installs, and those are keyed to the crate's semver line.
  Migration: install a metrics 0.24 recorder (metrics-exporter-prometheus
  0.18) and an OpenTelemetry 0.33 provider (tracing-opentelemetry 0.34), or
  rvoip's metrics and spans silently disappear. (#426)

- **ordered-float 4 → 5 in `rvoip-sip-core`.** `Contact::q`,
  `Address::q`, `AcceptLanguage`'s `q`, and `Timestamp::new` / `value` /
  `delay` / `set_value` / `set_delay` use ordered-float 5's `NotNan`.
  Migration: depend on ordered-float 5 where you name `NotNan`. (#426)

- **quick-xml 0.41 → 0.42 in `rvoip-sip-registrar`.** `RegistrarError`
  implements `From<quick_xml::Error>` for quick-xml 0.42. Migration: move
  your own quick-xml dependency to 0.42 if you rely on that conversion. (#426)

- **redis 0.27 → 1.x in `rvoip-redis`.** `RedisAuthError::Redis` wraps a
  redis 1.x `RedisError`. Migration: depend on redis 1 when you match on
  the wrapped error's kind (`ErrorKind::IoError` is now `ErrorKind::Io`). (#426)

- **`rvoip_core_traits::Transport` is `#[non_exhaustive]`**, so later
  transports are no longer breaking changes. Migration: add a wildcard arm
  to `match`es on `Transport` outside `rvoip-core-traits`. (#426)

- **reqwest 0.12 → 0.13.** `rvoip_oidc::OidcProvider::from_metadata` takes a
  reqwest 0.13 `Client`. rvoip builds reqwest with `rustls-no-provider` on
  the workspace's ring rustls provider: every rvoip client constructor
  installs ring as the process-default provider when none is installed yet,
  and reqwest 0.13 verifies server certificates with the platform verifier
  (the OS trust store) instead of the bundled webpki roots. Migration: build
  the client you pass to `from_metadata` with reqwest 0.13; an application
  that wants another rustls provider installs it before creating rvoip
  clients. (#427)

- **nom 7 → 8 in rvoip-sip-core.** The public parser functions (about 220
  returning `nom::IResult` / `ParseResult`) keep their signatures, but the
  `nom::IResult`, `nom::Err` and `nom::error::Error` types in them are now
  nom 8's. So are the `rvoip_sip_core::parser::{NomError, ErrorKind,
  ParseError}` re-exports, the `ParseResult` aliases, and the `From` impls on
  `rvoip_sip_core::Error` for `nom::Err<…>` and `NomError<&[u8]>`.
  `comma_separated_list0`, `comma_separated_list1` and
  `semicolon_separated_params0` still return `impl FnMut`. Migration: callers
  that compose sip-core parsers with their own nom combinators must use nom 8
  and call `.parse(input)` (with `nom::Parser` in scope) instead of
  `combinator(…)(input)`; callers that only call sip-core parsers need no
  change. (#428)

- **rand 0.8 → 0.10.** `rvoip_rtp_core::RtcpIntervalParams::randomized`
  takes any rand 0.10 `Rng` (the rand_core trait formerly called
  `RngCore`). Migration: pass a rand 0.10 generator, such as `rand::rng()`. (#429)

- **validator 0.20 → 0.21.** `rvoip_users_core::validation::ValidatedCreateUserRequest`
  implements validator 0.21's `Validate`. Migration: depend on validator 0.21
  if you call `.validate()` through your own validator import. (#429)

- **web-transport 0.13 in the MoQ crates; `NegotiatedTransport` carries the
  raw-QUIC URL.** web-transport 0.13 raw-QUIC sessions have no CONNECT
  request, so `rvoip_moq_transport::session::NegotiatedTransport` gains
  `raw_quic_url: Option<Url>` (set by `NegotiatedTransport::raw_quic`) and is
  `Clone` instead of `Copy`; `rvoip-moq-native` fills it with the dialed
  target or the accepted server name. `Writer::stopped` returns the widened
  `Option<u32>` stream error code, and `SessionConnection` and the
  `Session::connect*` / `accept*` functions take web-transport 0.13 sessions.
  Migration: move to web-transport 0.13, build raw-QUIC values with
  `NegotiatedTransport::raw_quic(protocol, url)` and `.clone()` a
  `NegotiatedTransport` where it used to be copied. (#433)

- `rvoip-rtc` (library name `rtc`) is rebased from upstream `rtc` 0.20.0-alpha.1
  onto `rtc` 0.21.1, and its `rtc-*` dependencies move to the exact 0.21.1
  releases. The rvoip patches it still needs are kept and the ones upstream now
  ships are dropped (see the crate's `RVOIP_PATCHES.md`). Its public API is now
  upstream 0.21's, which is not source compatible with 0.20: `RTCPeerConnection`
  is no longer generic over its interceptor chain, `RTCPeerConnectionBuilder::build`
  and the calls that act at a point in time (`set_local_description`,
  `set_remote_description`, `RTCRtpSender::write_rtp`, `write_rtcp`, data-channel
  `send`/`send_text`, `get_stats`) take an `Instant`, `poll_read` yields a
  `TaggedRTCMessage`, `RTCDataChannelId` is a connection-local `usize` handle
  rather than the SCTP stream id, settings are built with `SettingEngineBuilder`,
  and cryptography goes through a per-connection `RTCCryptoProvider`. The
  `openssl`, `vendored-openssl` and `pem` features are removed; `crypto-ring`
  (the default) and `crypto-aws-lc-rs` replace them. `rvoip-webrtc-stack`'s
  `PeerConnectionBuilder` loses its interceptor type parameter, and its
  `DataChannel::id` is now that per-connection handle; the new
  `DataChannel::stream_id` returns the SCTP stream id both peers share.

  Two behaviours change for every user, including code that only uses
  `rvoip-webrtc`:

  - **Create data channels before the offer.** SCTP is no longer started for a
    media-only session, so a data channel opens only on a session whose offer
    carried it. Migration: call `create_data_channel` before
    `create_offer`; a channel added to an established media-only session needs
    a renegotiation (a new offer/answer) before it opens.
  - **Relay-only ICE needs a TURN server.** A peer connection with
    `IceTransportPolicy::Relay` and no TURN server is rejected when it is
    built. Migration: configure a TURN server with the relay policy, or use the
    default `All` policy.

  To migrate code that uses `rvoip-rtc` directly, follow upstream's
  [crypto-provider migration guide](https://github.com/webrtc-rs/rtc/blob/master/docs/crypto-provider-migration.md):
  drop the interceptor type parameter, pass `Instant::now()` where a call now
  asks for the time, destructure `TaggedRTCMessage { message, .. }` from
  `poll_read`, replace `SettingEngine::set_*` calls with
  `SettingEngineBuilder::new().with_*(..).build()`, store data-channel ids as
  `RTCDataChannelId`, and enable `crypto-aws-lc-rs` instead of the removed
  `openssl` features if you need a non-`ring` backend. For
  `rvoip-webrtc-stack`, write `PeerConnectionBuilder<A>` instead of
  `PeerConnectionBuilder<A, I>` (`with_interceptor_registry` now takes a
  `Registry`), and compare `DataChannel::stream_id` rather than `id` across
  peers. Configure a TURN server with `IceTransportPolicy::Relay`. (#434)

### Dependencies

0.5.0 takes the full dependency set. The upgrades whose types are in rvoip's
public API, and the larger ones, have their own entries under Breaking
changes and Changed. This section is the low-risk part of the grouped
dependabot update (#298). No public API changes: none of the crates below
has a type in a published rvoip API.

- **thiserror** 1.0 → 2.0 across the workspace.
- **base64** 0.22 → 0.23 and **pem** 3 → 4 (pem 4 only moves to base64 0.23).
- **config** 0.14 → 0.15 in `rvoip-infra-common`. `ConfigLoader` moves from
  the removed `Config::merge` to the builder API with the same layer order
  (base file, environment file, `NAME__` environment variables) and the same
  per-stage error messages; new tests pin both. Upstream, 0.15 drops 0.14's
  case folding of file keys, so TOML keys match case-sensitively again;
  environment variable keys are still lowercased.
- **socket2** 0.5 → 0.6, **webpki-roots** 0.26 → 1.0, **rustls-native-certs**
  0.7 → 0.8 (`rvoip-moq-native` still fails on any platform-certificate load
  error), **tower-http** 0.6 → 0.7.
- **axum-server** 0.7 → 0.8. The WHIPS server now switches the listener it is
  given to non-blocking itself, since axum-server no longer does.
- **roxmltree** 0.20 → 0.21, **strum** 0.26 → 0.28, **md5** 0.7 → 0.8,
  **biquad** 0.4 → 0.6.
- Dev and bench only: **criterion** 0.5 → 0.8 (benches use
  `std::hint::black_box`), **chromiumoxide** 0.7 → 0.8, **jsonschema**
  0.33 → 0.58, **rcgen** 0.13 → 0.14 in the MoQ test PKI,
  **console-subscriber** 0.4 → 0.5 (rvoip-sip `tokio-console` feature, used
  only by the profiling examples).
- Patch releases: tokio 1.53.2, uuid 1.27.0, futures 0.3.34, clap 4.6.7,
  quinn 0.11.12, tokio-rustls 0.26.6, http 1.5.0, hickory-server 0.26.3,
  serde_with 3.24.0, moka 0.12.16 and others in #298.

Nothing on 0.4's held-back list is still held back in a published crate.
The one remaining old line is test-only: rvoip-webrtc's TURN test fixtures
keep their `webrtc-util` 0.12 dev-dependency.

### SIP

#### Call failure on transport loss and DTLS-SRTP keying (#311, #320)

- A TLS or TCP connection that closes after an INVITE was written now fails
  the call in about 200 ms (#311). Before, the INVITE transaction waited for
  Timer B (32 s), or, after a provisional response, ran no timer at all, and
  the call failed only when the 120 s setup watchdog fired. This happens, for
  example, when a TLS 1.3 server rejects the client certificate with a
  `certificate_required` alert just after the handshake and the INVITE write
  wins the race. A stream response must come back on the connection that
  carried the request, and rvoip accepts it only on that exact flow, so once
  the flow closes no response can arrive. The transaction layer now fails
  every client transaction still waiting on that flow with a transport error
  (RFC 3261 §17.1.4). It waits 200 ms first, so a response the peer wrote
  just before closing is still reported. No CANCEL is sent, because none can
  reach the peer; the peer clears its own state when it cannot respond.
- A written initial INVITE that ends without a final response now fails the
  call at once, as RFC 3261 §8.1.3.1 requires: `Event::CallFailed` carries 503
  for a transport error and 408 for Timer B. Before, the session layer
  ignored both and waited for the 120 s setup watchdog. An INVITE whose first
  write failed is unchanged: `send()` still returns that error.
- A final 3xx–6xx response is no longer lost when its ACK cannot be written.
  A peer that answered 486 and closed the connection at once used to have its
  response replaced by a transport error; the response is now reported.

- A call whose DTLS-SRTP handshake on the media (RTP) port fails is now
  ended instead of staying up with no media. rvoip publishes the new
  `Event::MediaSecurityFailed { call_id, keying, reason }`, where `reason` is
  a bounded `MediaSecurityFailure` (`HandshakeTimeout`, `FingerprintMismatch`
  or `HandshakeError`), then sends BYE for an answered call, CANCEL for an
  unanswered outbound call, or `488 Not Acceptable Here` for an unanswered
  inbound call (a UAS in early media can now be rejected), each carrying
  `Reason: SIP;cause=488;text="DTLS-SRTP handshake failed"` (RFC 3326). The
  usual `CallEnded`, `CallCancelled` or `CallFailed` follows; `CallEnded`
  carries the reason `DTLS-SRTP handshake failed`. Through `rvoip-core` the
  connection ends with `EndReason::Failed` and detail
  `media-security-failed: <class>`. A failed handshake on a separate RTCP
  port still only leaves the call without RTCP.
- `SessionHandle::audio()` (and the `StreamPeer` and `Endpoint` audio built
  on it) no longer stops sending for good when the application sends audio
  before a DTLS-SRTP call's keys exist. Frames sent while the handshake is in
  flight are dropped, as stale real-time audio would be, and media flows as
  soon as the keys are installed; previously the first such frame ended the
  stream and every later send failed with a generic closed-queue error.
  The same gate in media-core covers `UnifiedCoordinator::send_audio` and the
  `rvoip-core` SIP media stream. A failure that does end the stream (the
  call's media is gone, or DTLS key agreement failed) now logs a warning and
  makes later sends return `SessionError::MediaError`; the new
  `AudioSender::failure_reason` says why. SDES-SRTP and plain RTP calls are
  unchanged.
#### Observed peer address and caller number on inbound contexts

- `InboundConnectionContext` carries two typed, adapter-observed facts for
  ingress policy and presentation: `observed_peer_address()`, the source IP
  of the transport flow or datagram that carried the request (never a
  header), and `observed_caller_number()`, an `ObservedCallerNumber` (E.164
  number plus `ObservedCallerSource`). Adapters attach them with
  `with_observed_peer_address` / `with_observed_caller_number`; both are
  redacted from `Debug`.
- rvoip-sip fills the peer address for every captured inbound context. For
  a peer admitted by trusted-trunk policy it also fills the caller number:
  the first E.164 `P-Asserted-Identity` URI (`TrustedAssertedIdentity`),
  else an E.164 `From` user (`AdmittedFrom`). Non-E.164 forms are not
  normalized, and untrusted peers get no caller number. A contact-center
  gateway can use them to check a carrier's source address against the
  trunk of the dialed number and to show the caller's number, without
  parsing identity headers itself.

#### Configurable UAS capabilities

- `Config::uas_capabilities` (an `rvoip_sip::api::unified::UasCapabilities`)
  sets what the endpoint implements as a UAS. Inbound requests are checked
  against it before processing (RFC 3261 §8.2): 405/501 with Allow, 416, 420
  with Unsupported, 415 with Accept, 406. The automatic OPTIONS 200 now
  advertises the same lists in Allow, Supported and Accept (RFC 3261 §11.2).
  It used to send a fixed 8-method Allow that omitted REGISTER, MESSAGE,
  NOTIFY, SUBSCRIBE and PRACK, with no Supported or Accept.
- The default no longer lists `replaces`; see Breaking changes.
- `100rel` is withdrawn when `Config::use_100rel` is `NotSupported`, so
  `Require: 100rel` gets 420 (RFC 3262 §4).
- sip-dialog: `DialogConfig::uas_capabilities` / `with_uas_capabilities`.

#### Message bodies (RFC 5621)

- `rvoip_sip_core::body` parses message bodies by RFC 2046 §5.1.1: strict
  delimiters, nested `multipart/*`, and binary parts kept byte for byte.
  It applies RFC 5621: the default disposition (RFC 3261 §20.11), `handling`
  (required unless `optional`), and whether a UA understands a body. In
  `multipart/mixed` every required part must be understood; in
  `multipart/alternative`, one alternative; in `multipart/related`, the root.
- An inbound INVITE or UPDATE gets 415 unless the UA understands its body,
  part by part. The Accept header lists the session body types and
  `multipart/mixed`, `multipart/alternative` and `multipart/related`.
  Previously any `multipart/mixed` or `multipart/alternative` body passed
  unexamined, and the SDP parsers then failed on it.
- The session description is taken from the body per RFC 5621 for INVITE,
  re-INVITE/UPDATE, 1xx/2xx and ACK. A carrier INVITE with SDP plus an
  optional ISUP part, or a `multipart/alternative` offer, now negotiates
  media; before, the whole multipart body was handed to the SDP parser. A
  2xx defers its ACK to the session layer only when it carries a session
  description.
- `rvoip_sip::bodies::multipart_parse` uses the same strict parser and no
  longer decodes the body as lossy UTF-8, which corrupted binary parts such
  as ISUP.

#### TLS flow back-pressure (#338)

- A momentarily full TLS writer queue no longer drops SIP responses. Every TLS
  send used `try_send` on the flow's bounded writer queue (128 messages by
  default) and failed with `BufferCapacityExceeded` the instant it was full; a
  single-worker 250 CPS reproduction lost 119 `200 OK` and four `503`
  responses this way. A send now waits for queue room inside the caller's own
  future, bounded by the transport's write timeout (the handshake timeout, 10
  s by default), and fails only when that expires. No retry task is spawned,
  so a timed-out or cancelled send is never written later. A response pinned
  to an exact flow stays on that flow; a pooled request flow that closed
  during the wait still falls back to a fresh dial.
- A momentarily full transport event queue no longer closes the TLS flow. The
  reader used to drop the connection as soon as the transaction layer's queue
  was full, which on a shared carrier trunk stranded every dialog routed over
  it. It now keeps the message it holds, stops reading (TCP flow control
  pushes back on the peer) and delivers it in order once there is room.
  `TlsReceiveBackpressurePolicy` bounds the wait: `Pause` (default) closes the
  flow only after `TlsFlowConfig::receive_pause_max` (600 s by default);
  `Close` gives up after `min(write timeout, 1 s)`. The wait still ends at
  once when the flow's writer stops or its idle or authentication deadline
  passes.
- TLS sockets now set `TCP_NODELAY` by default on accepted and dialed flows,
  so Nagle's algorithm cannot hold a response behind an unacknowledged
  segment. Turn it off with `TlsFlowConfig::with_tcp_nodelay(false)`.
- New per-transport `TlsFlowConfig` (`#[non_exhaustive]`, `with_*` builders)
  carries these settings and an optional `IngressAdmissionHook`, which sees
  every parsed inbound message with its peer address before it is queued and
  returns an `IngressVerdict`: `Pass`, `Absorb` (drop it) or `Respond(bytes)`
  (answer on the same flow without stalling reads), so an application can shed
  overload statelessly at read rate. `TlsFlowConfig::stats` and
  `TlsTransport::flow_stats` return a `TlsFlowStats` snapshot of pause, close
  and hook counters, shared by every transport built from clones of one
  config. Set it with `rvoip_sip::Config::with_sip_tls_flow` (field
  `sip_tls_flow`), `TransportManagerConfig::tls_flow`, or the new
  `TlsTransport::bind_with_role_and_flow_config` and
  `TlsTransport::client_only_with_flow_config`. Existing `TlsTransport`
  constructors use `TlsFlowConfig::default()`.

#### Outbound TCP and TLS source address

- New opt-in `TlsFlowConfig::bind_outbound_to_local_ip` (also
  `with_bind_outbound_to_local_ip`) and a new `TcpFlowConfig`
  (`#[non_exhaustive]`) with the same field, in rvoip-sip-transport. When
  set, every TCP or TLS connection the transport dials is bound to the
  transport's own local IP address before it connects, so it leaves from
  that address rather than the one the kernel's routing table picks. A host
  running one endpoint per local address, such as a multi-source load
  generator, otherwise sent every flow from its primary address even though
  each endpoint's listener and Contact used its own. The option has no
  effect for an unspecified local address (`0.0.0.0` / `::`) or a
  destination of the other address family. Default `false`, so dialing is
  unchanged unless it is turned on. Set it with
  `rvoip_sip::Config::with_sip_bind_outbound_to_local_ip(true)`, which sets
  both `Config::sip_tcp_flow` (new, also `with_sip_tcp_flow`) and
  `Config::sip_tls_flow`; with `TransportManagerConfig::tcp_flow` and
  `tls_flow`; or with the new `TcpTransport::bind_with_flow_config`.

#### TLS Contact compatibility

- With `Config::sip_allow_tls_contact_on_sips` on, a peer's
  `sip:...;transport=tls` Contact is now kept as the dialog's remote target
  unchanged. It used to be rewritten to `sips:`, so BYE and other in-dialog
  requests carried a Request-URI the peer had never advertised (RFC 3261
  §§12.1.1, 12.2.1.1 build them from the peer's Contact), which some peers
  reject. Requests still go over TLS, and a Contact that names more than one
  `transport` parameter is now refused for this exception, as are cleartext
  and non-TLS Contacts.
#### TLS flow reuse for record-routing proxies

- New opt-in `Config::sip_tls_proxy_flow_policies` (rvoip-sip, also
  `with_sip_tls_proxy_flow_policies`) and
  `DialogConfig::tls_proxy_flow_policies` (sip-dialog, also
  `with_tls_proxy_flow_policies`), a list of `SipTlsProxyFlowPolicy`. A
  gateway behind a carrier's record-routing TLS proxy receives the INVITE on
  a connection the proxy opened, and its in-dialog requests (BYE,
  re-INVITE for hold and resume, UPDATE) were sent by dialling the proxy's
  logical listener named in Record-Route. Proxies that accept a dialog's
  requests only on their own connection, or whose certificate does not name
  the Record-Route IP address, then rejected them or the connection failed.
  With a matching policy those requests go back on the accepted TLS
  connection. A policy matches only when the INVITE's authenticated
  principal (from `SipListenerAuthPolicy`, for example a trusted CIDR) has
  the policy's `issuer`, `tenant` and `subject`, arrived over TLS from the
  policy's `proxy_endpoint` IP address, and record-routes through exactly
  that endpoint as a loose-routing TLS URI. Only requests whose next hop is
  still that route use the connection. If it has closed the request fails;
  setting `renewal_authority` instead allows one new connection to the fixed
  `proxy_endpoint`, verified against that DNS name, which the dialog then
  keeps. `SipTlsProxyFlowPolicy` is `#[non_exhaustive]` and serde
  (de)serializable; build it with `SipTlsProxyFlowPolicy::new` and
  `with_renewal_authority`, and check it with `validate`, which
  `Config::validate` and `DialogConfig::validate` also run (at most 64
  policies). With no policy configured routing is unchanged.
- New opt-in `Config::sip_retain_outbound_tls_flow` (rvoip-sip, also
  `with_sip_retain_outbound_tls_flow`) and
  `DialogConfig::retain_outbound_tls_flow` (sip-dialog, also
  `with_retained_outbound_tls_flow`). When set, in-dialog requests of a call
  placed over TLS stay on the certificate-verified connection the INVITE
  used while their next hop is the same loose route (or Contact) at the same
  address, so a peer dialled by DNS name that record-routes with an IP
  address its certificate does not name can still be reached. A closed
  connection then fails the request instead of being redialled. Default
  `false`.

#### Transaction layer (#339, #350)

- The transaction layer no longer deadlocks against a dialog handler under
  load. The dialog manager drains the bounded transaction event queue and
  can await `send_response` or `terminate_transaction` while it handles one
  of that queue's events. A server transaction completed `send_response`
  only after it had published the resulting `StateChanged`, so with the
  queue full the runner waited for the handler and the handler waited for
  the runner, with no timeout. `send_response` now completes once the
  response is written, the state hook (Timer G/H/J/K) has run and the event
  holds its place in the queue; the event is still delivered losslessly and
  in order.
- `terminate_transaction` no longer waits for its own terminal events to be
  consumed. It used to publish `StateChanged(Terminated)` and
  `TransactionTerminated` before completing, so a handler that called it
  with a full queue stalled for one second, after which the manager closed
  admission for every new transaction. It now completes once the runner is
  joined and the transaction is removed from the manager and its timers; the
  manager keeps delivering the terminal events in order and keeps the
  transaction key reserved until they are queued. A second, concurrent
  termination of the same transaction now also waits for the runner join
  instead of proceeding as if the runner had already stopped.
- An explicit transaction termination no longer closes the transaction manager
  when its terminal events wait on a full transaction-user queue (#350). After
  one second the manager used to fail closed and latch into draining for good:
  every later inbound request failed without a response, every local BYE
  failed, and ended sessions could never release their slots; a cleanup burst
  at about 3,400 calls/s was enough. The publication now continues in the
  background, in order and with its exact owners, and stops on shutdown. Only
  a closed transaction-user channel still fails closed, and that is now logged
  and counted. `TransactionManager::slot_cleanup_stats` returns a
  `SlotCleanupStats` snapshot (`#[non_exhaustive]`).
- A draining transaction manager answers a new INVITE with a stateless `503
  Service Unavailable` carrying the stateless-overload `Retry-After`, instead
  of dropping it so the caller retransmits until Timer B (#350). Other
  requests are unchanged.
- Repeated transaction failure logs (initial-request send failures,
  state-entry failures, failed INVITE cancellation) are thinned to the first
  ten occurrences, then powers of two, then every 10,000th, each carrying an
  `occurrences` count (#350).

- The ACK for a re-INVITE's 2xx keeps the dialog's established route set
  (RFC 3261 §§12.2, 13.2.2.4). It was built from the 2xx's Record-Route, as
  for a dialog-forming INVITE, so a re-INVITE answered without
  Record-Route sent its ACK straight to the Contact, bypassing every proxy in
  the dialog's path, and one answered with a different Record-Route followed
  that instead. The initial INVITE's ACK still adopts the response's
  Record-Route. When such an ACK has the same non-empty route set, target,
  Call-ID, tags and CSeq as its re-INVITE, it is sent on the re-INVITE's TLS
  flow even if the proxy's logical port differs from the connection's peer
  port, instead of opening a new connection to that port.

#### Stateless new-call admission (#350)

- New stateless admission for new dialog-forming INVITEs in `rvoip-sip-dialog`
  (`transaction::overload`). A per-manager `NewCallAdmission` gate
  (`AdmissionMode::Off` by default, `Observe`, `Enforce`) answers a rejected
  INVITE with an RFC 3261 §8.2.6 stateless 503 (all Vias, deterministic
  `rvoip-ovl-` To tag, optional `Retry-After`) before any transaction, dialog
  or session state exists, gives a retransmission the identical 503, and
  absorbs the ACK for it. In-dialog requests, retransmissions, ACK and CANCEL
  are never decided. Applications publish an `AdmissionLevel` (closed, or shed
  a fraction of Call-IDs) and an optional `NewCallRateLimit` at run time, and
  read `NewCallAdmissionStats`. Over UDP, TCP and WebSocket the gate runs on
  the transaction dispatch path; over TLS it runs on the connection reader
  through the TLS flow ingress hook, unless the application supplied its own
  hook. Configure it with `TransportManagerConfig::new_call_admission` or
  `rvoip_sip::Config::with_sip_new_call_admission` (field
  `sip_new_call_admission`), and reach it with
  `TransactionManager::new_call_admission` or
  `UnifiedCoordinator::new_call_admission`. All new types are
  `#[non_exhaustive]`; there are no process-global statics.
- New `TransactionManager::set_new_dialog_capacity_guard`
  (`NewDialogCapacityGuard`): while the transaction user reports its session
  slots full, a new INVITE gets a stateless 503 with `Retry-After` before any
  transaction exists. `rvoip_sip::Config::server_call_admission_early_reject`
  (default `false`) installs it against `server_call_admission_limit`, and
  `UnifiedCoordinator::sip_slot_cleanup_stats` exposes the counters.
- `NewCallRateLimit::with_retry_after_secs` (field `retry_after_secs`,
  default `None`): the 503s a rate limit causes carry `Retry-After`, so a
  caller backs off instead of retrying at once. They never carried it
  before; `NewCallRateLimit::new` keeps that behaviour.
- New `rvoip_sip_dialog::live_dialog_count()`: the dialogs every live
  `DialogManager` in the process holds right now (early, confirmed, or
  terminated but not yet removed), read from the dialog stores themselves at
  no per-dialog cost. A drained server reads zero; anything else is leaked
  dialog state.

#### Inbound call lifecycle and hangup (#348, #355, #364)

- A rejected inbound call no longer blocks the adapter event translator
  (#348). Rejecting an incoming call before it is published (connection
  capacity exhausted, a missing or rejected signaling context, an
  authenticated principal that is no longer active, a backpressured handoff)
  sends its final response and can fall back to a hangup and a forced cleanup;
  the translator ran that inline, so one slow rejection delayed every later
  event of every call. Rejections now run as retained tasks that shutdown
  joins, at most 256 at a time; past that the translator rejects inline, so it
  is backpressured rather than spawning unbounded work. Each rejection owns
  its exact call lifetime, so it never touches a newer call that reused the
  session ID.
- `ConnectionAdapter::accept` reserves the `Connected` event slot before it
  answers an inbound call (#348). With the adapter event queue full it now
  rejects the still-unanswered call with `503 Signaling Event Backpressure`
  and returns `AdmissionRejected`, instead of sending 200 OK and then leaving
  the answered call without its establishment handoff or media setup.
- `ConnectionAdapter::accept` publishes an inbound call's `Connected` only
  once its media stream is writable. The peer's ACK establishes the call
  independently of the stream's media bind, and `Connected` used to follow
  the ACK alone, so a frame written as soon as it arrived could be refused
  with `InvalidState` while the bind was still running. Accept now joins
  that bind within the same setup deadline, as outbound activation already
  does before its receipt, and fails without `Connected` if the bind fails,
  the call ends or the adapter drains meanwhile.
- An outbound call the peer refuses during `SipAdapter` activation (486
  Busy Here, 603 Decline, 404 and so on) now fails with that final
  response as its `AdapterEvent::Failed` detail, such as `486 Busy Here`.
  The activation waiter saw the recorded terminal before the adapter's own
  event translator did, so the generic `SIP outbound activation failed`
  became the cleanup cause and replaced the peer's response. Activation now
  stages the recorded terminal on the route before failing, waits a bounded
  2 s for that record when the final state is committed first, and a
  cleanup cause no longer replaces a remote terminal that was staged before
  it.
- New `Config::sip_adapter_call_capacity: Option<usize>` and
  `Config::with_sip_adapter_call_capacity()` (#348). The default `None` keeps
  the 256-event queue and 4096 pending inbound observations; when set, the
  event queue holds two events per call and the pending-observation store one
  per call, never fewer than the defaults. Servers that answer more than about
  128 calls at once should set it to their expected concurrent call count;
  valid values are 1 to `Config::MAX_SIP_ADAPTER_CALL_CAPACITY` (131072).
- New `Config::session_cleanup` (`SessionCleanupConfig`,
  `Config::with_session_cleanup`) bounds the session cleanup the `SipAdapter`
  owns (#355). All three bounds are on by default:
  - `inline_hangup_deadline`: 5 s, before a BYE transaction exists;
  - `inbound_end_backstop`: 10 s;
  - `pending_hangup_watchdog`: on.
- New `cleanup_diag::session_cleanup_counters()` returns
  `SessionCleanupCounters`, always-on counters for the bounded cleanup paths:
  cancelled reject terminals, inline-deadline and backstop expiries, inbound
  end reclaims and their outcomes, forced session-slot releases and failures,
  and pending-hangup watchdogs armed (#355).
- Every inbound 503 from `ConnectionAdapter::reject` that carries no
  `Retry-After` of its own now gets
  `Config::server_overload_retry_after_secs`, including `RejectReason::Custom
  { code: 503, .. }` (#355).
- Hangup fixes (#355): a local hangup that loses the session lane to a peer
  BYE no longer waits the non-INVITE timeout for a BYE it never sent;
  cancelling a caller of inbound `end` or `reject` no longer loses the call's
  terminal handoff to the orchestrator; an inbound end whose hangup never
  completes no longer holds the orchestrator's end and connection forever; an
  ended inbound call whose hangup failed no longer keeps its session-store
  slot (bounded reclaim and exact-release retries end in a counted forced slot
  release); and a UAS that hangs up after its 200 OK and never gets the ACK
  now ends the call through the accepted-call watchdog instead of leaking the
  session and its media port.
- Counting live setup/teardown deadlines is now O(1); it used to sum over
  every live call under the scheduler lock on each lifetime close (#355).
- A local hangup whose BYE is crossed by the peer's own BYE no longer fails
  when the peer's BYE releases the call before the local BYE is answered
  (#364). The confirmation wait reported "SIP BYE confirmation ended during
  exact local cleanup", so the inbound `end` returned an adapter error and
  started a needless reclaim for a call that had ended normally. A
  confirmation that exact cleanup interrupts now counts as success only when
  the lifetime already carries a normal (`Ended`) terminal fact; any other
  terminal, or none, still fails.

#### Outbound activation

- `SipAdapter` outbound activation no longer cancels the first INVITE while
  its transport is being prepared. The send, which includes DNS resolution
  and the TCP connect and TLS handshake to a new destination, was bounded by
  the adapter's 2 s retained-task budget, so a reachable peer whose handshake
  took longer than 2 s failed activation (often after the INVITE had reached
  it). The send is now bounded by the 30 s outbound activation budget; route
  cancellation still interrupts it at once.

#### Orphan sweep and RTP port admission (#360)

- New `SessionCleanupConfig::orphan_session_ttl` (default 60 s, 5 s to 1 h,
  `None` turns it off) and `with_orphan_session_ttl`. A `SipAdapter` reclaims
  call sessions that have had no owner (no adapter route, pending inbound
  context, in-flight rejection or reclaim) and no new RTP for the TTL,
  together with their media ports; established calls get a BYE first. Call
  sessions abandoned without an owner no longer keep their session slot and
  media port forever. `SipAdapter::orphan_sessions_by_state()` reports the
  last sweep's ownerless sessions by state.
- An inbound INVITE is answered `503 Service Unavailable` with
  `Config::server_overload_retry_after_secs` before any session state exists
  when the RTP range has no free slot for the call's reservation: one port, or
  an RTP/RTCP pair for a non-mux offer with `Config::rtcp_non_mux`. The
  coordinator warns at startup when `server_call_admission_limit` exceeds the
  calls its RTP range holds.
- An inbound INVITE whose setup fails after the dialog exists (session
  creation, the dialog commit, media allocation or another setup action) now
  gets one `503` with `Retry-After` after its upper resources are released. It
  used to get no final response, leaving the caller to time out and the server
  transaction and dialog allocated.
- `SessionCleanupCounters` gains `orphan_session_reclaims` and its outcomes
  (`already_released`, `graceful`, `forced`, `timed_out`), plus
  `media_port_admission_rejects`, `setup_failure_rejects` and
  `setup_failure_unanswered`. rtp-core gains `SessionPortReservation` and
  `PortAllocator::{ports_per_session, configured_session_slots,
  available_port_count, available_session_slots}` (pair slots count free
  aligned even/odd pairs); media-core gains
  `MediaSessionController::{available_session_port_slots,
  configured_session_port_slots}`.

#### State table (#348)

- A UAC hangup or cancel after a `100 Trying`, with no other provisional
  response, now sends CANCEL at once, as RFC 3261 §9.1 allows. Before, the
  call waited in `CancelPending` for a 180 or 183 that a peer may never send,
  so the INVITE ran on until the peer answered or Timer B fired. A 100 to the
  initial INVITE now records progress (`Dialog100Trying`) without publishing
  ringing, and a 100 that reaches `CancelPending` sends the pending CANCEL.
  `CallProgress` events for 100 are unchanged.
- A peer BYE that crosses our own in-flight BYE (`Terminating` + `DialogBYE`)
  now commits `Terminated` and publishes `CallTerminated`. There was no row
  for it, so the peer BYE was answered but the session stayed in `Terminating`
  until our BYE completed or timed out. Like the `Terminating` +
  `DialogTerminated` row, the new row runs no cleanup actions: the retained
  exact terminal release quiesces the local BYE before it cleans the dialog
  and media once.

- A local hangup from `HoldPending`, `OnHold`, `Resuming`, `Muted` or
  `Bridged` now sends BYE (RFC 3261 §15.1) and, as from `Active`, completes
  only once the peer answers it. The default table had `HangupCall` rows only
  for setup states and `Active`, so a hangup of a held call, or of a call
  whose hold or resume re-INVITE was still pending, sent nothing and left the
  dialog up at the peer.
- A hold or resume whose re-INVITE cannot be sent (for example, a refused
  connection to the peer's Contact) now returns the call to `Active` or
  `OnHold`. `SendReINVITE` already rolled back the offer, but the call stayed
  in `HoldPending` or `Resuming` with no transaction left to complete it, so
  every later hold, resume or hangup found no row. The original error is
  still returned.

#### SIP media streams (#340, #342, #343)

- Closing a `SipMediaStream` awaits the media driver's `JoinHandle` instead of
  spinning on `is_finished` for up to two seconds (#340). A cancelled close
  leaves the driver owned by the stream, so dropping the stream still aborts
  it.
- The inbound and outbound media pumps hold one codec-change waiter per codec
  epoch, and the inbound playout timer is re-armed only when its deadline
  moves, instead of re-registering both for every packet (#343).
- A media pump that stops because the inbound audio source closed (the
  ordinary end of every call's media after a remote hangup) logs
  `SipMediaStream pump stopped: audio source closed` at `debug` instead of a
  per-call `warn` (#342). Other pump failures still warn.

#### IPv6 (single address family)

An endpoint bound to one IPv6 address now completes calls end to end: every
SIP and media address it advertises is IPv6 and RFC 3261/5118 compliant on
the wire. Dual-stack operation (IPv4 and IPv6 listeners at once) is not
supported yet and is rejected by `Config::validate`.

- Via sent-by built from an IPv6 socket address is no longer dropped. The
  `ViaBuilderExt::via` parser split `host:port` on every colon, so
  `[2001:db8::1]:5060` failed to parse and the INVITE, BYE, REGISTER, ACK,
  OPTIONS and in-dialog request builders silently omitted the Via. It now
  accepts an `IPv6reference` with or without a port and a bare IPv6 address
  (RFC 3261 §25.1, RFC 5118 §4.1), and logs instead of silently skipping an
  invalid sent-by. New `via_socket_addr` (on `ViaBuilderExt` and both
  builders) adds a Via from a `SocketAddr` and cannot fail; the request
  builders use it.
- Generated SDP declares the connection's address type: `o=` and `c=` use
  `IN IP6` for an IPv6 media address (RFC 8866 §5.2, §5.7) in offers,
  answers, port-zero rejections, hold/resume fallbacks and signalling-only
  offers, and in `rvoip_sip_core::sdp::sdp_from_request`/`sdp_from_response`.
  `IN IP4` was hard-coded, which the SDP builder rejected for an IPv6
  address.
- RTP sockets bound to an IPv6 address can be set up.
  `PlatformSocketStrategy::apply_to_socket` set `IPV6_V6ONLY` after bind,
  which Linux rejects with `EINVAL`, so every IPv6 media session failed with
  `Failed to configure RTP socket`. The option is now applied only to a
  wildcard (`[::]`) bind, the one case it affects (RFC 3493 §5.3), and a
  wildcard socket whose value can no longer change keeps the system default
  with a warning instead of failing.
- IPv6 hosts are bracketed wherever SIP needs a `hostport`: the local URI
  built by `Config::on`, `StreamPeer::new` and `StreamPeerBuilder::name`
  (`sip:alice@[::1]:5060`), the UPDATE Contact,
  `Uri::host_port`, and the Contact of `create_ok_response_with_dialog_info`
  and `create_ringing_response_with_dialog_info` (an IP `contact_host` was
  stored as a domain name and written bare). New `Host::to_hostport`
  formats a host for those contexts; `Host`'s `Display` stays the bare
  address used by `received=` (RFC 5118 §4.5) and SDP.
- Responses to SUBSCRIBE copy every request Via unchanged (RFC 3261
  §8.2.6.2). They rebuilt only the top Via from its host text, which wrote
  an IPv6 sent-by without brackets (a different address once a port
  followed), added port 5060 when none was present, and dropped
  `received`, `rport` and every lower Via.
  `SimpleResponseBuilder::response_from_request` and `error_response` also
  clone Via headers instead of rebuilding them; `error_response` no longer
  drops the top Via's port and parameters.
- RFC 3263 resolution keeps only the address family the transport is bound
  to: an IPv4 stack never selects an AAAA target and an IPv6 stack never an
  A target, with the NAPTR/SRV order otherwise unchanged. New
  `AddressFamily`, `retain_address_family`,
  `HickoryResolver::with_address_family` (queries only A or AAAA) and
  `DialogManager::bound_address_family`; the dialog manager and the
  stateful proxy filter by the bound family. Previously Hickory's default
  ordering put AAAA first, so an IPv4 stack could pick an unreachable IPv6
  target for a dual-stack name. Out-of-dialog SUBSCRIBE, MESSAGE, OPTIONS
  and REGISTER now resolve through the dialog manager, so an installed
  resolver applies to them too.
- `localhost` resolves to the loopback of the bound family (`::1` on an
  IPv6 stack, RFC 6761 §6.3); the proxy's default resolver returns both
  loopbacks and keeps the one its transport can reach.
- `Endpoint` keeps an IPv6 loopback bind in the `Local` and `AsteriskUdp`
  profiles instead of rewriting it to `127.0.0.1`, and a profile's default
  bind is the unspecified address of the advertised address's family
  (`[::]` for an IPv6 `advertised_addr`).
- `Config::validate` rejects mixing address families across `local_ip`,
  `bind_addr`, `sip_advertised_addr`, `tls_bind_addr`,
  `tls_advertised_addr` and `media_public_addr`, and rejects an IPv6 zone
  identifier (`fe80::1%eth0`): neither the SIP host grammar nor SDP can
  carry one.
- `parse_sdp_connection` accepts `c=IN IP6`.

#### Initial INVITE that never reached the wire

- An initial INVITE whose transport failed before any SIP byte was written
  (connection refused, TLS handshake failure, other route-preparation
  errors) is now reported as not sent. It used to be reported as
  wire-unknown, like a failure after a write, so callers could not tell
  that the peer never saw the request and the dialog was kept for a
  CANCEL/BYE teardown that had nothing to tear down.
- sip-dialog: `InitialInviteWireOutcome::ZeroWire` now covers these
  failures and the dialog is rolled back. New
  `transaction::Error::InitialRequestNotSent` is returned when a client
  transaction's first request fails before its write; non-INVITE
  candidate failover treats it like a transport error, as before.
- rvoip-sip: new `SessionError::InviteNotSent`, returned by
  `invite(..).send()` for any zero-wire dispatch failure (previously
  `SessionError::DialogError`). `SipAdapter` outbound activation reports
  it as the new `RvoipError::OutboundNotSent` (class `outbound-not-sent`)
  in `rvoip-core-traits`, instead of `RvoipError::Adapter`, and its
  cleanup sends no CANCEL/BYE.
- A failure after the INVITE was handed to the transport stays
  wire-unknown.
#### Adapter hold and resume

- `SipAdapter::hold` and `SipAdapter::resume` return the peer's answer. They
  used to return as soon as the re-INVITE was sent, so a hold or resume the
  peer rejected (for example with 488) was reported as success while the
  call kept its previous direction. They now wait, bounded by the re-INVITE
  completion timeout, for the committed 2xx and fail with
  `AdmissionRejected` otherwise; a request for the direction the call is
  already in still returns at once.
- A committed hold or resume is applied to the live stream as a new media
  generation, as `renegotiate_media` already did: the inbound playout buffer
  restarts and a codec change in the answer is picked up. With a playout
  buffer configured, the playout clock used to run on through the hold, so a
  peer that paused its RTP clock while held resumed behind it and its audio
  was dropped as late for seconds after the resume.

### Signaling performance

Wire output, published events and STIR/SHAKEN behaviour are unchanged unless a
bullet says otherwise.

- `rvoip-sip-dialog` no longer deep-copies SIP requests and responses where it
  only reads them (#346). Removed: a copy of every inbound request, ACK and
  response made only to compute its transaction key (the new
  `transaction_key_from_request` and `transaction_key_from_response` take the
  message by reference and return the same key as
  `transaction_key_from_message`); a second copy of the request in every
  client and server transaction constructor; two copies of each inbound INVITE
  published as `IncomingCall` (the whole event is now copied only while a
  STIR/SHAKEN verifier is installed); and a copy of the original request for
  every response sent through the dialog layer and every `200 OK` a server
  transaction sends. The new `TransactionManager::server_transaction_request`
  returns the transaction's shared `Arc<Request>` while it is active.
- `rvoip-sip` no longer parses each inbound INVITE a second time (#352).
  Inbound INVITE observers and the pending call bundle
  (`IncomingCall::raw_request()`) get the server transaction's own shared
  request; the bytes are parsed again only when the transaction has already
  retired.
- Less copying per published call event (#352): dialog events reach the
  session shards as the shared envelope instead of a deep copy, each
  application event moves into the control owner's channel instead of being
  cloned (the public observation is still a separate sanitized copy), and the
  lifecycle index checks for transfer outcomes without cloning and
  Debug-formatting every event.
- `UnifiedCoordinator::events_with_control` no longer subscribes to the public
  observation bus, whose copies the control owner dropped anyway; its stream
  now ends when the control channel closes (#352). `SipAdapter` Debug-formats
  unmapped API events into `AdapterEvent::Native` only while the
  orchestrator's debug log (target `rvoip_core::orchestrator`), their only
  consumer, is enabled; direct `subscribe_events` /
  `try_subscribe_atomic_events` consumers still receive them.
- New opt-in `Config` fields for inbound servers; the defaults keep current
  behaviour (#352):
  - `server_call_admission_lock_free`
    (`with_server_call_admission_lock_free`): decide server call admission
    with one atomic reservation instead of a mutex. It never admits past
    `server_call_admission_limit`, but may reject (503) one INVITE of a
    concurrent race exactly at the limit;
  - `inbound_session_history` (`with_inbound_session_history`, default
    `true`): `false` creates inbound sessions without the diagnostic
    transition history, as outbound sessions already are;
  - `session_inline_incoming_call_dispatch`
    (`with_inline_incoming_call_dispatch`): process each initial INVITE on the
    dialog worker that delivered it instead of on a session event shard.
- Per-call registry lookups no longer scan every live call (#342). The UAS
  reliable-provisional (RFC 3262) registry indexes its retransmit tasks and
  closed-transaction fences by dialog, so PRACK, the exact final-response
  close and dialog cleanup each read one entry instead of iterating every
  shard; rvoip-sip's exact-response registry indexes pending INFO / REGISTER
  obligations by session lifetime, so exact call teardown reads one index
  entry instead of walking every pending obligation. Together these scans cost
  5.8% of worker CPU at 4,500 calls per second in a CPS-scaling profile,
  growing with the number of live calls.
- Call setup no longer polls (#354). An inbound `ConnectionAdapter::accept`
  waits for the ACK on the call's committed state instead of polling the
  session map every 10 ms, and a call whose session is removed during the wait
  fails with `ConnectionNotFound` at once instead of at the setup timeout. A
  SIP media stream waits for its media owner and its SDP negotiation the same
  way.
- The per-frame exact media lookup no longer takes the global session registry
  mutex, and resolving a trace's owner by SIP Call-ID no longer scans every
  registered call (#354). An inbound INVITE scans pending inbound observations
  for expired entries only when one can have expired. Negotiation parses each
  SDP body once and checks for an existing media session without sampling RTP
  statistics; `MediaSessionController` gains `has_media_session` and
  `get_session_config`, which read the published session without locking the
  RTP session.

### Media executor

Everything in this section is opt-in. The default media runtime is still one
shared lane, and `MediaExecutorConfig::v1()` (the per-call task graph) is
still the default executor; `MediaExecutorConfig::v2()` turns on every switch
below. CPU-per-call figures are each switch's measured effect in the
production v2 profile, measured on Xeon 6 SMT.

#### Media lanes and host plan (#343, #347)

- **The media executor can be split into independent lanes** (#343).
  `rvoip_rtp_core::task_runtime::MediaRuntimeConfig` (`#[non_exhaustive]`)
  selects `MediaLanes::Shared { worker_threads, lanes }`: up to 8
  multi-threaded runtimes, each with its own scheduler, timer driver and I/O
  reactor, splitting one worker-thread budget. Install it once with
  `install_media_runtime_config`, or set `rvoip_sip::Config::media_runtime` /
  `Config::with_media_runtime`, which `UnifiedCoordinator::new` installs
  before any media starts; a conflicting second layout is a `ConfigError`.
  `media_runtime_snapshot` reports each lane's workers and placements.
- **Each UDP media transport lives on one media lane** (#343). Its RTP and
  separate RTCP sockets are re-registered on that lane's reactor (same
  descriptor, address and options; no rebind) and its receive tasks run there,
  so media readiness no longer wakes the signaling runtime that created the
  transport, and the transport keeps receiving if that runtime stops.
  Transports are placed round robin.
- **Lanes can be dedicated threads pinned to CPUs** (#347).
  `MediaLanes::Dedicated { cpus }` (also `MediaLanes::dedicated(n)` and
  `MediaLanes::pinned(cpus)`) runs one current-thread Tokio runtime per lane
  on its own thread, pinned to `cpus[i]` when set (Linux); a CPU the kernel
  refuses, or a platform without thread affinity, leaves that lane unpinned
  with a warning. `MediaLaneSnapshot::pinned_cpu` reports the CPU each lane
  got; `start_media_runtime`, `current_media_lane` and a public
  `pin_current_thread` are new.
- **`rvoip_rtp_core::host_plan` sizes the media lanes and the signaling
  runtime from the host** (#347). `ExecutorPlan::probe(&HostPlanConfig)` reads
  the usable CPUs (affinity and cgroup v2 cpuset), SMT sibling topology,
  `cpu.max` quota, memory limits, `pids.max`, `RLIMIT_NOFILE` and NUMA nodes
  from `/proc` and `/sys`, and plans one media lane per usable core, pinned to
  the core's first SMT sibling, with signaling threads floating over the
  second siblings. Without SMT the cores are split by a signaling share; under
  a CPU quota the plan uses `⌊quota⌋` threads and pins nothing.
  `ExecutorPlan::media_runtime_config()` and `signaling_runtime_builder()`
  return the matching lane layout and Tokio builder. `HostPlanConfig`
  (`#[non_exhaustive]`, validated) holds the signaling shares (`sigma`,
  default 0.40, and `sigma_smt`), the housekeeping-core threshold, the SMT
  policy, an explicit signaling thread count and an optional
  `SignalingBalance` of per-call CPU costs;
  `HostPlanConfig::sibling_signaling()` gives one signaling thread per media
  core (23 media lanes and 23 signaling threads instead of 10 on a 24-core SMT
  host). Nothing reads the environment, and nothing changes unless the
  application applies the plan.

#### Executor v2 switches

- **`rvoip_rtp_core::executor::MediaExecutorConfig`** (#351): a typed,
  process-wide configuration (`#[non_exhaustive]`; `v1()`, `v2()`, and a
  `with_*` builder and `*_active` accessor per switch), installed once with
  `install_media_executor_config` or through
  `rvoip_sip::Config::media_executor` / `Config::with_media_executor`, which
  `UnifiedCoordinator::new` installs; an equal configuration is shared, a
  conflicting one is a `ConfigError`. `MediaExecutorConfig::validate` rejects
  `tx_batch` without `tx_handle_cache` under v2
  (`MediaExecutorConfigError::Requires`, #361) and lane tick quanta other than
  1, 2, 4 or 5 ms (`MediaExecutorConfigError::InvalidLaneTickQuantum`, #356).
  `executor::inline_executor_counters()` returns process totals for the
  application to export.
- **Inline receive, lane pollers and synchronous send** (#351). An
  authenticated inbound RTP packet is decrypted in place in the receive buffer
  and accounted run to completion on the socket owner
  (`RtpSession::install_inline_media_sink`, the `InlineMediaSink` trait), with
  one owner timer per socket and a receive drain budget; without a sink the
  session publishes `PacketReceived` as in v1. `lane_poller` runs receive
  loops inside one poller task per lane worker, `lane_timer` puts lane-hosted
  futures on the poller's lane clock (`rvoip_rtp_core::media_clock`), and
  `lane_tx` hosts paced send tasks on the poller
  (`executor::spawn_on_media_lane`). `RtpSendHandle::try_send_now` sends a
  frame synchronously with SRTP protected into a reused buffer, identical on
  the wire to `send_packet_with_pt`; with `tx_batch`, co-due frames leave in
  one `sendmmsg` on Linux. SSRC-keyed maps on the packet path use a keyed
  SplitMix64 hasher (`fast_ssrc_hash`).
- **Owner SRTP, RTCP and receive statistics** (#357). With `owner_srtp` a
  receive loop checks its transport's inbound SRTP/SRTCP context out and
  authenticates without the context lock (not on a transport with a separate
  RTCP socket); with `owner_rtcp`, RTCP multiplexed on the RTP socket is
  handled on the socket owner with the session's own RTCP handling, and
  periodic reports leave with a synchronous send byte-identical to
  `send_rtcp_bytes`; with `owner_receive_stats` the socket owner publishes
  per-packet receive statistics through a single-writer seqlock instead of the
  statistics mutex.
- **Inline decode and a PCM buffer pool** (#353). With `inline_decode`, each
  G.711 dialog's reorder window, source timeline, concealment, decode, pacing
  and delivery run on the socket owner instead of the dialog's receive task,
  with identical frames, timestamps and concealment. Other codecs, and dialogs
  a bridge attaches to, stay on (or are demoted to) the v1 handler, which
  keeps serving DTMF; such dialogs no longer publish `PacketReceived` unless
  demoted, and the in-tree bridge demotes both legs itself. New
  `MediaSessionController::install_inline_audio_consumer`
  (`InlineAudioConsumer`) and
  `MediaSessionController::request_inline_demotion`. With `pcm_pool`, decoded
  and concealed PCM uses a bounded per-thread pool
  (`rvoip_media_core::pcm_pool`).
- **Fused SIP media pump, cached send handles and AI-call send** (#361).
  `fused_inbound_pump` runs a G.711 SIP stream's inbound pump on the RTP
  socket owner as media-core's inline audio consumer; `direct_inbound_sink`
  (with `count_only_sink`) feeds an offered `InboundFrameSink` directly;
  `ai_tx` sends encoded G.711 synchronously through a cached,
  generation-fenced path on the socket's lane
  (`MediaSessionController::prepare_g711_sender`, `PreparedG711Sender`);
  `ai_tx`/`session_owner_placement` place the stream's pumps on that lane and
  `ai_tx`/`ai_rx` publish it via `MediaStream::media_lane`;
  `direct_encoded_writer` makes `SipMediaStream::try_take_encoded_g711_writer`
  return a writer. `rvoip-core-traits`' `MediaStream` gains the defaulted
  hooks `offer_inbound_frame_sink`, `try_take_encoded_g711_writer` and
  `media_lane`; streams that do not implement them are unchanged. No
  `rvoip_sip::Config` or `Event` change.
- **Lane tick** (#356). `MediaExecutorConfig::lane_tick: Option<LaneTick>`
  (`LaneTick { quantum, grid_timers }`): a lane poller on a dedicated lane
  parks to the next boundary of a 1, 2, 4 or 5 ms grid after each pass and
  serves every socket and lane-clock deadline that became ready meanwhile in
  one pass; with `grid_timers` lane-clock deadlines are filed on the same
  grid. Deadlines are never served early and at most one quantum late,
  saturated passes skip the sleep, and cross-thread work ends the sleep at
  once or within 500 µs; decoded pacing paces from the served deadline, so the
  quantum never accumulates. `v2()` includes a 2 ms tick with grid timers
  (−22% CPU per call). Diagnostics:
  `rvoip_rtp_core::lane_tick::lane_tick_counters()`.
- **Lane timing wheel and one clock read per pass** (#358). With
  `lane_timer_wheel` a lane clock keeps its deadlines in a 256-bucket
  single-level wheel (far deadlines in an overflow heap): O(1) file, cancel
  and re-arm with no allocation, and exactly the heap's firing order and
  times. With `lane_pass_clock` a poller pass reads the clock once and the
  futures it polls read that value through `media_clock::now` / `now_std`;
  deadlines are never served early. Both in `v2()` (−4.6% CPU per call).
  Diagnostics: `executor::lane_wheel_counters()`.
- **Per-call hot state** (#362). With `hot_state` the socket owner packs what
  it touches per packet: an SRTP context packs each RTP direction into three
  cache lines, with an HMAC-SHA1 state keyed once per context; the receive
  loop reads one doorbell line per datagram and re-reads control-plane state
  only after a writer rang it; the synchronous send path caches the remote
  address and latch state until the doorbell rings; lane clocks prefetch the
  state of futures a round is about to wake. Wire output and what consumers
  observe are unchanged. In `v2()` (−2.5% CPU per call). Diagnostics:
  `rvoip_rtp_core::hot_state::hot_state_counters()`.
- **PCM pool sizing and lane-batched counters** (#359). With
  `counter_pool_cleanup` the per-thread PCM pool keeps up to
  `PCM_POOL_CLEANUP_CAPACITY` (1024) buffers of at most
  `PCM_POOL_CLEANUP_MAX_SAMPLES` (1024) samples, so a lane pass no longer
  allocates and frees buffers beyond 32, and per-event process counters added
  during a lane pass (`executor::add_lane_deferred`) are published every 64
  passes, on idle passes and at stop instead of one shared atomic add per
  event. Totals are unchanged; `pcm_pool_counters().misses` and the owner RTCP
  counters may trail by up to a batch, and a thread's pool may hold about 2
  MiB of small buffers.
- **Callback send from a per-lane call table** (#371). New
  `rvoip_rtp_core::lane_table` and `callback_send`: an application implements
  the synchronous `LaneTxSource` trait (`on_due(now) -> LaneNext::{At, Done,
  Escalate}`) for a paced per-call sender, and a supervisor hosted on the
  call's lane installs it with `lane_table::install_tx`; the poller then calls
  `on_due` straight from the lane's timing wheel, with no waker, hosted-future
  poll or `select!` per frame. `LaneTxHandle::retire` and
  `LaneTxHandle::finished` keep the supervisor in control; entries fire never
  early, on the tick grid, within per-pass and per-entry budgets; a panicking
  handler poisons only its entry; slots are generation-fenced. Where there is
  no table, `install_tx` gives the source back to be driven as a paced future.
  In `v2()` (−8% CPU per call with a recording sender as the source).
  Diagnostics: `lane_table::callback_lane_counters()`.
- **Receive loops served from the lane table** (#372). With
  `callback_rx_kernel` a v2 receive loop on a dedicated lane moves into the
  lane's table once it owns its call state and is called from the table's
  ready list when its socket is readable and from the wheel when its owner
  deadline is due, running the same per-packet step (`RxCore::on_datagram`) as
  the async loop. With `lane_rx_readiness` (Linux) the lane keeps one
  level-triggered epoll for those sockets and reads each reported socket once
  per report (empty `recvfrom` calls went from 1.55 per received datagram to
  0). `callback_rx_kernel` needs `callback_send` and `lane_rx_readiness` needs
  `callback_rx_kernel`. Both in `v2()` (−2.8% CPU per call against v2 without
  them). Diagnostics: the `rx_*` fields of `CallbackLaneCounters`.
- **Zero-copy playout in the fused inbound pump** (#373). With
  `playout_zero_copy` (needs `fused_inbound_pump`) a fused pump's playout
  buffer keeps pending frames in a few unordered slots instead of a `BTreeMap`
  and lends each due frame to the pump, then keeps it as its concealment
  template, instead of copying it. Frames, order, timestamps, payloads,
  concealment, late drops and playout statistics are identical. media-core
  adds `PlayoutBuffer::with_slot_storage` and `PlayoutBuffer::pop_due_with`;
  `PlayoutBuffer::new` and `pop_due` behave as before. In `v2()`.

### RTP/RTCP and media quality

- New `rvoip_rtp_core::transport::srtp_unprotect_failures_total()`: inbound
  SRTP packets the process's RTP transports dropped because they failed
  authentication or the replay check (RFC 3711 §3.3). Counted only on that
  drop path.

#### Receive and send robustness (#337)

- A concealment frame can no longer ask for gigabytes of memory. A gap
  confirmed before the receive path had learned the stream's timestamp step
  was sized from the successor's timestamp without a half-range check, so a
  same-SSRC clock reset (for example seq 100 at ts 16000, then seq 102 at ts
  0) asked for about 2^32 samples, an 8.6 GiB zeroed allocation that aborts
  the process. A backward step now resumes at the received packet and relearns
  the cadence, and every concealment frame is bounded to one second of audio;
  a larger request is refused and the media behind it still plays. The first
  gap of a stream is also sized correctly.
- One lost inbound packet no longer delays or silences the rest of a call. An
  N-packet loss is concealed after one reorder hold instead of N holds (five
  lost packets used to hold the stream for 225 ms). The decoded playout queue
  drains a batch the reorder window released together instead of keeping it as
  standing latency. `PlayoutBuffer` follows a stream that fell behind its
  clock: after half a second of late frames arriving one frame apart while
  every slot is concealed, it delays its playout clock (at most
  `max_depth_frames` per step) instead of dropping every later frame and
  fading to silence; bursts and reorder holds do not move the clock. New
  `PlayoutBuffer::clock_delays()` counts the delays.
- The media-core RTP receive loop arms its timer at the next reorder or
  playout deadline instead of waking every 5 ms, so an idle or silent session
  no longer wakes 200 times per second.
- rtp-core treats an RTP datagram the local network stack refuses as a packet
  lost on the wire rather than a failed send: `EPERM`/`EACCES` (a netfilter
  DROP rule in OUTPUT, a full conntrack table), `ENOBUFS`, `ENOMEM`, and ICMP
  errors reported on a later send. The SIP outbound media pump used to end the
  call's outbound audio at the first refusal; now the far end sees a
  one-packet gap. Errors that mean the socket is unusable still fail the send.
  New `UdpRtpTransport::refused_rtp_datagrams()` counts them.
- Before symmetric RTP latches, outbound RTP and RTCP sends store the SDP
  destination only when it changed, instead of allocating an `Arc` and taking
  `arc_swap`'s writer path for every packet.

#### SRTP crypto context across re-INVITE

- A hold, resume or other re-INVITE that keeps a direction's SDES master key
  now keeps that direction's SRTP context, with its rollover counter and
  replay window. `UdpRtpTransport::replace_srtp_contexts` (and so
  `set_srtp_contexts` and the SIP negotiated-media commit) keeps the installed
  context of a direction whose replacement has the same master key, salt,
  suite and key rotation, and drops the replacement (RFC 3711 §3.2, RFC 4568
  §7.1.4). Each re-offer and re-answer from rvoip-sip carries a fresh local
  key, but a peer that re-offers or answers with its unchanged key used to get
  a new receive context: once its sequence numbers had wrapped (at most about
  22 minutes into a 20 ms stream, as they start at a random value), the
  context restarted at rollover counter 0 and every packet after the
  re-INVITE failed authentication, giving one-way audio; the replay window
  was also forgotten. A changed key still installs a new
  context, and rollback of a replacement restores only the directions it
  replaced.
#### Concealment of a gap off the frame grid

- `PlayoutBuffer` conceals only up to the next real frame when that frame
  starts inside a concealment frame's span. A lost packet shorter than the
  others, or a packet-time change at the loss, moves every later packet off
  the old frame grid; concealing whole frames stepped over each of them, so
  the real audio after such a gap was never played and the stream faded to
  silence. The concealment frame now carries the missing span and its
  duration, and playout continues with the real frame.

#### Hot path (#354, #357, #373)

These changes keep wire output, statistics, RTCP content and every error
outcome unchanged, and add no configuration.

- G.711 encodes and decodes through lookup tables. `rvoip-codec-core` gains
  `MULAW_ENCODE_TABLE` (16 KiB) and `ALAW_ENCODE_TABLE` (4 KiB) in
  `utils::tables`, built at compile time from the reference encoder, and every
  `G711Codec` entry point uses them and the existing decode tables;
  `encode_mulaw_table` and `encode_alaw_table` now really use a table.
  Measured on the Xeon 6 build host, a 20 ms frame encodes about 11 times
  faster (PCMU 567 ns to 50 ns) and decodes about 2 to 3 times faster. The
  free `ulaw_compress`/`alaw_compress` reference functions are unchanged
  (#354).
- PCMU and PCMA frames no longer take a codec mutex: a dialog's G.711 codec
  generation encodes and decodes through a shared stateless codec (#354).
- Encoded audio sends no longer lock the RTP session, and RTP send totals no
  longer take the session statistics mutex: the packet writer publishes its
  counters through a lock-free single-writer record that RTCP and
  `RtpSession::get_stats()` read (#354).
- SRTP keys its HMAC once per key derivation and clones the keyed HMAC-SHA1
  state per packet instead of running the key schedule and copying the packet;
  `SrtpAuthenticator` implements `Clone` and a `Debug` that omits key material
  (#354). Every SRTP and SRTCP HMAC-SHA1 tag, and the once-per-context keying
  (`hmac_sha1_core`), is computed by an `#[inline(never)]` function, and a
  test checks that every SHA-1 computation in the SRTP, hot-state and owner
  receive code runs in one of them, so the legacy-SSE SHA-NI code cannot be
  inlined into AVX packet paths under fat LTO or PGO; `calculate_auth_tag` no
  longer copies the packet to append the ROC (#357, #373).
- `PacketLossTracker` keeps its 2,048-packet duplicate window in a
  direct-address ring instead of a `HashSet` pruned on every advance (#354).
- The maps an RTP session owns use 16 shards instead of DashMap's default of
  four per CPU (1,024 on a 192-thread host), which reduces per-call memory and
  RTCP report work (#354).
- The UDP RTP and RTCP receive loops reuse one receive buffer instead of
  allocating and zeroing one per datagram; `PlayoutBuffer` reuses its
  concealment template's sample buffer instead of cloning every emitted frame;
  and stopping a media session removes only that session's aliases instead of
  scanning every active call's mapping (#354).

- `Config::rtcp_non_mux` now works with DTLS-SRTP keying
  (`SrtpKeyingMode::DtlsSrtp`). When the peer declines `a=rtcp-mux`, the RTCP
  port runs its own DTLS handshake, as RFC 5764 §4.1 requires, concurrently
  with the RTP one: same `a=setup` role, same certificate and
  `a=fingerprint`, and SRTCP on that port uses that handshake's keys. The
  RTCP port sends nothing and drops everything until its keys are installed.
  Behind NAT the RTCP handshake answers the port it arrives from on the RTP
  peer's IP, under the symmetric-RTP policy. A failed RTCP handshake leaves
  the call's SRTP media working without RTCP and logs a warning. Previously
  such calls reserved no RTCP port and carried no RTCP.
- rtp-core: `UdpRtpTransport::require_rtcp_component_keying`,
  `install_rtcp_component_srtp_contexts`, `rtcp_component_keying_required`,
  `rtcp_component_srtp_enabled` and (`dtls-webrtc`) `dtls_rtcp_conn_adapter`;
  `DtlsIdentity` is now `Clone`. media-core (`dtls-srtp`):
  `MediaSessionController::require_rtcp_component_keying` and
  `run_rtcp_dtls_handshake_and_install`.

### Core and media graph

- Lossless, ordered delivery for unpaced application bridges. New
  `MediaGraphPolicy::backpressure_stall_timeout` (default `None`): when set,
  the graph stops reading its source while any sink queue is full instead of
  dropping the oldest frame, and evicts a sink that stays full for the budget
  (`rvoip_media_graph_evictions_total{reason="lossless-stall"}`). Streams opt
  in through the new provided `MediaStream::lossless_delivery_stall_timeout`
  (default `None`); a directional bridge uses the shorter budget either side
  declares. Existing streams and bridges keep drop-oldest behaviour.
- The operational event stream reports each connection's committed audio
  format. `OperationalEventKind::MediaCommitted { media }` carries a
  `CommittedAudioMedia`: a monotonic per-connection `revision`, codec,
  payload type, clock rate, channels, and the agreed media profile, keying
  and SRTP suite. It never carries SDP, addresses or keys. Adapters report it
  with `AdapterEvent::MediaCommitted`, and core forwards only values inside the
  bounded vocabulary of `CommittedAudioMedia::valid`, after `Connected`.
  rvoip-sip publishes it when a call is established, after an adapter-driven
  renegotiation commits, and when SRTP is negotiated. It is the
  transport-neutral push counterpart of the SIP-level negotiated media read
  API.
- The operational event stream reports a SIP call's final failure status.
  `OperationalFailureReason` gains `SipResponse { status_code,
  network_blocked }`: a SIP connection that fails with a final non-2xx
  response (300-699) publishes the numeric status and whether it was `603
  Network Blocked`, the response carriers send when call analytics blocked
  the call. The reason phrase and every other peer-controlled text are still
  dropped; other failures stay `AdapterReported`. rvoip-sip now keeps the
  peer's final response as an outbound call's terminal when it arrives
  during activation, instead of replacing it with a generic activation
  failure, and publishes that terminal before activation fails. Before, core
  won that race and published `CoreReported`. For that, an adapter can hand
  core a terminal with a receipt
  (`AdapterLifecycleSinkSlot::queue_or_deliver_orchestrator_terminal_with_receipt`)
  and wait until core has consumed it.
- Outbound calls can depend on a live peer connection. A contact center that
  calls a customer back for an agent wants the call to exist only while the
  agent's own leg is up. `Orchestrator::reserve_outbound_peer` (or
  `reserve_outbound_peer_before`, with a deadline for the first wire write)
  returns an `OutboundPeerLease` tied to that connection's exact lifecycle
  generation; a connection backs one live lease at a time. The peer's
  retirement, or `Orchestrator::revoke_outbound_peer`, revokes it. rvoip-sip
  takes it through `SipOriginateContext::with_outbound_peer`: the adapter
  claims the lease's single dispatch immediately before the INVITE can
  leave, so a call whose peer has gone fails with
  `RvoipError::OutboundPeerUnavailableBeforeWrite` and sends nothing. A
  revocation after dispatch ends the call on the wire (CANCEL or BYE) and
  reports `Failed`.
- Connection admission no longer sweeps the lifecycle table when bounded
  lifecycle retention is enabled (#345). Inbound admission swept every
  retained row every 64 admissions, and outbound admission on every claim,
  taking each live connection's lifecycle lock under the registry lock. Rows
  are now reclaimed by exact identity when their cleanup completes or their
  adapter cleanup quarantine resolves, so admission cost no longer grows with
  the number of live calls. `end_session` likewise removes only the ending
  session's own connection-to-session bindings.
- Authoritative operational publication no longer yields while it holds the
  publication-order lock and the stream has capacity (#345). `reserve().await`
  can return `Pending` on Tokio's cooperative budget even with free capacity,
  which parked every other connection's lifecycle publication behind one busy
  task; core now waits only when the stream is full.
- A slow connection teardown no longer stalls an adapter's event consumer
  (#345). For an `Ended`/`Failed` event core awaited bridge and media-graph
  teardown while holding the publication-order lock, delaying every other
  connection's events on that transport. Terminal events now retire the
  connection synchronously, in adapter order, release the lock, and hand
  teardown and the terminal publication to the bounded lifecycle supervisor
  (inline when it is saturated or draining). Rejections caused by a saturated
  inbound admission gate likewise run their adapter cleanup off the consumer.
  Cancelling a caller of `AdapterLifecycleSink::deliver_terminal` or of a core
  connection-failure publication no longer degrades the operational event
  stream.
- Media teardown no longer spins a runtime worker while it waits for media
  tasks on another runtime (#340). `MediaGraphHandle::shutdown_and_wait` and
  `wait_closed` await the graph actor's `JoinHandle`, the graph's terminal
  cleanup awaits the aborted sink delivery tasks, and
  `CrossBridgeHandle::stop` awaits both frame pumps, instead of polling
  `is_finished` in `yield_now` loops (up to 1–5 s each). Recording drains, on
  `ManagedMediaRoute::drain` and at source EOF, wake when the route's delivery
  task ends instead of polling every millisecond.
- Media graphs run on the media lane their streams publish
  (`MediaStream::media_lane`, #363). A graph whose source hosts reader graphs
  runs on the source's lane; a graph whose source has no lane (an in-process
  AI, for example) runs on the target's lane when the target hosts writer
  graphs; otherwise it runs on the caller's runtime as before. This covers
  directional bridge graphs and the per-connection graph used by listeners,
  broadcast and recording. Streams publish no lane by default (rvoip-sip
  publishes one under `MediaExecutorConfig::v2()`), so nothing moves unless a
  stream asks. New `start_media_graph_on(source, codec, policy, runtime)`
  starts a graph whose actor and route delivery tasks run on a given runtime.
- New `rvoip_core::Config::lane_inline_graph_delivery` (default `false`,
  `with_lane_inline_graph_delivery`, #363). For a bridge where exactly one
  side publishes a media lane, such as a SIP leg bridged to an in-process AI,
  graphs on that lane hand each frame to its target from the graph actor while
  the route's queue is idle, instead of waking the route's delivery task;
  targets receive the same frames in the same order, under the same
  peer-switch, cutover and gate fences. Per-graph totals are published at
  graph stop as `rvoip_media_graph_inline_deliveries_total` and
  `rvoip_media_graph_inline_fallbacks_total`.
- `rvoip-core-traits`: `MediaStream::try_gated_frames_out()` (default `None`)
  lets a stream offer a `GatedFrameInput`, its consumer channel plus the gate
  in front of it (`GatedFrameAdmission::{Open, Discard, Closed}`); a media
  graph routing into such a stream applies the gate itself and writes each
  frame straight into the consumer's channel, under the same peer-switch and
  cutover fences as any other route (#349). `PeerRouteTicket::forward_with`
  (`PeerForwarded`, #349) and `PeerRouteTicket::try_reserve`
  (`PeerTryReserve`, `PeerForwardPermit`, #363) are the matching peer-switch
  primitives for a producer that commits through its own gate and for a
  non-waiting forward.
- Media graph transcodes that change only the sample rate (for example G.711
  at 8 kHz to and from the in-process AI's 16 kHz PCM) resample directly
  instead of going through `FormatConverter`, which copied each frame twice;
  the output is bit-identical (#349).
- The media graph resolves its per-frame counters
  (`rvoip_media_graph_source_frames_total`, `rvoip_media_graph_frames_total`
  and the labelled `rvoip_media_graph_transcodes_total`) once per graph and
  codec group instead of looking each one up for every frame (#349). Names,
  labels and counts are unchanged; a metrics recorder installed after a graph
  started is not seen by that graph's counters.
- A late frame on a media graph route that changes RTP clock rate stays late.
  The route's clock translator read a timestamp behind the previous one as an
  unsigned delta, almost a full source-clock wrap ahead, so the frame and every
  later frame on that route jumped far into the future (about 2^32 / 3 samples
  on a 48 kHz to 16 kHz route). Deltas are now signed RTP serial offsets, so a
  late frame is translated behind its predecessor and later frames keep their
  spacing.
- Media-pressure eviction now waits for a full `eviction_window` of steady
  state before it judges the drop ratio. With 20 ms frames the
  `minimum_eviction_samples` default of 50 filled one second after the
  warm-up, so a consumer still catching up when the warm-up ended could be
  evicted for a single burst. The observation restarts when the window empties
  after a quiet gap and on renegotiation. Queue capacity and drop-oldest still
  bound latency during the observation. `eviction_warmup: Duration::ZERO`
  still arms eviction immediately, with no observation period.

### AI harness

- New `InProcessAiConfig::gated_input` (default `false`, #349). When set, each
  AI stream offers its caller-audio input as a gated input, so the bridge's
  media graph applies the hold/stop gate and writes caller audio into the AI
  session's input channel directly instead of through the route's input pump
  task for every frame. The session receives the same frames in the same
  order, and hold, resume and end behave the same. Combined with
  `rvoip_core::Config::lane_inline_graph_delivery`, caller audio reaches the
  AI session from the SIP leg's lane without any task hop (#363).

### Webex BYOVA, Amazon Connect A2A and Vapi

- New experimental `rvoip-webex-byova` adapter for Webex Contact Center BYOVA
  (Bring Your Own Virtual Agent), built on the prototype protocol engine from
  #332. `WebexByovaAdapter` implements `ConnectionAdapter` as
  `Transport::WebexByova` over Cisco's WebSocket protocol and, with the
  `grpc` feature, its gRPC protocol (one connection per conversation across
  RPCs). Every connection is authenticated before it is read and published
  atomically with its principal (`AuthenticatedInboundConnection`, tenant =
  Webex organization); it supports the fail-closed inbound admission gate,
  `notify_inbound_admission_outcome`, terminal fallback and authoritative
  liveness, mints local connection IDs, and writes nothing to Webex until core
  accepts it. `WebexByovaCall` exposes caller inputs (digits, NO_INPUT,
  custom events, SESSION_END), reply completion, interruption, input events,
  handoff and metadata results. Reply boundaries are exact agent-audio
  positions, applied in band with `follow_reply_marks` or by command. Not yet
  qualified against live Cisco traffic.
- `rvoip-webex-byova` is publishable and rvoip no longer redistributes Cisco's
  protobuf contract, which has no published licence: the two `.proto` files
  are removed from the repository and the package.
  `third_party/cisco-webex-byova-proto/` keeps only SHA-256 pins. The optional
  `grpc` feature compiles the files at build time from
  `RVOIP_WEBEX_BYOVA_PROTO_DIR` or, in the workspace, from the ignored
  `target/third_party/cisco-webex-byova-proto/`, which
  `python3 scripts/ci/fetch_webex_byova_protos.py` fills from webex/dataSourceSchemas at the pinned commit,
  failing closed on a checksum mismatch. A build without the files fails with
  instructions. Default builds need nothing. `run_checks.py`, the release gate
  runner and the `webex-byova.yml` workflow fetch automatically before every
  command that builds `grpc`, including `--all-features` workspace builds such
  as the rustdoc gate; run the script once before a local `--all-features`
  build. The release graph now has 48 publishable packages.
- `WebexJwsValidator` verifies Cisco BYODS JWS with host-supplied JWKS:
  signature by `kid` (RS256 by default), allowlisted issuer, audience,
  optional subject, `exp`/`nbf`/`iat`, a 24-hour maximum lifetime, the
  registration nonce in `jti`, and the organization, data source URL and
  schema ID per transport. Keys older than one hour fail closed until
  `replace_keys`. The organization, URL and schema claim names are not
  published by Cisco; the defaults are documented assumptions and
  configurable through `WebexClaimNames`.
- New `rvoip::webex_byova` facade module behind the `webex-byova` feature,
  included in `full`. It enables only the crate's default, proto-free surface.
- New `VapiMediaDelivery::Ordered` per-call option in `rvoip-vapi`
  (`VapiCallOptions::with_media_delivery`; the default stays `Paced`, with
  unchanged behaviour). Ordered calls forward each Vapi binary message
  unchanged and without a media clock, never drop audio (backpressure up to
  `VapiConfig::ordered_inbound_buffer_bytes`, 256 KiB, then a failure after
  `VapiConfig::ordered_media_stall_timeout`, 5 s), write caller audio
  unpaced, skip the barge-in flush, ask bridges for lossless delivery, and
  publish every event on an exclusive ordered channel stamped with the audio
  bytes forwarded before it (`VapiOrderedEvent::audio_offset`). This replaces
  the removed `raw_session` bypass.
- New developer-preview `rvoip-amazon-a2a` adapter for Amazon Connect
  external agents (A2A), with native rvoip media bridging, bounded A2A
  WebSocket framing, turn traces, interruption and hand-back, as
  `Transport::AmazonA2a`. Exposed by the optional `amazon-a2a` facade
  feature. Not yet qualified against live Amazon Connect traffic.

### WebRTC

- The `rvoip-webrtc-stack` peer connection driver no longer spins on a
  protocol deadline that is already in the past. It used to handle the
  timeout and loop again without polling its command channel, so a queued
  `Close` was never serviced and the task held a runtime worker after the
  call ended; the expired deadline now goes through the driver's normal
  timer branch. The driver also exits when its command channel closes
  instead of looping on it.
- `rvoip-webrtc` creates a route's audio media stream once when `accept()`
  and `streams()`, or several `streams()` calls, reach a route that has none
  at the same time. Each caller used to pass the empty check while the first
  was still waiting up to 500 ms for the remote track, so the route kept one
  stream per caller, each with its own inbound pump reading the same remote
  RTP track, and callers received different streams. Creation is now
  serialized per route and every caller gets the same stream.
- The inbound frame queue between a WebRTC media stream's RTP reader and its
  consumer is bounded by the new `WebRtcConfig::inbound_frame_queue_capacity`
  (default 8 frames, 160 ms of 20 ms audio; was a fixed 64), and
  `WebRtcConfig::inbound_send_deadline_ms` now applies to adapter-created
  streams (it was documented but every stream used a fixed 200 ms). When the
  queue is full the reader waits at most that deadline (default 5 ms, was
  200 ms) and drops the arriving frame, counted in `frames_dropped`. With a
  consumer that had not started reading, such as a bridge waiting for its
  other leg to answer, the reader used to block 200 ms per packet and fall
  behind the wire: the track's event queue filled, the stack discarded
  packets, and once the consumer attached it received about 6.5 s of stale
  audio at once. The reader now keeps up with the wire and the consumer
  receives at most the queue's capacity of old frames. Streams built with
  `from_tracks*` use the same defaults; the new constants are
  `media::DEFAULT_INBOUND_FRAME_QUEUE_CAPACITY` and
  `media::DEFAULT_INBOUND_SEND_DEADLINE_MS`.
- Short inbound Opus loss on a WebRTC stream is concealed instead of skipped.
  When one to five 20 ms packets are missing, confirmed by both the RTP
  sequence gap and the matching RTP clock gap, the inbound pump forwards one
  lost-frame indication per missing packet (the previous packet's TOC byte
  with no frame data, RFC 6716 §3.2.1) ahead of the next packet, with the
  missing packets' RTP timestamps; libopus decodes each as 20 ms of
  packet-loss concealment. The decoder used to jump straight from the last
  received frame to the next one. Longer gaps, clock jumps without sequence
  loss, other codecs and packet durations, SSRC or payload type changes and
  telephone-event packets are not concealed. A duplicate or late packet up to
  50 packets behind the last forwarded one of the same Opus source is now
  dropped instead of being decoded out of order.
- `rvoip-webrtc` binds the local audio track and its RTP writer to the
  codec, payload type and clock the offer/answer selected. They used to be
  Opus/48000/2 whatever was negotiated, so on a PCMU-only route, or an
  Opus-first offer answered with G.711, the RTC sender dropped every packet
  (its encoding matched no negotiated codec) after the media pump had been
  told the write succeeded. Routes that contact a target over WebSocket,
  WHIP or WHEP now commit the answered codec/PT to the route, as
  `set_remote_answer` does, instead of keeping their offer's provisional
  Opus. A receive-only (WHEP player) route needs no sender binding and
  refuses outgoing frames at its writer. A renegotiation that would change
  the codec of an audio sender already carrying media is refused, and
  stream setup fails if the sender, payload type or clock do not match the
  route's codec. With the default multi-codec profile, routes now record
  the codec the final answer selected instead of a capability guess.
### Identity

- `rvoip-users-core` RS256 issuers verify the tokens they issue.
  `JwtIssuer::new` built its verification key with
  `DecodingKey::from_rsa_pem` from the private signing PEM, which parses but
  cannot verify, so `validate_access_token` and `validate_refresh_token`
  rejected every RS256 token. The verification key is now built from the
  public modulus and exponent of the PKCS#8 or PKCS#1 signing key, the same
  components `public_key_jwk` publishes. HS256 is unchanged.

### Release process, CI and dependencies

- New `crates/tools/rvoip-bench-uas` (`publish = false`): the Device Under
  Test of the RFC 7501/7502 benchmark release gate
  (`RFC7502_BENCHMARK.md` §3). A terminating UAS on `CallbackPeer` with fast
  auto-accept over UDP or TLS, SDP for signaling-only, RTP or SDES-SRTP calls,
  RTP echo through executor v2's inline media path, `max-cps` admission on
  the stateless new-call gate, `ready.json` / `stats.jsonl` /
  `summary.json` run files with a finish-file drain to true zero, and
  Prometheus `/metrics`.

- Dependency security bumps (#341): `quinn-proto` 0.11.19, `rustls` 0.23.46,
  `rustls-webpki` 0.103.16, `tokio` 1.54.1, and `webpki-roots` /
  `webpki-root-certs` 1.0.11, in the workspace and examples lockfiles.
  RUSTSEC-2026-0387 (`crypto-bigint` 0.5, transitive via the RustCrypto
  elliptic-curve 0.13 stack) is accepted in `deny.toml` until the
  elliptic-curve 0.14 upgrade, since its fix ships only in 0.7.6.
- RUSTSEC-2026-0459 (SQLite before 3.54 can return uninitialized page-cache
  memory for a crafted database and `-wal` pair) is accepted in `deny.toml`
  and the beta gate's `cargo audit`. It reaches rvoip through
  `libsqlite3-sys` 0.30, bundled by `sqlx-sqlite` in `rvoip-users-core`. The
  fixed `libsqlite3-sys` 0.39 is outside every sqlx release's range (0.9.0
  caps it below 0.38 and needs Rust 1.94), and exposure needs an
  attacker-written database file plus `-wal`; users-core opens only its own
  configured database. Revisit when sqlx allows the fixed line.
- `rvoip-rtp-core` now requires tokio 1.41 or later
  (`RuntimeMetrics::global_queue_depth`, #356).
- The orphan-sweep TTL test and the shared setup-teardown scheduler test no
  longer fail on starved CI runners: they wait for the reclaim or scheduler
  pass they assert on instead of checking it as soon as an earlier signal
  fires (#364).
- rtp-core and rvoip-sip tests no longer lose a probed "free" port (bind
  `127.0.0.1:0`, drop, bind again) to a parallel test, and the executor v1/v2
  RTCP report test sends media right before teardown so both executors close
  with an SR on a starved runner.
- Several PRs in this release changed the `rvoip-sip` public API, so the
  baseline (`public-api/rvoip-sip.txt`) must be regenerated in the 0.5.0
  release commit.
- `quinn-udp` 0.5.16 in the workspace and examples lockfiles fixes
  RUSTSEC-2026-0538 (a receive loop that can spin after a truncated
  datagram), which reaches rvoip through `quinn` 0.11 in the QUIC,
  WebTransport, UCTP and MoQ crates. Its `socket2` 0.6 requirement also
  moves `quinn` and `hyper-util` from `socket2` 0.5 to 0.6.
- jsonwebtoken uses its `aws_lc_rs` backend in every workspace crate
  (`rvoip-auth-core`, `rvoip-users-core`, `rvoip-vcon`, `rvoip-stir-shaken`,
  `rvoip-uctp`, `rvoip-moq`), the backend rustls already links. With
  `rust_crypto`, an application that also enabled `aws_lc_rs` (directly or
  through another crate) got both features unified, so jsonwebtoken had no
  default provider and its first encode or decode panicked; rvoip-core reaches
  jsonwebtoken through `rvoip-vcon`, so this hit every rvoip application.
  `rsa` is no longer used for JWT signing. `deny.toml` bans the
  `rust_crypto` feature so the workspace stays on one backend. Applications
  that enabled only `rust_crypto` now need `aws_lc_rs` instead, or must install
  a jsonwebtoken `CryptoProvider` themselves.
- `rvoip-rtp-core` uses `p256` 0.14 (elliptic-curve 0.14). DTLS ECDHE rejects
  a private key that is not exactly 32 bytes with an error instead of
  panicking. Key generation uses the system CSPRNG through `Generate`.
  `webauthn-rs` moves to 0.6.2 (crypto-glue 0.2) because crypto-glue 0.1.17
  pins a pre-release `digest` that cannot coexist with the 0.14 stack.
  RUSTSEC-2026-0387 stays accepted: `crypto-bigint` 0.5 now arrives only
  through `dtls` 0.17, the `rtc-*` 0.20 alphas and `aws-config`.
- `rvoip-sip` parses YAML with `yaml_serde`, the maintained continuation of
  the deprecated `serde_yaml`, under the same `serde_yaml` name.

- The PR Gate now runs the release qualification's rustdoc check (#315).
  A new `rustdoc` specialty gate runs `RUSTDOCFLAGS=-D warnings cargo doc
  --locked --workspace --all-features --no-deps`, the exact command of the
  release gate `build.rustdoc`; a CI policy test fails if the two drift.
  Before, no PR check built documentation, so a broken intra-doc link
  passed every PR check and first failed 0.4.0 qualification (run
  38125328677). The gate is selected when Rust sources, Cargo manifests or
  the lockfile, the toolchain, `.cargo/` configuration, or a document pulled
  into rustdoc with `doc = include_str!(...)` changes (the rvoip-vapi README
  and sip-core's `builder.md` today; a policy test fails if a new include is
  not listed). Main CI runs it unconditionally. Like the other specialty
  gates it has a 45-minute budget, its own Rust cache key and a
  `specialty-rustdoc` receipt that the PR Gate reconciles; the job installs
  `libvpx-dev` because `--all-features` builds rvoip-webrtc's VP8 bindings.
- The rvoip-sip release gates now build with the `test-hooks` feature, as
  the PR and main lanes have since 0.4.0. The 0.4.0 RFC 4028 work gated the
  session-timer tests and fixtures on that feature, and `test.sip-integration`
  built without it, so in the 0.4.0 qualification it ran 0 tests in five
  session-timer targets and 3 of 7 in a sixth (they still ran, and passed, in
  `core.rvoip-sip`). `test.sip-unit`, `test.sip-integration`,
  `test.sip-doctest`, `build.sip-all-targets` and `build.sip-examples` add the
  feature, and so do the matching stages of the local `beta_gate.sh`. A new
  release-tooling test fails when a gate selects rvoip-sip targets broadly
  without `test-hooks`, or names a test or example whose source is gated on
  it. The performance gates name targets that need no hooks and keep their
  measured executables unchanged.
- The Asterisk and FreeSWITCH PBX release gates now check 0.4.0's RTCP and
  RFC 4028 wire behaviour against the real PBXes (#318). Four new
  `examples/pbx` scenarios run in both matrices through the `Endpoint` API:
  `rtcp_mux` (Asterisk UDP and SDES-SRTP, FreeSWITCH UDP), `rtcp_non_mux` and
  `rtcp_mux_declined` (Asterisk UDP and SDES-SRTP) and `session_timer`
  (both PBXes, UDP). Each cell requires reports both ways with `rtt_ms` and
  `remote_*` from `media_quality()`, or no RTCP at all for the declined
  case, and for timers a refresh in both directions plus FreeSWITCH's
  `422`/Min-SE retry. Each cell also records a `pbx` row with the PBX's own
  verdict from its debug output, checked by `examples/pbx/pbx_evidence.sh`.
  A `--scenario all` run, which is what both gates execute, now fails unless
  every one of these cells recorded a passing PBX verdict. The PBX
  configuration is additive: Asterisk gets dedicated `rtcp_mux`/`timers`
  endpoints (x1yy, x2yy, 2301-2302) and FreeSWITCH a `rvoip_udp_rtcp_timer`
  profile on port 5069, so existing rows are unchanged. The cells add about
  four minutes to the Asterisk gate and two to the FreeSWITCH gate. The
  compatibility and RFC matrices list them as release-gated with protected
  evidence pending the first qualification run.
- CI test coverage (#418, #436–#440, #443, #445, #447).
  - Cargo silently skips a target whose `required-features` are off, and a
    test file under a crate-level `#![cfg(feature = ...)]` compiles to an
    empty binary that passes. 51 such targets and 18 cfg-gated test files ran
    in no gate (#443). Eight `feature-targets-*` specialty gates now run them
    on the PRs that touch their crates and on every main push. A policy test
    (`scripts/ci/feature_gate_coverage.py`) models every CI and release cargo
    command and fails on any target that no gate runs or builds. rvoip-sip's
    `perf-tests` harness is covered by the release catalog only, by contract.
  - A `workspace-all-features` gate runs `cargo clippy --locked --workspace
    --all-features --all-targets -- -D warnings` on every PR and every main
    push. Per-package gates never unify features across crates, so a
    workspace-wide `--all-features` build could break unnoticed (#443).
  - The INVITE planner retention qualification, which no gate ran, is now the
    release gate `perf.invite-planner-retention` (#447).
  - Main Gate checks that it plans every workspace crate against the
    `cargo metadata` member count instead of a hard-coded number (#445).
  - The `codec-features-sip` PR gate runs as four concurrent shards. A policy
    test checks that together they run every eligible test target exactly
    once, plus one clippy over every target (#418).
  - `cargo test --workspace --all-features` passes:
    - The facade bundle contracts check each bundle's declared feature
      closure, read from the manifest, instead of `cfg!`, so they hold when
      every feature is on.
    - The rvoip-sip perf scenarios report as ignored in debug builds instead
      of panicking; release builds still run them.
    - Fixtures that failed only under all features or on busy runners are
      fixed in the tests, not the library: a reused RTP sequence space, a
      stale retained-capacity snapshot, and fixed ports inside the ephemeral
      range (#436–#440).
- The Jambonz OSS interoperability peer is re-pinned to the 0.9.15 release
  line (`sbc-inbound` `c5a2ca73…`, `sbc-outbound` `ef2a9ada…`), which upstream
  shipped after 0.9.14 and which failed `interop.jambonz-latest`. Upstream's
  only change is Node 24.22.1 for a TLS vulnerability (`engines.node >=
  24.22.1`), so the lab's pinned source builder image moves from Node 20.20.2
  to `node:24.22.1`. The codeload tarball digests use the same method, which
  reproduces the 0.9.14 digests exactly.

### Documentation

- The published 0.4.0 qualification evidence is now in the repository. The
  release, gate, and performance reports of protected run 38195041080 (PASS,
  214/214 gates, 108/108 legacy requirements, tag `v0.4.0` at `f4d528eaa`)
  are promoted into `crates/sip/rvoip-sip/docs/` and archived with the
  performance evaluation under
  `docs/releases/qualification/20261012T042041Z-38195041080`, rendered with
  the evidence artifact's id and digest instead of `pending-upload`.
- Documents that cited 0.3.9 or 0.3.10 evidence now cite that run: the
  rvoip-sip README, release checklist, compatibility and RFC evidence
  matrices, topology profiles, security posture, `docs/CARRIERS.md`, and the
  PBX lab README. They say which 92 gates were reused from the `d89c1bc34`
  candidate run (only the release notes changed between the two), so no
  reused gate reads as a fresh 0.4.0 run.
- The Jambonz OSS 0.9.14 profile, previously listed as a pending candidate, is
  now cited as protected evidence (`interop.jambonz-matrix`, 63/63 cells).
- New 0.4.0 behaviour appears in the matrices with its evidence: RTCP
  multiplexing and separate-port RTCP (`RTP-5761-MUX`, `RTP-3605-NONMUX`),
  RFC 4028 session-timer conformance (`SIP-4028-TIMER`, now covering
  `422`/Min-SE), in-dialog Request-URIs (`SIP-3261-CORE`), OPTIONS
  keep-alive, and the deployment profiles. Each is marked as covered by unit
  and integration tests only: no 0.4.0 release gate ran them against an
  independent peer. From 0.5.0 the PBX release gates do (see Release
  process, CI and dependencies); their protected evidence is pending.
- The Webex BYOVA implementation specification moves to
  `docs/WEBEX_BYOVA_IMPLEMENTATION_SPEC.md` and records the 0.5 adapter
  integration, its JWS assumptions and the remaining gates.

### Changed

- Unlocked by the Rust 1.95 minimum: **sqlx** 0.8 → 0.9 (runtime SQL built from
  fixed fragments is now marked with `AssertSqlSafe`; vcon-postgres keeps the
  ring rustls provider through `tls-rustls-ring-webpki`), **serial_test** 3 → 4
  (dev only), **parking_lot** 0.12 → 0.13, **sysinfo** 0.31 → 0.40 (perf
  harness only), and the AWS SDK pins above, which take `aws-config` off the
  `crypto-bigint` 0.5 path (RUSTSEC-2026-0387). New Rust 1.95 Clippy lints are
  fixed in `rvoip-codec-core` and the perf harness. (#415)

- **jsonwebtoken** 10.4 → 12.0 in auth-core, users-core, vcon, stir-shaken,
  webex-byova, moq and uctp (11 is skipped). 12.0 fixes the remaining
  `sub`/`iss`/`aud` type confusion, rejects unknown `crit` header extensions and
  refuses empty HMAC keys. (#420)

- **prost** / **prost-build** / **prost-types** 0.13 → 0.14 and **tonic** 0.12 →
  0.14 move together. tonic 0.14 splits prost support out: `rvoip-webex-byova`'s
  `grpc` feature adds `tonic-prost`, and its build script uses
  `tonic-prost-build` in place of `tonic-build`. (#421)

- **axum** 0.7 → 0.8 and **axum-server** 0.8 → 0.9 across users-core, scim,
  rvoip-webrtc (WHIP/WHEP signalling), the `rvoip` facade and vapi's test mock.
  The ten users-core routes, the two SCIM resource routes, the WHIP/WHEP
  resource routes and the browser-demo file route move from `/:id` to `/{id}`;
  new tests send every parameterised users-core and SCIM route a request and
  fail if any is unmatched. users-core's extractors drop `#[async_trait]`, and
  its rate-limit middleware reads `ConnectInfo` from the request extensions
  (axum 0.8 no longer extracts `Option<ConnectInfo<_>>`). The workspace
  axum-server uses its new `tls-rustls-ring` feature, so it no longer turns on
  rustls's aws-lc-rs provider next to the workspace's ring provider. (#422)

- **ordered-float** 4 → 5, **quick-xml** 0.41 → 0.42, **redis** 0.27 → 1.x,
  **cpal** 0.15 → 0.18, **metrics** 0.23 → 0.24 with
  **metrics-exporter-prometheus** 0.16 → 0.18 (moq-relay already installed a
  0.24 recorder, so rvoip's 0.23 metrics never reached it), and the
  **opentelemetry** / **opentelemetry_sdk** / **opentelemetry-otlp** 0.32 → 0.33
  group with **tracing-opentelemetry** 0.33 → 0.34 (`rvoip-infra-common`'s
  optional `otel` exporter). quick-xml 0.42 events are `str`, so the
  registrar's PIDF parser matches names as `str` and reads text with
  `xml10_content()`. With redis 1.x the single-node connection manager takes
  its retry floor as `set_min_delay` and its timeouts as `Option`s, and rvoip
  still sets every timeout explicitly; `cluster_routing::get_slot` is no
  longer public, so the live-cluster test computes key slots itself and
  checks them against Redis reference values. cpal 0.18 removes
  `Device::name()`, so `rvoip-audio-device` and the `sip_client` example name
  devices by `description()`. web-transport 0.13 is not in this group: its
  raw-QUIC sessions no longer carry a URL, which moq-transport uses as the
  session target, so it lands with its own change. (#426)

- **reqwest** 0.12 → 0.13, **tokio-tungstenite** 0.29 → 0.30, **opus** 0.3 →
  0.4 (its `opusic-sys` binding builds the bundled libopus and replaces the
  unmaintained `audiopus_sys`), and `dtls` 0.17.2 → 0.17.3 in the lockfile.
  reqwest 0.13's `rustls` feature turns on aws-lc-rs, which conflicts with the
  workspace's ring-only rustls, so every rvoip crate uses `rustls-no-provider`
  (plus `form` where it posts forms) and installs ring before building a
  client; the tests that build their own clients do the same. The unused
  `tower` 0.4, `tower-http` 0.5 and `mio` 0.8 workspace dependency entries are
  removed. (#427)

- **rand** 0.8 → 0.10, **validator** 0.20 → 0.21 and the RustCrypto wave
  together, since the new RustCrypto releases share rand_core 0.10 and
  hybrid-array: **sha1** / **sha2** / **md-5** 0.10 → 0.11, **hmac** 0.12 → 0.13,
  **aes** 0.8 → 0.9, **ctr** 0.9 → 0.10, **aes-gcm** 0.10 → 0.11, **argon2** 0.5
  → 0.6 with **password-hash** 0.6, and **rsa** 0.9 → 0.10.

  rand 0.10 renames: `thread_rng()` → `rng()`, `gen*` → `random*`,
  `distributions` → `distr`, the extension trait `Rng` → `RngExt`, `RngCore`
  → `Rng`, and `OsRng` → `SysRng` (fallible; key material is drawn with
  `UnwrapErr(SysRng)`, which panics on an OS RNG failure exactly as
  `OsRng` did).

  Digests and cipher blocks are `hybrid_array::Array`: `GenericArray`
  conversions become `TryFrom` (each length is checked first, so none of
  them can fail), `BlockEncrypt`/`BlockDecrypt` become
  `BlockCipherEncrypt`/`BlockCipherDecrypt`, `Hmac::new_from_slice` comes
  from `KeyInit`, and SRTP's SHA-1 fast path calls
  `sha1::block_api::compress`. A digest no longer formats with `{:x}`, so
  hex strings come from `hex::encode` (`rvoip-sip` adds `hex`).

  argon2 0.6 draws the 16-byte salt itself (`hash_password(password)`); the
  PHC strings are unchanged and a new test verifies a hash stored by argon2
  0.5.

  rsa 0.10: `PrivateKey` replaces `RsaPrivateKey`, PEM support is in the
  default `encoding` feature, and the JWK `n`/`e` come from
  `to_be_bytes_trimmed_vartime()` so they stay minimal octets (a test pins
  `e = AQAB` and a 256-byte `n`). (#429)

- **The release split soak runs two hours.** `perf.soak-candidate` (500 active
  calls) soaks for 7,200 s instead of 3,600 s. Its RSS limit (15 MB/h) and window
  (the last 20 minutes of the active phase) are unchanged.

  In 0.5 the receiver's heap warms up for about an hour before it plateaus, so a
  one-hour soak measured the warm-up. A two-hour soak of `main` plateaus at about
  168 MB with −0.52 MB/h over its last 20 minutes; 0.4.0 plateaued at about
  182 MB. The plateau is lower because of #354's smaller per-session maps and
  fixed loss-window ring. The warm-up is longer because of a gradual increase
  across the 0.5 merge trains.

  The release controller job's timeout grows to 270 minutes, and a qualification
  takes about an hour longer. The monolithic soak stays at one hour. (#465)

### Fixed

- `rvoip-amazon-connect`'s `server` feature now enables Opus in rvoip-core's
  media graph (`rvoip-core/opus`). Before, building only with `server` (as
  `examples/13-sip-to-amazon-connect` does) let the media-core transcoder handle
  Opus, but rvoip-core refused the Opus stream, so creating the SIP ⟷ Amazon
  Connect media bridge failed with `ConnectError { class: Mapping }`. (#444)

- A SIP UDP transport bound to an ephemeral port (port 0) no longer sets
  `SO_REUSEADDR`. On Linux that let another reuse-flagged UDP socket, in the
  same process or another, be given the same port and take every datagram sent
  to it, so a call could silently lose its SIP responses and time out. (#454)

### Security

- **Explicit rustls crypto provider.** Every rustls client and server rvoip
  builds now names its provider (ring) instead of using rustls's process-level
  default. Applications whose dependencies compile both rustls providers
  (`ring` and `aws-lc-rs`, for example through an AWS SDK) no longer panic with
  "Could not automatically determine the process-level CryptoProvider". This
  covers:

  - SIP TLS and WSS, client and server, including client-certificate
    verification;
  - the WebRTC WHIP/WHEP HTTPS and WSS listeners, and outbound WHIP and
    WebSocket signaling;
  - the users-core HTTPS listener;
  - the HTTP clients in auth-core (JWKS, token introspection), OIDC, Keycloak,
    audit, IMS-AKA, STIR/SHAKEN and Vapi;
  - the Vapi, Amazon Connect (Chime) and UCTP WebSocket clients, and the UCTP
    QUIC client;
  - LDAP.

  Three dependencies can only use rustls's process-level default:

  - the `dtls` crate behind DTLS-SRTP (`rvoip-rtp-core` `dtls-webrtc`, used by
    SIP DTLS-SRTP calls);
  - redis TLS (`rediss://` in `rvoip-redis`);
  - sqlx Postgres TLS (`rvoip-vcon-postgres`).

  If no process-level rustls CryptoProvider is installed when one of those
  paths first runs, rvoip installs ring; install your own at startup to choose.
  rvoip never replaces a provider that is already installed, and installs one
  nowhere else. (#441)

- **Dependency advisories.**

  - `libsqlite3-sys` moves from 0.30 to 0.40, bundling SQLite 3.54, through
    sqlx 0.9.1. This fixes RUSTSEC-2026-0459 (CVE-2026-119375): opening a
    crafted database together with a `-wal` file of a different page size could
    return uninitialized memory. It affects `rvoip-users-core` and the crates
    built on it (SAML, SCIM, WebAuthn).
  - DTLS-SRTP (`rvoip-rtp-core`'s `dtls-webrtc` feature) moves to `dtls` 0.17.3.
    Its P-256/P-384 0.14 stack uses the fixed `crypto-bigint` 0.7, which removes
    the DTLS path of RUSTSEC-2026-0387 (non-constant-time arithmetic).
  - `cargo deny` and the release audit no longer ignore RUSTSEC-2026-0104,
    -0098 and -0099 (`rustls-webpki`) or RUSTSEC-2026-0185 (`quinn-proto`). The
    locked versions already carry the fixes.

  Two advisories remain accepted. Both come only through `rvoip-webauthn`'s
  `crypto-glue` 0.1, and neither is reachable as a WebAuthn relying party uses
  it, because it only verifies signatures: RUSTSEC-2023-0071 (`rsa` 0.9) and
  RUSTSEC-2026-0387 (`crypto-bigint` 0.5). They go once `crypto-glue` supports
  `rsa` 0.10.0 final.

  Applications with their own lockfile can take the fixes with
  `cargo update -p sqlx -p libsqlite3-sys -p dtls`. (#449)

- SIP UDP transports and RTP/RTCP media sockets no longer set `SO_REUSEADDR`,
  on any port. On Linux the flag let any other local socket that also set it,
  in any process and under any user, bind a live SIP or media port and receive
  every datagram sent to it, so signalling or call audio could be silently
  taken. UDP has no TIME_WAIT, so a port can be bound again as soon as its
  socket closes, including when its process is killed: restarts are not slowed.

  On Windows, where a later `SO_REUSEADDR` socket could take a held port
  whatever the holder set, SIP and media UDP sockets now set
  `SO_EXCLUSIVEADDRUSE` before they bind. The Windows build is compile-checked
  (`x86_64-pc-windows-gnu`) but not tested, since rvoip has no Windows CI. The
  macOS/BSD behaviour follows the BSD socket rules and is not CI-tested either.

  Migration: a second socket can no longer bind a UDP port that an rvoip
  transport still holds. If you paired a wildcard bind with a specific address
  on the same port (for example `0.0.0.0:5060` and `10.0.0.1:5060`), bind each
  interface address explicitly instead. If you started a new process on the
  port before the old one exited, or rebound a port before closing the
  transport that held it, close or stop the old one first. (#456)

- SCIM now enforces a request body limit inside the SCIM router (default 2 MiB,
  set with `ScimConfig::with_max_request_body_bytes`). The router wraps each
  request body in the limit, so it stacks with any limit the application sets
  where it mounts the router and the smallest wins. An outer
  `DefaultBodyLimit::disable()` or a larger outer limit no longer widens the
  limit on SCIM routes, and a smaller outer `DefaultBodyLimit` keeps working.
  axum's own 2 MiB extractor limit still applies too, so to accept SCIM bodies
  over 2 MiB, raise the SCIM limit and also raise or disable `DefaultBodyLimit`
  where the router is mounted. A larger body gets `413 Payload Too Large`.

  SCIM also caps the group members one request may carry (default 10,000, set
  with `ScimConfig::with_max_group_members_per_request`) when it creates or
  replaces a Group, or when a PATCH replaces `members`. Over the cap, the router
  returns a `400` SCIM error with `scimType` `invalidValue`, and the service
  methods return the new `ScimError::InvalidValue`.

  Breaking changes and migration:

  - If you mounted the SCIM router with `DefaultBodyLimit::disable()` (or a
    limit above 2 MiB) and accepted SCIM bodies over 2 MiB, they now get `413`.
    Raise `ScimConfig::with_max_request_body_bytes` to the size you accept; your
    mount already lifts axum's 2 MiB extractor limit.
  - If you provision groups with more than 10,000 members in one request, raise
    `ScimConfig::with_max_group_members_per_request`. The adapter's PATCH
    supports only `replace` of `members`, which carries the whole membership, so
    splitting a group across PATCH requests does not get past the cap.
  - An exhaustive `match` on `ScimError` needs an arm for `InvalidValue`. (#466)

- The `url` dependency moves to 2.5.9, fixing RUSTSEC-2026-0592: in 2.5.8 and
  earlier, `Url::origin()` recursed once per nested `blob:` prefix with no limit,
  so one crafted URL could overflow the stack and abort the process. rvoip's own
  calls to `Url::origin()` are not exposed: the SIP analytics `url` parameter is
  length-limited and must be `http`/`https` first, and WebAuthn origin matching
  rejects a scheme mismatch before it computes origins. Applications with their
  own lockfile can take the fix with `cargo update -p url`. (#469)

## 0.4.0 — 2026-10-11

### Highlights

0.4.0 is a breaking minor release. RTCP is now fully wired: rvoip offers
`a=rtcp-mux` by default, sends RFC 3550-correct reports with a private CNAME,
filters RTCP from strangers, and can run RTCP on a separate port for peers that
decline mux. Per-call media quality, including the peer's RTCP view of the
stream we send, now reaches applications. `rvoip_sip::Config` gains deployment
profiles for public servers, UDP carrier trunks, NAT'd endpoints and mutual-TLS
peering, plus SIP OPTIONS keep-alive. RFC 4028 session timers and in-dialog
request routing are now conformant, and calls survive rejected refreshes.
`rvoip-core` can bound lifecycle retention for long-running workers, owns and
drains its periodic and playback workers, reports resource snapshots, and
encodes TTS for the destination codec. UCTP gains authenticated application
profiles over WebSocket and QUIC and an experimental JavaScript client. G.711
now has one implementation, which fixes corrupted audio from the utility
helpers and the tone generator. Upgrading from 0.3.12: read the
[0.4 migration guide](docs/MIGRATING_0.4.md); live interop with Asterisk 20 and
FreeSWITCH 1.10 is summarised in the
[release notes](crates/sip/rvoip-sip/docs/RELEASE_NOTES_NEXT.md).

### Breaking changes

Each item has a one-line migration; [docs/MIGRATING_0.4.md](docs/MIGRATING_0.4.md)
has before/after code for each.

- **`ConnectionId` and `ConversationId` are no longer tuple structs** (#259).
  They carry a private one-use lifecycle fence, so `ConnectionId(s)` and
  `id.0` no longer compile; newly minted IDs look like
  `conn_<incarnation>_<sequence>` instead of `conn_<uuid>`. Migration: use
  `ConnectionId::from_string(s)` / `ConversationId::from_string(s)` and
  `id.as_str()` or `id.to_string()`; never parse the ID text. `new`,
  `Default`, `Display`, `Eq`/`Hash`/`Ord` and the serde string form are
  unchanged.
- **Public configuration structs are `#[non_exhaustive]`**:
  `rvoip_core::Config`, `rvoip_core::TenantQuotas`, `rvoip_sip::Config`
  (and its `PeerConfig` alias), `rvoip_sip_dialog::api::DialogConfig`,
  `rvoip_websocket::UctpWsConfig`, `rvoip_quic::UctpQuicConfig`, and
  `rvoip_uctp::state::UctpCoordinatorCaps`. Code outside the defining crate
  can no longer build them with a struct literal, including the
  `..Default::default()` form, so later releases can add fields without a
  semver break. Migration: start from a constructor, then assign fields or
  call builders:

  ```rust
  // Before
  let config = Config { max_concurrent_setups: 64, ..Config::default() };

  // After
  let mut config = Config::default();
  config.max_concurrent_setups = 64;
  ```

  Use `Config::default()` (core), `Config::local` / `Config::on` or a
  profile constructor (SIP), `DialogConfig::new` or `Default`,
  `UctpWsConfig::new`, `UctpQuicConfig::new`, and
  `UctpCoordinatorCaps::default()`. `TenantQuotas` gains
  `with_max_concurrent_sessions`, `with_max_concurrent_recordings`, and
  `with_max_concurrent_ai_sessions`, so
  `TenantQuotas::default().with_max_concurrent_sessions(1)` replaces the
  literal. Reading fields and assigning to them is unchanged.
- **New configuration fields** (covered by the item above for constructor
  users): `rvoip_core::Config::capture_session_vcon` (default `true`);
  `rvoip_sip::Config::rtcp_mux_required`, `offer_rtcp_mux`, `rtcp_non_mux`,
  `rtcp_reduced_minimum_interval`, `rtcp_xr_voip_metrics`,
  `active_call_rtcp_counts_as_media`, `media_quality_interval`,
  `options_keepalive_targets`, `options_keepalive_interval_secs` and
  `sip_allow_tls_contact_on_sips`; `UctpWsConfig::application_handler`; and
  `UctpCoordinatorCaps::application_handler_timeout`. Migration: none when
  you start from a constructor; every default preserves 0.3.12 behaviour
  except the RTCP defaults below.
- **`TtsPlayback::audio_format()` is a new required method** (#291). rvoip
  now encodes and paces TTS output for the destination stream instead of
  forwarding payloads unchanged. Migration: return
  `TtsAudioFormat::PcmS16Le { sample_rate_hz }` for PCM output, or
  `TtsAudioFormat::Encoded { codec }` when the provider already emits one
  20 ms packet per frame in the destination codec.
- **`TtsRequest` gains `destination_codec: Option<CodecInfo>`** (#291).
  `play_audio` fills it with the stream's negotiated codec and leaves
  `sample_rate_hz` unset. Migration: add `destination_codec: None` to
  struct literals (or use `..Default::default()`), and read it in providers
  that can synthesize directly in the destination codec.
  `TtsProvider::synthesize_for_codec` and `media_graph::encode_pcm_prompt`,
  which existed only on `main` before this release, were removed again in
  favour of this field and the shared playback encoder.
- **`rvoip_sip::Event::MediaQualityChanged` gains `quality: MediaQualityStats`**
  (#306); its existing integer fields are kept. Migration: add `..` to
  exhaustive struct patterns, or read the new field.
- **`rvoip_sip::Event` gains `PeerReachabilityChanged { target, reachable,
  status_code }`** (#305). Migration: add an arm (or a wildcard) to
  exhaustive `match`es on `Event`.
- **Low-level INVITE authentication retry signatures.** rvoip-sip-dialog's
  `DialogManager::send_invite_with_auth_options` now takes
  `(dialog_id, InviteAuthRetryOptions)` instead of eight positional
  arguments, so the retry keeps the original registered-flow routes; and
  `rvoip_sip::internals::DialogAdapter::resend_invite_with_auth` gains
  `learned_min_se: Option<u32>`. `UnifiedDialogApi` and the rvoip-sip
  facade are unchanged. Migration: pass the retained
  `InviteAuthRetryOptions` (fields `sdp`, `authorization_headers`,
  `extra_headers`, `from_display`, `contact_uri`, `outbound_proxy_uri`,
  `supported_100rel`), and `None` for `learned_min_se` unless a 422 set it.
- **Quality structs gain fields** (#306, #304). `rvoip_core::QualitySnapshot`
  gains `rtt_ms`, `remote_packet_loss_pct` and `remote_jitter_ms`;
  infra-common's `MediaQualityMetrics` gains packet counters, `rtt_ms` and
  `remote_*`; media-core's `QualityMetrics` gains packet counters and
  `remote_*`; rtp-core's `RtpSessionStats` gains `rtcp_packets_received`,
  `rtcp_packets_rejected`, `peer_report` and `peer_bye`. Migration: add
  `..Default::default()` to struct literals (media-core's `QualityMetrics`
  has no `Default`; build it with `QualityMetrics::from_rtp_stats`).
- **media-core `MediaSessionInfo` gains `rtcp_port: Option<u16>`** (#307).
  Migration: add `rtcp_port: None` to struct literals, or start from
  `MediaSessionInfo::default()`.
- **RTCP defaults changed** (#303, #304). Every SDP offer now carries
  `a=rtcp-mux`; the periodic report interval follows RFC 3550 (five-second
  minimum, randomised) instead of one second, and `RTCP_MIN_INTERVAL` is now
  five seconds; RFC 3611 XR is off unless enabled; the SDES CNAME is a random
  per-session value instead of `$USER@hostname`; a call whose answer declines
  mux sends no RTCP at all (including no BYE) unless `Config::rtcp_non_mux`
  is on; inbound RTCP is accepted only from the call's peer. Migration:
  `Config::offer_rtcp_mux = false` restores the 0.3.x offer for a peer that
  mishandles the attribute; `Config::rtcp_xr_voip_metrics` or
  `RtpSession::set_rtcp_xr_enabled(true)` re-enables XR;
  `Config::rtcp_reduced_minimum_interval` opts into the RFC 3550 §6.2
  reduced minimum; read the CNAME from `RtpSession::cname()`.
- **RFC 4028 90-second floor** (#310). `Config::validate`, and so peer
  construction, rejects `session_timer_secs` or `session_timer_min_se`
  below 90 seconds and `session_timer_secs` below `session_timer_min_se`.
  Migration: use intervals of at least 90 s; tests that need second-scale
  timers enable the `test-hooks` feature and set
  `Config::session_timer_allow_short_intervals_for_testing`.
- **Profiles now enable session timers** (#305). `Config::carrier_sbc` and
  `Config::proxy_rtpengine` set `session_timer_secs = Some(1800)` and
  `session_timer_min_se = 90`. Migration: set `session_timer_secs = None`
  after the constructor to keep 0.3.12 behaviour.
- **`Config::freeswitch_internal` is deprecated** (`since = "0.4.0"`, #305).
  Migration: `Config::lan_pbx(name, bind, advertised)`; it only set
  `strict_codec_matching`, which every constructor already enables.
- **Dropping `UctpWsAdapter` now stops its listener** (#293). The accept loop
  used to keep running detached; now dropping the final adapter cancels
  admission and inbound peers, and `UctpWsServer` is no longer a
  constructible unit struct. Migration: keep the adapter alive for as long
  as it should serve, and stop it explicitly with `begin_drain()` and
  `shutdown(budget).await`.
- **Tenant quota updates are reconciled against configured capacity**
  (#275). Shrinking or removing a limit while its permits are held now
  returns an error instead of over-admitting, and limits beyond Tokio's
  semaphore capacity are rejected. Migration: drain affected work before
  shrinking or removing a busy tenant's limit.
- **G.711 utility output changed** (#273). `codec_core::utils` table, batch
  and SIMD helpers and media-core's tone generator now produce standard
  G.711 bytes and samples; they used to disagree with the canonical codec
  for every input. Migration: none for standard peers; anything that
  stored or compared the old utility output must regenerate it.

### SIP

#### RTP/RTCP multiplexing offer (#303, #260)

- rvoip-sip now offers RTP/RTCP multiplexing by default. Every SDP offer it
  generates (initial INVITE, re-INVITE and UPDATE, hold and resume, the
  late-SDP offer in a 200 OK, and the session-less hold/active fallback)
  carries `a=rtcp-mux` (RFC 5761), so periodic RTCP reports flow on the
  single media socket whenever the peer answers with `a=rtcp-mux`. Before
  this, offers omitted it and RTCP never flowed on calls rvoip originated.
  Answers are unchanged: they echo `a=rtcp-mux` only when the offer had it.
- When the answer declines mux, the call carries no RTCP at all, per RFC 5761
  §5.1.1: no periodic reports, and no RTCP BYE at teardown, either to the RTP
  port or to RTP port + 1. rtp-core's `RtpSession::close` now sends its BYE
  only when mux was negotiated. Without `Config::rtcp_non_mux`, offers carry
  no `a=rtcp:` fallback port.
- Opt out with `Config::offer_rtcp_mux = false` for a peer that mishandles
  the attribute; offers then match 0.3.x. `Config::rtcp_mux_required`
  (added in this release, default `false`) is the strict mode: offers carry
  `a=rtcp-mux` and `a=rtcp-mux-only`, and offers or answers without
  multiplexing fail before the staged negotiation commits. It overrides the
  opt-out and always offers mux.

#### Deployment profiles and OPTIONS keep-alive (#305)

- `rvoip_sip::Config` has a profile constructor for each common way to
  deploy a SIP server or endpoint. A profile only fills in documented
  defaults: everything it sets stays a public field you can change
  afterwards, and each profile's rustdoc lists the fields it sets.
- New `Config::carrier_trunk_udp(name, bind, public, trunk_proxy_uri)`: a
  plain UDP trunk authenticated by source IP. Public signaling and media
  address, outbound proxy to the trunk SBC, playout buffer, 1800 s session
  timers; no TLS, no SRTP, no REGISTER.
- New `Config::public_server(name, bind, public)`: a server on a public or
  1:1-NAT address. Advertised SIP and media addresses, ICE Lite, playout
  buffer, 1800 s session timers. Chain `tls_reachable_contact(...)` for a
  TLS listener.
- New `Config::behind_nat(name, bind, stun_server, sip_instance)`: an
  endpoint behind NAT. TLS RFC 5626 registered flow with CRLF keep-alive,
  STUN, ICE Full, `rtcp_mux_required = true`, playout buffer.
- New `Config::tls_direct_routing(...)`: an SBC peering over mutual TLS,
  modelled on Microsoft Teams Direct Routing's SBC requirements (not
  certified or tested against Teams). TLS listener with an FQDN Contact,
  required client certificates, SDES-SRTP required, ICE Lite, OPTIONS
  keep-alive to the peer, 1800 s session timers, no REGISTER.
- `Config::carrier_sbc` now turns on RFC 4028 session timers
  (`session_timer_secs = Some(1800)`, `session_timer_min_se = 90`), so a
  call whose far end vanished without a BYE ends within 30 minutes.
- `Config::proxy_rtpengine` is no longer a placeholder: it adds the playout
  buffer and 1800 s session timers. Its docs now say plainly that rvoip-sip
  does not speak RTPengine's `ng` control protocol; the proxy anchors media.
- `Config::freeswitch_internal` is deprecated in favour of
  `Config::lan_pbx`. It only set `strict_codec_matching`, which every
  constructor already enables. `Config::local_lab` stays, documented as an
  alias of `Config::local`.
- New `Config::options_keepalive_targets` and
  `Config::options_keepalive_interval_secs` (default 60): the coordinator
  pings each target with an out-of-dialog `OPTIONS` once per interval,
  carrying `Config::contact_uri` as its Contact, and publishes the new
  `Event::PeerReachabilityChanged { target, reachable, status_code }` on the
  first outcome and on every change; 408, 503 or no response counts as
  unreachable. Off unless targets are listed.
- `Config::tls_reachable_contact` now advertises the TLS listener on
  `Config::sip_advertised_addr`'s IP when that is set and
  `Config::tls_advertised_addr` is not, instead of leaving a wildcard bind
  unadvertised or advertising a private bind address.
- `Config::validate` rejects `session_timer_secs` below
  `session_timer_min_se` and `options_keepalive_targets` entries that are not
  SIP URIs.

#### Session timers (RFC 4028) and in-dialog routing (#309, #310)

- As the UAS, a 2xx no longer carries `Require: timer` when the INVITE did
  not advertise `timer` in `Supported` or `Require` (§9). rvoip still runs
  the timer for such callers and names itself the refresher
  (`refresher=uas`), including when a proxy inserted `Session-Expires`. A
  caller that supports timers but proposes an interval below the local
  Min-SE gets 422 with `Min-SE`. The answered interval is never below the
  request's `Min-SE`; a large peer Min-SE now raises the interval instead of
  rejecting the call with 422.
- Session-timer headers are added only to 2xx answers to INVITE and UPDATE.
  A 2xx to BYE, INFO or another method no longer carries `Session-Expires`
  or `Require: timer`.
- The non-refresher now sends its `BYE` (`Reason: SIP;cause=408`) at
  `interval - min(32, interval / 3)`, as RFC 4028 §10 recommends, instead of
  at the full interval. The refresher still refreshes at half the interval.
- Refresh requests now always carry `refresher=uac`. The parameter names a
  role in the refresh transaction, so a refresher that answered the call
  used to send `refresher=uas` and hand the job to its peer (§5, §7.4).
  Refreshes also carry the largest `Min-SE` received in a 422 on the dialog.
- When the peer rejects the refresh UPDATE (for example 405 from a peer that
  does not support UPDATE), the re-INVITE fallback now reaches the wire. It
  used to carry a second `Session-Expires` and `Min-SE` and have no offer, so
  it never got built and the call was torn down with a 408 BYE at the first
  refresh. The refresh re-INVITE now re-offers the current local SDP
  unchanged (§7.4).
- Other re-INVITEs (hold, resume, renegotiation) now carry the negotiated
  interval and keep the current refresher. They used to propose the
  configured interval with `refresher=uac`, which could hand the refresh to
  the side that was not running a refresh timer.
- A rejected session refresh no longer ends the call (RFC 4028 §10). Only a
  refresh that times out, whose transport fails, or that draws 408 or 481
  ends the session with a `Reason: SIP;cause=408` BYE; such an UPDATE no
  longer tries a re-INVITE first. Any other non-2xx used to tear the call
  down too. Now 491 Request Pending is retried with the same method after the
  RFC 3261 §14.1 backoff (2.1–4 s for the side that placed the call, 0–2 s
  for the other). 422 is retried at once with the response's `Min-SE` as both
  the floor and the minimum interval (§7.4). A rejected UPDATE still falls
  back to re-INVITE. Any other rejection of the re-INVITE (488, 403, 5xx, …)
  keeps the call and logs a warning. One more refresh is attempted halfway to
  the BYE deadline (at most once per interval, within the four-retry cap);
  if that is rejected too, the session expires at the end of the current
  interval unless the peer refreshes it or another re-INVITE or UPDATE
  succeeds first.
- The 2xx to a session refresh now renegotiates the timer (RFC 4028 §7.2,
  §7.4). Its `Session-Expires` interval and refresher replace the old ones,
  so a peer can lengthen the interval or take over refreshing. A 2xx without
  `Session-Expires` to a refresh that proposed one turns the timer off. Both
  used to be ignored.
- An incoming refresh is answered with its own interval and refresher
  (§9), within the local Min-SE, and the new values take effect. The 2xx used
  to echo the dialog's previous values. A timer-capable peer whose refresh
  asks for less than the local Min-SE now gets 422 with `Min-SE`, as on the
  initial INVITE.
- Refreshes use UPDATE only when the peer has not ruled it out: a peer whose
  `Allow` header (from its INVITE, re-INVITE, UPDATE or 2xx) omits UPDATE is
  refreshed with re-INVITE from the start. A held call can now be refreshed
  with re-INVITE; that refresh used to be dropped and the call expired.
- RFC 4028 §5 floor: `Config::validate` (and so peer construction) rejects
  `session_timer_min_se` below 90 seconds, `session_timer_secs` below 90
  seconds, and a `session_timer_secs` below `session_timer_min_se`. A caller
  without timer support whose request carries a proxy-inserted
  `Session-Expires` below the local Min-SE is answered with the Min-SE
  instead of the smaller value; a timer-capable caller still gets 422.
  Tests that need second-scale intervals set
  `Config::session_timer_allow_short_intervals_for_testing`, which exists
  only with the `test-hooks` feature; every rvoip-sip CI lane now builds with
  `test-hooks` so those tests and process fixtures run.
- In-dialog UPDATE and re-INVITE now use the remote target (the peer's
  `Contact`) as the Request-URI, as RFC 3261 §12.2.1.1 requires. They used
  the peer's From/To URI, so a refresh sent by rvoip as the called party
  could go to the wrong host.
- In-dialog REFER, MESSAGE, INFO, NOTIFY, OPTIONS and every other in-dialog
  request now use the remote target (the peer's `Contact`) as the
  Request-URI, as RFC 3261 §12.2.1.1 requires; the To header keeps the
  peer's address. Blind and attended transfers used to send the REFER to the
  host in the peer's From/To URI. PRACK now targets the early dialog's
  remote target, which is taken from the reliable 18x `Contact`.

#### Authentication retries

- An INVITE that is authenticated after a 422 now keeps the interval the 422
  asked for (RFC 4028 §7.4). The 401/407 retry used to fall back to the
  configured `Session-Expires`, so a PBX with a higher Min-SE (FreeSWITCH
  with Min-SE 120 behind proxy auth) answered it with a second 422. That
  cost a round trip and spent the two-retry 422 budget, and one more
  challenge, such as a stale nonce, failed the call with 422. A later 422
  with a smaller `Min-SE` no longer lowers the floor already learned.
- A 401/407 retry of an INVITE to a registered contact (RFC 5626, as used by
  the `carrier_sbc` and `behind_nat` profiles) now goes out on the same
  registered flow as the original INVITE. dialog-core's
  `send_invite_with_auth_options` used to drop the flow routes and resolve
  the contact address instead, which sits behind the client's NAT. The
  core method now takes the retained `InviteAuthRetryOptions` and passes
  them through unchanged. In-dialog and REGISTER retries already reused
  their stored request options.
- Digest credentials retained across INVITE retries are re-signed rather
  than resent (RFC 7616 §3.4). The 422 retry, and a 401 retry that keeps an
  earlier proxy credential, now carry the next `nc` for that nonce and a new
  `cnonce`. They used to repeat `nc=00000001`, which registrars and proxies
  that track nonce counts reject as a replay. A new nonce, including one
  from a `stale=true` challenge, still starts at 1. REGISTER refreshes
  already counted correctly and now have a test.

#### Transport, TLS and dialog robustness

- Re-INVITE answers could be lost to a race on fast networks. The state
  lane that sends a re-INVITE stores the pending offer when the lane is
  released, after the transport write returns, and a peer on a LAN or
  loopback could answer inside that window. A 200 OK was then taken for a
  retransmission (ACKed and dropped), and a 488 was rolled back unreported,
  so `renegotiate_media` waited until its deadline. Final responses to a
  client re-INVITE, and matched UPDATE/re-INVITE completions, now wait for
  the sending lane before correlating with the pending offer.
- Shutdown no longer fails when a BYE was answered just before it.
  dialog-core answers a BYE with 200 OK and then delivers `ByeReceived` to
  the session layer from a cleanup job; shutdown closed the session layer's
  event intake first, so that delivery was quarantined and dialog stop
  failed permanently with `dialog-stop`. `run_shutdown_sequence` now calls
  the new `drain_bye_cleanup_before_shutdown` (bounded at 5 s): it stops
  accepting BYEs, waits for in-progress BYE handlers and their cleanup, then
  closes the session layer.
- An outbound INVITE whose first TLS write failed could hang
  `OutboundCallBuilder::send()` forever, for example when a TLS 1.3 server
  rejects the client certificate with `certificate_required` just after the
  handshake. Three cleanup races are fixed. A closed or exhausted failover
  plan with no live plan now counts as the INVITE's terminal failure
  (RFC 3261 §8.1.3.1). An INVITE the transaction layer dropped before its
  first write began, or whose route is pinned to a connection that has
  closed, is treated as unreachable, so no CANCEL is attempted or awaited
  for it. Under CPU contention such failures now settle in about 300 ms.
  As a backstop, `send()` waits at most 5 s for rollback while release
  continues as a retained lifecycle task. A call whose INVITE did reach the
  wire before the connection closed can still take until Timer B (32 s) to
  report failure; see Known issues.
- Outbound SIP resolution no longer holds a dialog shard write lock while
  awaiting DNS (#264). A slow resolver used to block dialog lookups on that
  shard during BYE, initial INVITE, PRACK, and initial or refreshed
  SUBSCRIBE; routing data is now captured under the lock and the lock is
  released before resolution. No public API change.
- An initial INVITE rejected while its early dialog is being created now gets
  exactly one final response (#283): 400 for protocol validation failures,
  500 for other early-dialog failures, sent before any dialog or application
  setup event exists. Fixed, payload-free diagnostic reasons name the known
  setup failures; peer or provider text never enters them.
- Opt-in TLS Contact compatibility (#287): `Config::sip_allow_tls_contact_on_sips`
  (default `false`, or `RVOIP_SIP_TLS_CONTACT_COMPATIBILITY=true|false`)
  accepts a SIPS INVITE whose Contact is an explicit
  `sip:...;transport=tls` URI when it arrived on an observed TLS server
  transaction. Only the internal remote target is normalised to SIPS; a
  claimed TLS Via over another transport is not enough, and the advertised
  Contact stays SIPS.
- For dialogs admitted that way with no route set and a Contact IP matching
  the observed peer, in-dialog requests such as BYE reuse the accepted TLS
  connection instead of dialling the advertised Contact (#288). The flow is
  used only while the request and remote target still equal the pinned
  Contact and no Route header exists; a dead flow fails rather than
  reconnecting, and flow identity is process-local and never restored from
  persisted dialogs.
- Structured response diagnostics keep the analytics-block redress profile
  (#290): for `Reason: SIP;cause=603;v=analytics1` only, a bounded location,
  HTTP(S) redress URL (credentials, query and fragment stripped), telephone
  and email are projected; other parameters are still discarded. `url` is
  now a normal dependency of rvoip-sip.
- The inbound `MediaStream` pump reframes variable-duration Opus (2.5–120 ms
  packets) into the encoder's 20 ms frames before re-encoding (#286), so
  valid non-20 ms packets no longer fail encoding and drop audio from a
  bridge. Partial PCM is reset on discontinuities, invalid shapes and codec
  changes; input over 120 ms is rejected.

#### SIP documentation

- `rvoip_sip::Config::playout` now documents the inbound jitter buffer in
  full: what it does, the `PlayoutConfig` knobs with defaults and units, its
  latency cost (~40 ms at the default depth), when to enable it (routes over
  the public internet, carrier trunks) and when to leave it off (LAN, lab),
  with compiled examples. `PlayoutConfig` and its fields in
  `rvoip-media-core` are documented to match. No defaults changed.
- `Config::rtcp_mux_required` is now the reference for RTCP behaviour: it
  describes both paths, multiplexed by default and a separate port with
  `rtcp_non_mux`, and what a peer that declines mux loses without it (no
  RTCP quality statistics; SBCs that use RTCP for dead-media detection may
  tear the call down).
- The rvoip-sip README gains a "Media options" section with a decision table
  naming the profile and settings to start from for each deployment shape,
  and an RTCP section that points non-mux PBXes and carriers at
  `rtcp_non_mux`. `docs/MEDIA_QUALITY.md` documents the media quality API
  and `docs/TUNING.md` gains "RTCP Reporting".
- `docs/SIP_DIAGNOSTIC_OBSERVER_PROPOSAL.md` proposes application-scoped SIP
  diagnostic observation (#281). It is a design proposal, not an
  implemented API.

### RTP/RTCP and media quality

#### RFC 3550 reporting and inbound filtering (#304, #260)

- The periodic RTCP task now starts whenever a report generator exists, even
  before SDP supplies a peer, skips transmission until a peer is known, and
  resolves the current destination on each tick (#260). Calls whose remote
  address arrives in late SDP, or whose peer changes, keep reporting, and
  reports stop when the session closes.
- Sender Reports carry the RTP timestamp of the stream's media clock at the
  report's NTP time — the last sent media timestamp extrapolated at the clock
  rate (RFC 3550 §6.4.1) — instead of wall-clock milliseconds (periodic) or a
  frozen scheduler value (`send_sender_report`). Telephone-event packets do
  not move the anchor.
- A session that has not sent RTP in the last two report intervals sends a
  Receiver Report with its report blocks instead of an SR with zero counts
  (RFC 3550 §6.4).
- The periodic report interval follows RFC 3550 §6.2/§6.3 and Appendix A.7:
  5% of the session bandwidth (derived from static payload types, else
  80 kbit/s; `RtpSession::set_bandwidth` overrides), members and senders from
  observed SSRCs, a five-second minimum halved before the first report,
  randomisation over [0.5, 1.5] and the e − 3/2 compensation. Reports
  previously went out every second. `RTCP_MIN_INTERVAL` is now five seconds.
  New `Config::rtcp_reduced_minimum_interval` (default `false`) enables the
  §6.2 reduced minimum (360 / session kbit/s).
- Every report and the close-time BYE carry an SDES CNAME. The CNAME is a
  random 96-bit base64 value per session (RFC 7022) rather than
  `$USER@hostname`; `RtpSession::cname()` returns it. The `hostname`
  dependency is removed.
- RFC 3611 VoIP-metrics XR is no longer appended to every report. It is off
  by default; `RtpSession::set_rtcp_xr_enabled` switches it per session, and
  new `Config::rtcp_xr_voip_metrics` (default `false`) enables it for calls
  whose peer SDP carries `a=rtcp-xr` naming `voip-metrics`. Media-core
  carries both policies as `RTCP_XR_PARAMETER` and
  `RTCP_REDUCED_MINIMUM_PARAMETER`.
- Inbound RTCP is accepted only from the call's expected peer: its signalled
  or latched address, or a remote SSRC already sending RTP. A neighbouring
  call's non-mux peer sending RTCP to its RTP port + 1 — this session's RTP
  port under consecutive allocation — no longer feeds this call's reports,
  RTT, or BYE handling. `RtpSessionStats` gains `rtcp_packets_received` and
  `rtcp_packets_rejected`.
- New `Config::active_call_rtcp_counts_as_media` (default `false`) lets RTCP
  from the call's peer count as activity for the active-call no-media and
  media-idle watchdogs, so held or silent calls that still report are kept.

#### Separate RTCP port for peers that decline mux (#307)

- New `Config::rtcp_non_mux` (default `false`, builder `with_rtcp_non_mux`)
  gives each call an even RTP port and RTP port + 1 for a separate RTCP
  socket (RFC 3550 §11), reserved together so concurrent calls never
  collide. Calls rvoip offers reserve the pair up front; inbound calls only
  when the offer lacks `a=rtcp-mux`. Offers carry `a=rtcp:<port>` (RFC 3605)
  beside `a=rtcp-mux` (never beside `a=rtcp-mux-only`), and answers to
  non-mux offers carry it too. When the peer declines mux, periodic SR/RR and
  the close-time BYE go from the RTCP port to the peer's `a=rtcp:` address
  or its RTP port + 1, never to its RTP port; inbound RTCP on the port gets
  the same peer filter, SRTCP covers it under SDES-SRTP, and a NAT-mapped
  peer RTCP source is learned only from the latched RTP stream's SSRC on the
  same IP. When the peer accepts mux, the RTCP port is released when the
  negotiation commits. A call that keeps its RTCP port uses two ports, which
  halves capacity per media port range. Not used with ICE, DTLS-SRTP keying,
  strict `rtcp_mux_required`, or signalling-only media. Enables PBXes such as
  Asterisk with default pjsip settings, and carriers without mux, to get RTCP.
- rtp-core: `PortAllocator::allocate_rtp_rtcp_pair` and
  `release_session_port`; `RtpSession::new_event_driven_with_rtcp_socket`,
  `set_remote_rtcp_addr`, `local_rtcp_addr` and `release_rtcp_socket`;
  `UdpRtpTransport::set_rtcp_mux`, `release_rtcp_socket` and
  `local_rtcp_socket_addr`. media-core: `RTCP_SEPARATE_PORT_PARAMETER`,
  `REMOTE_RTCP_ADDR_PARAMETER`, `MediaSessionInfo::rtcp_port` (new public
  field) and `MediaSessionController::release_rtcp_port`.

#### Per-call media quality reaches the application (#306)

- `rvoip-sip` adds `UnifiedCoordinator::media_quality(&SessionId)` and
  `SessionHandle::media_quality()`, returning `MediaQualityStats`
  (`#[non_exhaustive]`): packets sent/received/lost, local loss percent,
  jitter (ms) and MOS estimate for the received stream, plus `rtt_ms`,
  `remote_packet_loss_percent`, `remote_packets_lost` and `remote_jitter_ms`
  from the peer's RTCP reports about the stream we send. Peer-reported
  fields are `None` until RTCP arrives and stay `None` for calls without
  RTCP (no negotiated `a=rtcp-mux` and no `rtcp_non_mux` port).
- New `Config::media_quality_interval` (`with_media_quality_interval`),
  default `None`: when set, every call with media publishes
  `Event::MediaQualityChanged` on that cadence. Previously that event had no
  production source. The event gains a `quality: MediaQualityStats` field
  (breaking for exhaustive patterns); its existing integer fields are kept.
  A zero interval fails `Config::validate`.
- `rvoip-core`: `QualitySnapshot` gains `rtt_ms`, `remote_packet_loss_pct`
  and `remote_jitter_ms` (`Option`s; breaking for struct literals — add
  `..Default::default()`). With the SIP sampler on, SIP media streams report
  `has_quality_measurement() == true`, `Event::MediaQuality` fires for SIP
  connections, and `spawn_media_quality_sampler` averages the optional fields
  only over streams that carry them. `RvoipAppBuilder::media_quality_interval`
  now also enables the SIP sampler at the same cadence.
- `rtp-core`: `RtpSessionStats::peer_report` retains the latest RTCP report
  block a peer sent about our SSRC (`PeerReceptionReport`: reporter SSRC,
  fraction and sign-extended cumulative loss, extended highest sequence,
  jitter in timestamp units and ms, LSR/DLSR RTT, receive time), and
  `RtpSessionStats::peer_bye` records an inbound RTCP BYE. Previously these
  were only logged.
- `media-core`: `QualityMetrics` gains packet counters and `remote_*`
  fields (`QualityMetrics::from_rtp_stats`), the cross-crate
  `MediaQualityMetrics` gains counters, `rtt_ms` and `remote_*`, and
  `MediaSessionController::get_media_quality` /
  `publish_media_quality_updates` sample calls. `MediaEventHub` now maps
  `StatisticsUpdated` and `QualityDegraded` to
  `MediaQualityUpdate` / `MediaQualityDegraded` with the real session id,
  and the legacy `MediaEventAdapter` no longer publishes a fabricated MOS
  for an `"unknown_session"`.

### Media and codecs

- One G.711 implementation for every build and caller (#273, refs #257).
  The public `codec_core::utils` scalar, table, batch and SIMD helpers used
  a duplicate algorithm that disagreed with the canonical codec for all
  65,536 PCM inputs and all 256 encoded bytes (PCM silence became `0x4d`
  instead of `0xff`). They now delegate to the ITU-T reference module, which
  is compiled unconditionally as `codecs::g711_reference` so
  `--no-default-features` builds and the fuzz crate compile, and the static
  decode tables are generated from it. Public signatures and table symbols
  are unchanged; the A-law scalar decoder is now `const`. All encodes and
  decodes for both laws match an independent port of ITU-T G.191 `g711.c`.
- media-core's tone generator used its own simplified mu-law encoder that
  mapped silence to full-scale negative, so every negotiated codec carried
  distorted tone audio. It now uses the reference encoder and has an SNR
  regression test. The uncompiled media-core `codec/g711.rs` tables were
  removed.
- Decoded stereo playout advances the RTP timestamp by samples per channel
  (#276). A 20 ms 48 kHz stereo frame used to advance 1,920 ticks instead
  of 960 and skip the following packet.
- The single-speaker RTP receive path normalises a replacement SSRC's
  independent RTP clock onto the call timeline and gives it a fresh decoder
  (#285). A replacement source needs two advancing sequential packets;
  late or duplicate packets are rejected before decode, and the new decoder
  is committed only after a successful decode, so a peer that swaps SSRC no
  longer causes a clock jump or Opus state carried over from the old
  source.

### Core and orchestrator

- Bounded lifecycle retention (#259). `Orchestrator::configure_bounded_connection_lifecycles(maximum)`,
  called before adapters are registered, bounds the retained connection,
  session and conversation rows instead of cumulative calls; published
  0.3.12 kept every retired connection ID for the life of the process and
  failed closed at 262,144 admissions. IDs are minted with a
  process-incarnation namespace, a checked monotonic sequence and a shared
  one-use fence, and in bounded mode only freshly minted IDs can create a
  connection or conversation; string and serde copies remain valid for
  lookups. Rows are reclaimed after cleanup completes. Compatibility mode,
  the default, keeps the fail-closed tombstones.
- `Orchestrator::release_closed_conversation` releases a closed conversation,
  its ended sessions and tenant membership once the application has
  archived what it needs. In bounded mode applications must call it after
  every conversation teardown; closed history counts against the budget
  until released, and neither `close_conversation` nor the idle closer
  releases it. `bounded_connection_lifecycles_enabled` reports the mode.
- `Orchestrator::connection_id_budget_usage()` returns the retained
  connection-ID count and limit for monitoring and worker rotation (#265).
  It is a read-only snapshot; it releases nothing.
- New `Config::capture_session_vcon` (default `true`) lets deployments
  without a vCon exporter turn off the default in-memory session vCon
  capture. `ConversationOpened` and `SessionStarted` are emitted after the
  bounded registry lock is released.
- Tenant quota updates are serialised with recording and AI permit
  reservation and reconciled against the previously configured total, and
  both limits are validated before either changes (#275). Repeating a limit
  is idempotent while permits are held, increases add capacity, decreases or
  removal require the affected permits to drain, and limits beyond Tokio's
  semaphore capacity are rejected without panicking.
- Periodic SDK workers (media quality sampler, idle closer, capacity
  scheduler) run under a bounded supervisor (#277): one worker per role
  (first cadence wins), zero intervals rejected, only a weak owner held
  between ticks, and a terminal `drain_periodic_tasks()` integrated into
  lifecycle shutdown. New fallible `try_spawn_media_quality_sampler`,
  `try_spawn_idle_closer` and `try_spawn_capacity_scheduler`; the existing
  `spawn_*` methods log failures. A worker that exited, for example by
  panicking, is replaced on the next start request.
- TTS playback can be cancelled while it waits for transport queue capacity,
  not only while reading the source (#282). Playback workers are owned by a
  bounded supervisor (at most max(64, 4 × setup capacity)), fenced against
  connection teardown, cancelled on terminal teardown, and drained with
  `drain_playback_tasks()`; `playback_task_count()` reports them.
  Completed/Cancelled/Failed outcomes are preserved; Completed means the
  transport queue accepted the audio, not that the peer played it.
- `Orchestrator::play_pcm(connection_id, PcmPlaybackSource)` plays
  caller-fed mono PCM through the negotiated audio stream (PCMU, PCMA and
  feature-enabled Opus), resampling with media-core and pacing 20 ms frames
  on a fixed schedule; `PcmPlaybackSource::channel(rate, capacity)` returns
  a bounded `PcmPlaybackSender`.
- TTS is codec-aware (#291). `TtsRequest::destination_codec` carries the
  stream's negotiated codec, and `TtsPlayback::audio_format` declares PCM
  (`TtsAudioFormat::PcmS16Le`) or already-encoded output
  (`TtsAudioFormat::Encoded`). PCM is re-framed to 20 ms, zero-padded and
  encoded through the same encoder as `play_pcm`; encoded output must match
  the destination by name, clock rate and channel count and is re-stamped
  with the destination stream id, payload type and RTP timestamps.
  Mismatches fail `play_audio` and cancel the provider. Playback paces on a
  fixed 20 ms schedule, so per-frame work no longer accumulates as drift and
  a stalled source re-anchors instead of bursting its backlog.
- `Orchestrator::resource_snapshot` returns a bounded, identifier-free
  census (#289): live versus retained-terminal sessions and conversations,
  retained and retired connection IDs, cleanup quarantines, periodic and
  playback workers, and per-adapter counts from the new default
  `ConnectionAdapter::resource_snapshot` hook, polled concurrently under one
  deadline. Adapters report `Reported`, `Unsupported`, `TimedOut` or
  `Failed`, and unmeasured fields stay `None` rather than zero. The SIP and
  WebRTC adapters report their route, media/port and task registries.
- rvoip-vapi socket write failures carry structured, payload-free
  diagnostics (#263): connection ID, media or control classification,
  sanitised socket error class, preceding timeout count and, for sustained
  stalls, elapsed time, frame sizes, message and byte counts and writer
  queue depths. Public failure reasons, deadlines and call lifecycle are
  unchanged.

### UCTP, WebSocket, QUIC and JavaScript

- Experimental authenticated UCTP application profiles (#262). A host
  installs one `ApplicationHandler` before ingress; an envelope's
  `payload.profile` selects it, and the auth challenge advertises the
  installed profile. Version, signature, authentication, authorisation and
  required-scope checks stay in the coordinator; the handler receives the
  whole envelope, the authenticated principal, a bounded output channel and
  a peer-close cancellation token. Duplicate envelope IDs go to `replay`
  (default: reject) instead of running `handle` again. Without a handler,
  envelopes carrying a string `payload.profile` keep the legacy dispatch.
  Each handler call is bounded by
  `UctpCoordinatorCaps::application_handler_timeout` (default
  `APPLICATION_HANDLER_TIMEOUT`, 5 s); a handler that never completes yields
  `error 504 transient/application-handler-timeout`. The host still owns
  schema validation, recipient authorisation and durable idempotency.
- WebSocket wires the handler in through `UctpWsConfig::with_application_handler`
  and exposes owner-scoped inbound Conversation/Session/medium hints for
  host admission (not an authorisation grant). QUIC gains
  `UctpQuicConfig::with_application_handler` with the same semantics (#292).
- `rvoip-websocket` has a runnable `application_profile` example host and
  Rust client with a Python loopback runner and a dedicated CI job (#272).
- `UctpWsAdapter` owns its inbound listener (#293): `begin_drain()` stops
  admission and releases the port while established peers continue,
  `is_draining()` reports it, and `shutdown(budget).await` cancels
  admission, incomplete TLS/WebSocket upgrades and active peers and returns
  `true` only once cleanup completes (a timed-out call returns `false`;
  cleanup continues and a later call can wait again). Dropping the final
  adapter requests cancellation. Outbound `originate` clients are outside
  this lifecycle.
- `sdk/uctp-js` is an experimental, private ESM source package with
  TypeScript declarations for browser and Node 22+ UCTP WebSocket clients
  (#271): UCTP v1 bearer negotiation, optional pre-credential
  application-profile discovery, correlated requests and events, bounded
  pending and frame limits, explicit reconnect and diagnostic redaction.
  It never repeats an effect automatically, has no runtime dependencies,
  is not published to npm, and has its own pinned Node/TypeScript CI job.

### Release process, CI and dependencies

- Every release must now have a `CHANGELOG.md` entry (#296). **Prepare
  release PR** refuses to run while `## Unreleased` is empty and moves its
  entries under the new `## X.Y.Z — YYYY-MM-DD` heading. Verification and
  publication reject a release without a non-empty section for its version.
- The release metadata check now scans every live Markdown, TOML and Rust
  file, not only Cargo manifests, for rvoip dependency snippets whose
  version does not match the workspace, including partial requirements
  such as `"0.3"`, renamed `package = "rvoip-…"` entries and snippets inside
  doc comments. Archived plans and versioned migration guides are frozen as
  history. The `rvoip-sip-dialog` and `rvoip-sip-registrar` READMEs, whose
  snippets had stayed at 0.3.10, are now updated by Prepare. Prepare also
  re-runs the check after rewriting versions. The rvoip-vcon README leaves
  the list: it has no dependency snippet, and its vCon wire-format version
  (`vcon: "0.4.0"`) would otherwise be rewritten by a later release.
- The rvoip-sip public API baseline (`public-api/rvoip-sip.txt`) is
  regenerated for this release and `check_public_api.sh` compares against
  `v0.3.12`, the latest published tag, instead of `v0.3.7`.
- `hickory-resolver` 0.26.1 → 0.26.2 in the workspace and examples
  lockfiles (#294, #295). GitHub Actions bumped (#178): `actions/checkout`
  7.0.1, `upload-artifact` 7.0.1, `download-artifact` 8.0.1, `setup-node`
  7.0.0, `taiki-e/install-action` 2.87.22, and updated
  `cargo-deny-action` and `attest-build-provenance` pins. The examples
  lockfile records rvoip-sip's `url` dependency (#301) and is refreshed for
  the integrated dependency graph.

### Known issues

- A TLS or TCP connection that closes after an INVITE was written does not
  fail the pending INVITE transaction at once; the call fails when Timer B
  fires (32 s by default). Tracked in #311.
- `Config::rtcp_non_mux` is ignored with DTLS-SRTP keying, which would need
  a second DTLS handshake on the RTCP port (RFC 5764 §4.1); such calls get
  no RTCP when the peer declines mux. A re-INVITE that drops mux mid-call
  also leaves that call without RTCP.
- RTCP does not implement RFC 3550 §6.3.3 timer reconsideration, a BYE does
  not decrement the member count, and dynamic-payload codecs use an
  80 kbit/s bandwidth default for the report interval.
- The deprecation and removal schedule for the duplicate G.711 utility
  symbols, and live receiver validation, remain open in #257.
- The grouped dependency update in #297 was deferred to a later release.

## 0.3.12

### 0.3.12 release recovery

- The protected 0.3.11 publication stopped after 25 of 46 crates reached
  crates.io. No `v0.3.11` tag or GitHub release was created.
- `rvoip-core` now keeps its forward `rvoip-harness` test dependency path-only,
  so Cargo can package core before harness exists on crates.io. Release
  planning detects cycles involving versioned test dependencies before the
  first upload.

### Release workers move to AWS

- The `remote-release`, `remote-preflight`, and `remote-diagnostic` profiles
  now run their ephemeral workers on EC2 (`m5.large` / `m5.xlarge` /
  `m5.4xlarge`, gp3 root volumes) in a dedicated release VPC instead of
  Google Compute Engine. Resource classes are renamed `gcp-*` to `ec2-*`,
  the planner emits `aws_matrix` / `aws_shard_count`, and evidence, logs,
  and the performance prebuild cache live in S3 (`s3://`) rather than GCS.
- `scripts/release/aws_fanout.py` replaces `gcp_fanout.py`. It keeps the
  `prepare`, `verify`, and `early-failure-decision` contracts (schemas
  `rvoip-ec2-release-fanout-v1` / `rvoip-ec2-release-shard-v1`, treating
  `stopping`, `stopped`, `shutting-down`, and `terminated` as finished) and
  adds `user-data`, which renders the gzip-compressed EC2 user-data that
  writes `/etc/rvoip-release.env`, installs the reviewed startup and
  shutdown scripts, and registers the `rvoip-release-shutdown.service`
  checkpoint.
- The controller authenticates with GitHub OIDC role assumption; no cloud
  key is stored in GitHub. The GCP qualification pilot workflow and its
  startup script are removed.
- The release environment identifier becomes
  `rvoip-release-v6-rust-1.91-nextest-0.9.140-prebuilt-perf-v2-lld-ec2-m5-perf16-soaklong16-interop16`,
  so every environment-sensitive gate runs fresh on the first AWS
  qualification.
- The long-soak worker class, which runs the canonical 2,000-CPS gate, is
  sized at 16 vCPUs (`m5.4xlarge`) and must stay at 16 or more. On 8 vCPUs
  the sweep sits at its CPU knee: about 3 ms of CPU per call needs roughly
  5.65 cores at 2,000 CPS, and p99 setup latency swung 17 to 39 ms run to
  run on identical code. Transparent huge pages were ruled out with zero
  compaction stalls.
- Each long gate now owns a long-soak worker: three instead of two. The two
  hour-long soaks previously ran back to back on one worker for about
  2 h 20 min, which left the three-hour controller job about ten minutes of
  slack. Qualification now finishes about an hour sooner, at a peak of 132
  vCPUs.
- The Jambonz OSS interoperability pins move to the 0.9.11 release line:
  `sbc-inbound` `d0d8ba93b2f3f9d09e3877be6a434744305cac4d` and `sbc-outbound`
  `7099671e69342dac60e2ab3001c56b18820ee302`, with source tarball digests
  re-verified. The release check requires the pinned components to be the
  current upstream heads, and upstream had moved on from 0.9.9.
- The short-performance worker class moves to 16 vCPUs (`m5.4xlarge`). Its
  call-setup sweeps drive 2,000 CPS, the same load that put the long soak on
  its CPU knee: on 8 vCPUs the PBX media-server profile's 2,000-CPS point
  passed at 15.8 ms p99 in one run and fell to a 47.5% answer rate in the
  next, on identical code. Its gates use absolute thresholds, so no baseline
  was re-recorded. Peak fleet demand is 192 vCPUs.
- The shutdown checkpoint unit is ordered after `network-online.target`, as
  its script requires. Without the ordering, the network could stop while a
  cut-off worker was still uploading, and interop and the long soaks left no
  `PARTIAL` result when the early-failure cutoff stopped them.
- The Jambonz lab's MySQL fixture makes its seed files world-readable. EC2
  workers check out the candidate under `umask 077`, `COPY` kept the rvoip
  seed at 0600, and the MySQL entrypoint, which reads seeds as the `mysql`
  user, exited before the lab could start. When `compose up` fails, the lab
  now prints every container's logs so the receipt names the cause.
- The interoperability worker moves to 16 vCPUs (`m5.4xlarge`) and, with the
  proxy-interop workers, launches alongside the performance prebuild instead
  of after it. Interop reads no performance bundle; it is the fleet's longest
  serial chain, and three of its gates compile on the worker. On 4 vCPUs the
  SIPp listener's cold full-LTO release build overran its timeout and the
  libSRTP build took 28 minutes. Cold release builds on EC2 now get a
  45-minute timeout, and four interop estimates carry measured durations. Historical GCP qualification evidence under
  `crates/sip/rvoip-sip/docs/` is unchanged. See
  `docs/AWS_RELEASE_WORKERS.md`.

### Demo tunnel configuration

- Added a Cloudflare Tunnel example for fronting a localhost demo application's
  HTTP and UCTP WebSocket listeners. SIP/UDP is not in the ingress. (Since
  removed from the repository.)

### UCTP conversation dispatch

- The UCTP coordinator dispatches `conversation.create`, `conversation.list`,
  and `conversation.close` to the substrate adapter (oneshot + Orchestrator)
  instead of dropping them. WebSocket, QUIC, and WebTransport adapters fulfill
  those envelopes when configured with an Orchestrator. `conversation.close`
  is a new C→S type; `conversation.opened` / `conversation.closed` remain the
  server replies. `session.invite` with an Open `cid` can attach to that
  Conversation via `start_session`.

### Vapi AI Participant (breaking)

- `VapiAdapter::attach_agent` no longer copies the caller's `participant_id`
  onto the Vapi Connection. It joins a distinct `Ai`/`Agent` Participant and
  originates under that id. `attach_agent_for_participant` accepts an existing
  AI Participant (rejected if that id is already `Human`).
- `VapiAgentCall::ai_participant_id()` returns the AI Participant.

### Orchestrator Participant role verbs

- `Orchestrator::set_participant_role`, `take_over`, and `hand_off` change
  voip-3 roles without moving Connections. `take_over` / `hand_off` leave at
  most one `Agent` in the Session; extra agents become `Observer`.
- `Event::ParticipantRoleChanged` (and `rvoip_core.participant_role_changed`
  on the cross-crate bus) fires when the role actually changes.

### SIP ingress budget and admission observer

- `SipListenerAuthPolicy::with_source_rate_limit` drops requests from any
  source address over its token budget before any other admission check,
  trusted trunks included, and answers nothing: a flood is not told it is
  heard. `SipRequestAuthorization::Dropped` carries that outcome through the
  transaction layer without a response.
- `SipListenerAuthPolicy::with_ingress_observer` reports every admission
  decision (`SipIngressEvent`: source, method, admitted/rejected/dropped) to
  a caller-supplied `SipIngressObserver`, so an edge can count what it
  refuses instead of reading it back out of logs.
- `rvoip::app::SipConfig::source_rate_limit` and `ingress_observer` expose
  both through the facade; they take effect with the trusted-trunk policy.

### SIP NAT traversal on the live RTP socket

- `TransportStunClient` in `rvoip-rtp-core` sends Binding requests through a
  running `RtpTransport` and reads the response from the transport event
  stream. `rvoip-sip` now discovers the public mapping after allocating each
  call's RTP transport and waits for that exact mapping before rendering offer
  or answer SDP, so the advertised port is the port media actually uses. A
  static `media_public_addr` remains authoritative; resolution, timeout, and
  response failures still fall back to the local media address. With STUN
  configured, initial SDP generation can wait up to 1.5 seconds.

### SIP DTLS-SRTP interoperability

- `UDP/TLS/RTP/SAVPF` is accepted as a DTLS-SRTP audio profile alongside
  `SAVP`, so media servers that answer with the WebRTC feedback profile no
  longer fail before the DTLS handshake.
- `Config` gains `DtlsSetupRole` (`actpass` by default, `active` or `passive`
  for endpoint and NAT interop), and `srtp_offered_suites` now drives the DTLS
  `use_srtp` profile list in the configured order. AES-256 SDES suites are
  rejected when DTLS-SRTP is selected because the DTLS stack supports only the
  AES-128 SHA1-80 and SHA1-32 profiles.

### WebTransport origin allowlist

- `UctpWtConfig` accepts an opt-in exact `Origin` allowlist. Missing,
  duplicate, and unlisted browser origins are rejected before the WebTransport
  CONNECT is accepted; non-browser behaviour is unchanged when no policy is
  configured.

### WebSocket media bridge browser candidates

- The WebSocket media bridge answerer binds `0.0.0.0` and passes mDNS `.local`
  candidates through instead of using the loopback WebRTC profile, so Chrome's
  anonymised IPv4 host candidates pair and ICE completes.

### First-frame media latency restored on the receive side

- The bounded-audio-delivery work added a paced decoded-playout queue with
  two delays in front of the first decoded frame of every stream: a 45 ms
  startup reorder hold applied unconditionally, and delivery to the
  application only on a 5 ms playout tick. Together they added up to
  50 ms before an application saw the first frame, where it previously saw
  it within the packet's own arrival. An application that answers a call
  the moment the first early-media frame is delivered, as vapi-central's
  node does, lost that race to its own 200 OK every time.
- A decoded frame that is already due now leaves at packet arrival instead
  of waiting for the tick; later frames still pace on the tick.
- The startup reorder hold now applies only once a sequence gap is
  observed among the pending packets. An unbroken first run carries no
  evidence of reordering and is released at once; from the first observed
  gap onward the 45 ms hold protects ordering exactly as before. The one
  behaviour given up: if the first two packets of a stream arrive
  backwards, the earlier one is now treated as late rather than reordered.
  Tests: `startup_releases_a_contiguous_first_packet_without_holding_it`,
  `startup_holds_only_once_a_gap_is_observed`.

### AMR-WB coverage ported from Thelve

- Thelve's vendored fixes for AMR-WB, an `AmrWb` arm on the SIP media
  stream and bridge admission by negotiated payload type rather than the
  codec-name table, were already present here through the SIP-core codec
  wiring. Their acceptance tests are now carried too: the cross-connection
  bridge admits an AMR-WB leg that reports its negotiated payload type and
  still refuses one that does not, and the SIP stream's descriptor and
  codec follow the SDP clock and fmtp in both RFC 4867 framings while a
  non-16 kHz-mono shape is refused before a codec is built.
- vapi-ref-harness carried a state-table override adding the UAS
  `Answering + DialogCANCEL -> Cancelled` transition for a matched CANCEL
  that wins final-response authorship while accept is entering `Answering`.
  The shipped table already contains that transition byte for byte; a
  state-table test now pins it alongside the `Ringing` and `EarlyMedia`
  cases so it cannot regress silently.

### Receive-side playout overflow no longer silences a dialog

- The paced decoded-playout queue added with bounded audio delivery holds
  at most 64 frames. When a burst overflowed it, the RTP event handler for
  that dialog terminated, so no audio was ever decoded again for the rest
  of the call. A bridge releasing media it buffered until commit produces
  exactly such a burst, which is why a caller receiving forwarded early
  media saw the final answer before any decoded audio. Overflow now drops
  the newest frame and keeps the receive loop alive, the same way a full
  application callback channel is handled; the first drop is logged and
  the rest are counted. Regression test:
  `decoded_playout_overflow_drops_frames_but_keeps_the_receive_loop_alive`.

### Two-phase bridge peer handoff

- `Orchestrator::prepare_transport_fenced_peer_handoff` and
  `prepare_peer_handoff` stage a replacement bridge and return a
  `PreparedPeerHandoff` that owns the staged routes and destination
  reservation. `commit_peer_handoff_with_timeout_and_receipt`,
  `commit_peer_handoff_with_timeout`, `commit_peer_handoff_with_receipt`,
  and `commit_peer_handoff` perform the bounded quiescence and ownership
  commit and return a `PeerHandoffReceipt` (previous and replacement
  bridge ids, retained, source, target, `committed_at`). Dropping or
  awaiting `abandon()` on a prepared handoff rolls back without touching
  the original bridge. The strict variant refuses a bridge without a
  transport delivery fence with `NotImplemented`. Applications that must
  do durable work and re-check authority between preparation and commit
  can now do so; `replace_bridge_destination` and its transport-fenced
  wrapper are unchanged and are implemented as prepare followed by
  commit, so there is one commit path.
- `Event::PeerHandoffCommitted` is now emitted. It was defined in 0.3.10
  but never published. It fires exactly once from the shared commit
  path, after the ownership switch and before the compatibility
  `ConnectionsUnbridged` and `ConnectionsBridged` events, and never on
  a failed or abandoned handoff. `VapiAgentCall::wait_shared` now
  resolves to `HandedOff` when the AI leg is retired by a handoff.
- Ported the downstream acceptance tests for the handoff, the Vapi
  existing-call attachment (credential isolation on a shared
  credential-free adapter, no provider-call creation, no fallback to
  creation on socket failure), and the QUIC transport fence (stale
  generation rejected at dequeue; three-client A–B to A–C cutover where B
  receives no post-handoff frame).

### Bridge cutover fence and glare classification

- The media-graph forwarding gate's cutover mutex was only ever taken by
  `set_enabled`; the sink worker checked the flag and then called `send()`,
  which reserves and commits in one step, so a frame parked waiting for
  target capacity could be published after quiesce. The unticketed legacy
  sink now reserves first, races that reservation against the quiesce
  signal, and re-reads the flag under the cutover mutex before committing.
  A worker either publishes strictly before the cutover or abandons its
  frame. Routes that buffer while disabled keep their send; ticketed peer
  routes already fenced on generation and are unchanged.
- A bridge-destination replacement that loses a race to a concurrent
  contender now reports `BridgeNotFound` at every detection point (retired
  peer ticket, quiescence observing a changed peer, or a commit whose
  generation moved), matching the registry lookup and the reservation
  step. Callers get one classifiable retry signal instead of three. A
  quiescence timeout and a data route that ended mid-replacement remain
  `InvalidState`; a bridge that was never transport fenced remains
  `NotImplemented`.
- `SessionState::inbound_audio_codecs` moved from the hot struct to the
  copy-on-write cold block. It is read once per offer/answer, and keeping
  it hot had regressed the SIP hot-layout tripwire.

### Added

- Added Jambonz OSS 0.9.9 as a mandatory external SIP interoperability peer,
  using the shared Endpoint, StreamPeer, and CallbackPeer PBX runner against
  the real SBC/B2BUA, registrar, Drachtio, Redis, MySQL, and RTPengine topology.
- Added `CallbackPeerBuilder::on_refer_accepted` for successful local
  acceptance of an inbound REFER, distinct from the existing callback for a
  remote peer accepting an application-originated transfer.

### Fixed

- Serialized RFC 3515 implicit-subscription NOTIFY requests for an exact REFER
  lifecycle so `100 Trying`, progress, and terminal status cannot race or
  overtake one another.
- Preserved an optional RFC 3892 `Referred-By` header unchanged into the
  referenced INVITE while retaining `Refer-To` as the only required transfer
  target header.
- Hardened sensitive diagnostics, certificate and path handling, CI cache use,
  release feature-bundle checks, and CodeQL publication policy.
- Pinned the canonical performance client's app-session dispatcher shape so
  exact-candidate results cannot change with the release worker's detected CPU
  count.
- Reconciled current performance results from authoritative per-worker output
  instead of nested provenance copies, staged the required high-density burst
  evidence into the generated evaluation, and made the one-hour 500-call split
  soak an explicit machine-validated release result. A missing authoritative
  result tree now fails through the structured gate path rather than an
  uncaught filesystem exception.
- Preserved intentional prior-release and qualification references when
  preparing candidate-aware documentation, while still advancing live crate
  dependency examples and the current workspace runtime marker.

### Interoperability and release evidence

- The Jambonz UDP/plain-RTP profile covers authenticated registration,
  PCMU/PCMA bidirectional calls, provisional/final signaling, hold/resume,
  RFC 4733 DTMF, CANCEL/487, rejection, blind transfer with ordered NOTIFY,
  replacement INVITE, either-side BYE, and cleanup across all three public SIP
  APIs.
- Jambonz-specific exclusions are G.729, AMR, TLS/SRTP, the
  RVoIP-as-B2BUA scenario, WebRTC, PSTN, application verbs, recording, HA, and
  load. These exclusions do not reduce the separately qualified RVoIP codec or
  transport features.
- Publication now requires synchronized release notes, changelog,
  interoperability, compatibility, and RFC documentation with the protected
  exact-candidate qualification receipt.
- Publication requires a fresh exact-candidate performance evaluation with
  three clean canonical 2,000-CPS passes, the complete performance/resiliency
  matrix, high-density media and one-hour soak evidence, regression comparison,
  and a machine-readable artifact index; July measurements are baseline history
  rather than 0.3.10 qualification evidence.

## 0.3.9 — 2026-09-05

This coordinated 45-crate release makes the carrier media and remote-endpoint
paths reachable through the public facade, adds deployment-oriented feature
bundles, and hardens security, codec negotiation, browser interoperability,
and protected release evidence. It incorporates the previously unpublished
`0.3.8-thelve.1` candidate described below into the stable release.

### Production remote SIP endpoint profile

- The built-in registrar can now require authenticated RFC 5626 outbound
  registrations on exact TLS/WSS flows. It processes `ob`, `+sip.instance`,
  and `reg-id`, rejects incomplete remote endpoints with `439`, and retains
  opaque process-local flow capabilities rather than dialing private Contact
  addresses.
- Registered-AOR origination carries an ordered set of verified exact routes
  through the facade, SIP adapter, dialog manager, authentication retries, and
  transport failover. A failed primary stream can advance to a secondary flow
  without losing flow identity.
- Exact connection close, expiry, unregister, replacement, and restart make a
  route unavailable. Replacement uses prepare/response/commit ordering, so a
  zero-wire response or a staged-flow close cannot discard or falsely promote
  the previous live route.
- `SipConfig::remote_endpoint_profile()` fails startup unless TLS, mandatory
  SRTP, registrar identity, and a reachable media address are configured. The
  process-local AOR-affinity and real-NAT qualification boundaries are
  documented in `docs/sip/REMOTE_ENDPOINT_PROFILE.md`.

### DTLS-SRTP on the SIP media path

- `rvoip-sip` can negotiate `UDP/TLS/RTP/SAVP` with SHA-256 certificate
  fingerprints and RFC 8842 setup roles when its `dtls-srtp` feature is
  enabled. `Config::srtp_keying = SrtpKeyingMode::DtlsSrtp` selects the new
  path; SDES remains the compatible default.
- DTLS 1.2 shares the call's RTP socket through RFC 7983 demultiplexing. The
  media transport is latched secure-only before the asynchronous handshake,
  the certificate fingerprint from DTLS must match authenticated SDP before
  contexts are installed, and stale call generations cannot receive keys.
- Release gates now prove a real two-endpoint SIP call, independent
  `webrtc-srtp` RTP/SRTCP interoperability, shared-socket handshake behavior,
  strict DTLS-enabled Clippy, and facade feature forwarding. The carrier and
  full facade bundles include DTLS-SRTP; the minimal SIP endpoint does not.
- This is a supported dedicated handshake path. The older compatibility
  constructors under `rvoip-rtp-core::api::{client,server,common}` remain
  fail-closed and are not silently redirected to it.
- RTP session, client, and server teardown now send BYE behind a Receiver
  Report as RFC 3550 compound RTCP. RVoIP no longer emits unnegotiated
  reduced-size BYE packets that its peer correctly rejects during teardown.

### Deployment-oriented facade feature bundles

- The `rvoip` facade now offers six additive `bundle-*` starting points for a
  SIP endpoint, carrier SIP, browser gateway, AI conversation gateway, the
  complete pure-Rust facade, and the complete facade with native codecs.
  Existing leaf features and the default `sip` selection remain unchanged.
- The bundle catalog is declared with the facade manifest, rendered into
  `docs/FEATURE_BUNDLES.md`, checked for documentation drift, tested once per
  bundle with default features disabled, and inspected at the resolved
  dependency-graph level.
- Codec features now propagate through both the SIP adapter and the shared
  media graph. G.711 is baseline; G.729 and both AMR variants are in the
  carrier and pure-Rust full bundles; native Opus is explicit in the browser,
  AI, and native-full bundles. A pure-Rust build can no longer acquire Opus
  accidentally through `rvoip-core` feature unification.
- Direct `rvoip-core` consumers that previously relied on its default features
  for Opus transcoding must enable the crate's `opus` feature (or
  `all-codecs`) explicitly. The `full` feature continues to select every
  mainline codec, including Opus.

### Codec feature-matrix hardening

- AMR-NB and AMR-WB capability registration now compiles only when the
  corresponding codec is enabled, keeping codec-free builds warning-clean
  without weakening AMR support.
- Capability inventory tests now cover AMR-only builds explicitly, and the
  release gate exercises codec-free, AMR, and `all-codecs` configurations so
  AMR, Opus, PCMU, and PCMA remain first-class negotiated codecs.

### Committed per-session SIP codec renegotiation

- `SipAdapter::renegotiate_media` now renders a one-shot codec offer for the
  exact call generation, waits for the peer's final re-INVITE result, and
  returns the codec and payload type actually committed from the SDP answer.
  It no longer changes the media graph optimistically after request dispatch.
- Rejected, timed-out, replaced, or unobservable re-INVITEs fail closed and
  retain the stable negotiated media generation. A rejected transaction can
  be retried without changing adapter-global codec policy or another call's
  offer.
- A live `SipMediaStream` keeps its identity and channels while a committed
  codec generation rebuilds both media pumps. Managed cross-transport graphs
  now receive complete codec descriptors, preserving dynamic payload types and
  fmtp during UCTP/SIP and WebRTC/SIP hot swaps.

### Awaitable media readiness

- `ConnectionAdapter::wait_for_stream` now provides a transport-neutral,
  cancellation- and deadline-aware alternative to application polling loops.
  Existing adapters inherit a bounded compatibility implementation and may
  override it with a native registration watch without changing callers.
- `Orchestrator::wait_for_stream` captures and revalidates the exact connection
  lifecycle generation. Missing connections, terminal teardown, replacement,
  adapter loss, cancellation, deadline expiry, and adapter query failure are
  distinct outcomes.
- `StreamSelector` filters by media kind, optional codec and direction, plus
  explicit registered, source-ready, or bidirectional readiness. SIP, WebRTC,
  QUIC, and WebTransport production-path tests now consume this public surface.

### Lossless RTP observation on UCTP transports

- `observe_rtp_datagram` and `ObservedRtpDatagram` expose validated RTP
  sequence, timestamp, SSRC, marker, CSRCs, parsed extensions, padding size,
  and padding-free codec payload without taking ownership of adapter internals.
- `UctpQuicAdapter::new_with_rtp_ingress_observer` and
  `UctpWtAdapter::new_with_rtp_ingress_observer` publish those packets with
  their authenticated core route before conversion to `MediaFrame`. Delivery
  is bounded and best-effort, so an unavailable observer never stalls audio.
- The existing constructors and payload-only media consumers are unchanged.
  Normal outbound `MediaFrame` forwarding deliberately starts a new RTP hop:
  marker is false, CSRC/extensions are empty, and padding is omitted. Exact
  reserialization is available only through `pack_observed_rtp_datagram`.

### ICE (RFC 8445) on the SIP path

- New crate **`rvoip-ice-core`**: a sans-io ICE agent and RFC 8489 STUN
  codec. The agent is handed packets and the clock and polled for
  transmissions, events, and deadlines — no sockets, no runtime — so role
  conflicts, nomination races, loss, restarts, and wrong-password handling
  are scripted deterministic tests (19 of them, over a virtual wire with a
  port-restricted NAT). The codec is verified against the RFC 5769 vectors,
  which are self-validating: FINGERPRINT covers every byte before it and the
  HMAC everything before that.
- `SipConfig::ice(SipIcePolicy::{Disabled, Lite, Full})` on the app builder,
  `Config::ice` on the coordinator. **Disabled is the default and is
  today's behavior byte for byte** — SDP without ICE attributes negotiates
  exactly as before, and a peer that declines ICE retires the runtime and
  proceeds on the SDP path.
- Offers and answers carry `a=ice-ufrag`/`a=ice-pwd`/`a=candidate` (and
  `a=ice-lite` for lite) when enabled; the peer's material is extracted
  from parsed SDP; RFC 8839 `ice-mismatch` (a middlebox rewrote c=/m=
  after the peer built its SDP) is detected and stands ICE down for that
  call rather than fighting the box that owns the path.
- One pump task per media session shuttles STUN between the agent and the
  RTP socket: the transport now forwards demuxed STUN datagrams as
  `RtpEvent::StunPacket` (both plain and SRTP receive paths — ICE sits
  below SRTP, so checks on a secured socket are forwarded, not rejected),
  and `RtpTransport::send_stun_bytes` is the one legitimate plaintext send
  on a secured transport, gated on the payload actually classifying as
  STUN. Nomination retargets media through the same `establish_media_flow`
  the SDP path uses.
- A full peer beside a lite one is controlling regardless of who offered
  (RFC 8445 §6.1.1); lite refuses to build without a reachable address.
- Scope honesty: single component (requires rtcp-mux semantics; component
  ids stay in the model so two-component is an extension), no TURN yet, no
  trickle over SIP, and the post-nomination re-INVITE (RFC 8839 §4.4) is a
  recorded follow-up — the media path itself is already correct from the
  retarget.

### Media quality reaches the application

- **`OperationalEventKind::Quality`** puts per-connection quality on the
  authoritative stream. An application that took the operational receiver has
  stopped reading the observational broadcast, so quality it never sees is
  quality it cannot act on — and a call degrading is worth reacting to while
  it is still up. Scaled to integers (hundredths) because the enum is `Eq`
  and floats are not; a negative or non-finite reading clamps to zero rather
  than wrapping into an enormous unsigned value.
- **MOS survives the SIP boundary.** `Event::MediaQualityChanged` gained a
  `mos` field. media-core computed the estimate all along; the adapter was
  discarding it with a comment saying it would keep doing so "until the
  ApiEvent grows a `mos` field".
- **`MediaStream::has_quality_measurement`** (default `true`) lets a
  transport say it has no measurement. `QualitySnapshot::default()` is all
  zeros, which reads as *flawless* rather than *unknown*, and the type had no
  way to distinguish them. `spawn_media_quality_sampler` now skips
  unmeasured connections instead of averaging a perfect score into the
  report.
- **`SipMediaStream` retains its last quality report**, so `quality_snapshot`
  returns the RTCP-derived measurement the adapter routed to it rather than a
  default. Before this it always returned zeros, which made the sampler
  unusable on the SIP path: polling it published flawless quality for every
  call forever.
- `RvoipAppBuilder::media_quality_interval` starts the sampler. Off by
  default.

### STUN-discovered advertised address

- `SipConfig::discover_advertised_addr(stun_server)` learns the reachable
  address at startup instead of requiring it configured, for a listener
  behind NAT whose public address is not known ahead of time.
- **Not ICE, deliberately.** RFC 8445 negotiates candidate pairs with
  connectivity checks, and a carrier SIP trunk does not offer it — the far
  end expects one reachable media address. What ICE's server-reflexive step
  buys on this path is knowing that address, which is a STUN binding request.
  Browser legs, where ICE genuinely applies, are served by the WebRTC
  transport.
- Fails closed: a STUN server that cannot answer fails the build rather than
  starting a listener that advertises a guess. A call that connects and
  carries no audio is harder to diagnose than a service that refused to
  start. A static `advertised_addr` wins over discovery.

### Carrier-grade media on the SIP path

- **`PlayoutBuffer`** (`media-core::processing::audio::playout`) smooths and
  conceals a decoded audio stream: frames are reordered onto the media clock,
  a short backlog absorbs burst arrival, and a frame that never arrives is
  synthesized rather than left as a gap. Concealment is repeat-with-fade —
  the cheap technique, named as such — which removes the click that dominates
  the artifact budget; a long burst fades to silence rather than repeating
  the same 20 ms indefinitely. RTP timestamp wrap is handled, without which a
  single wrap discards every later frame.
- Playout is driven by a local media-clock deadline, not by packet arrival.
  Excess depth opens a bounded drain valve to reconverge latency, while a
  long-baseline RTP/arrival comparison tracks remote oscillator skew. The
  release matrix holds depth bounded for one simulated hour at both +50 ppm
  and -50 ppm and proves G.711 PLC fires on the missing frame's deadline.
- `Config::playout` on the SIP config, `SipConfig::playout` on the app
  builder. Generic/local configs retain the compatibility default; the
  carrier/SBC profile and app listeners admitting a trusted trunk enable the
  carrier-safe default automatically. Controlled LAN labs may opt out.
- Note for anyone surveying this area: `media-core`'s
  `rtp_processing::jitter::JitterBuffer` is a stub — `get_packet` is
  `pop_first` and `flush_old_packets` clears the whole buffer. It has no
  callers. The real packet-level buffer is `rtp-core`'s
  `AdaptiveJitterBuffer`.

### SRTP reachable from the app builder

- `SipConfig::media_security(SipMediaSecurity::{Disabled, Preferred,
  Required})`. `rvoip-sip::Config` already carried `offer_srtp` and
  `srtp_required`, but no builder surfaced them, so an application had no way
  to ask for encrypted media. `Required` refuses plaintext fallback;
  `Preferred` carries the call in the clear when the peer declines, which is
  the case an operator most needs to know about.

### Trusted private identity and carrier signaling

- A trusted trunk's `P-Asserted-Identity` now reaches the inbound context as
  the distinct, redacted `InboundAssertedIdentity` field, with
  `SipTrustedTrunk` provenance. It is intentionally not generic `X-*`
  metadata, so an application cannot accidentally treat an untrusted value as
  carrier-authenticated caller identity.
- Surfaced **only** when the peer was admitted by trusted-trunk policy. RFC
  3325 makes PAI meaningful only inside a trust domain; from an unverified
  peer it is a forgeable header that looks authoritative, which is worse than
  its absence.
- Trusted trunks can opt in to a bounded private-header allowlist. The first
  supported carrier field is `P-Charging-Vector`; the default remains empty,
  unlisted fields are stripped, and PAI/PPI cannot enter through the raw
  header path.
- `OutboundCallBuilder::with_ppi` adds typed `P-Preferred-Identity` alongside
  typed PAI. Both identities are preflight-validated, redacted from
  diagnostics, emitted on the first INVITE, and retained byte-for-byte across
  401/407 authentication retries.

### N-way conferencing

- `Orchestrator::conference_create/join/leave/end/members` plus a
  `conference` module holding the mixer. Bridging is pairwise and does not
  generalize: a conference has to *sum* audio, and every participant needs a
  different sum with their own voice removed, or they hear themselves
  returned a packet late.
- One task per conference mixes on a 20 ms tick. The sum is computed once in
  `i32` and each member receives it minus their own contribution, so the
  work is linear in members rather than quadratic, and the result saturates
  rather than wraps — a wrapped sum is an audible click.
- Members keep their own negotiated codec in both directions and are
  resampled into and out of the conference rate, so a G.711 carrier leg and
  an Opus browser leg mix together without either renegotiating. A member's
  tap is owned by the member, so leaving tears the route down.
- The internal mix bus is canonical mono. Stereo members are downmixed before
  resampling and expanded to their negotiated interleaved layout before
  encoding; RTP timestamps advance by sample frames rather than scalar
  samples. A real stereo-Opus regression protects the ordinary browser leg.
- A member whose transport has closed is removed from the mix rather than
  retried; one member's undecodable packet is skipped rather than silencing
  the conference.
- `conference_set_contribution` silences a member's voice while leaving them
  hearing the mix — a supervisor monitoring a call. Silencing at the mixer
  rather than at the member's transport keeps the rest of the conference
  unable to tell anyone is listening, which is what monitoring means.

### AMR in the codec factory

- `CodecFactory::create_negotiated_codec(payload_type, encoding_name,
  sample_rate, channels, fmtp)` constructs a codec from its negotiated SDP
  identity. `create_codec` keys off the payload type alone, which is enough
  only for statically assigned codecs; AMR is dynamically assigned and its
  mode set arrives in `fmtp`, neither of which a payload type can express.
  Non-AMR names delegate to `create_codec`, so existing callers are
  unaffected.

### Per-recording sink factories

- `RecordingSinkFactory` opens one `RecordingSink` per recording, and
  `Orchestrator::register_recording_sink_factory` registers one under the
  same namespace as a plain sink, taking precedence over it.
- Why: a registered `RecordingSink` is a single shared instance. Two
  concurrent recordings on one name wrote into the same sink, and the first
  `stop_recording` closed it — so their audio mixed and the artifact was
  attributed to whichever stopped first. That is invisible with one call in
  flight, which is the shape the deterministic harness exercises, and wrong
  for any deployment recording more than one call at a time.
- `start_recording` resolves a factory first and falls back to a registered
  sink, so existing single-sink registrations behave exactly as before. An
  unregistered name still fails closed before any tap or quota work.

### Authoritative application ingress (RVOIP-22)

- `RvoipAppBuilder::authoritative_ingress(AuthoritativeIngressConfig)`
  installs the inbound admission gate and the single-consumer operational
  event stream **before** any adapter is registered — the ordering core
  requires and the convenience `build` could not express, because it
  constructed its Orchestrator, registered adapters, and only then returned.
- `RvoipApp::take_authoritative_ingress` hands both receivers to the owning
  application exactly once; `ingress_health` reports mode, core's stream
  health, and whether the runtime still admits new work; `drain(budget)` is
  a bounded terminal join point that reports honestly whether it finished.
- In authoritative mode the app no longer admits inbound connections on the
  application's behalf: every inbound connection is presented as an
  `InboundAdmission` ticket and the normalized event follows acceptance.
- A lagged observational receiver is recorded as degraded ingress instead of
  a warning that keeps serving — `admits_new_work` goes false so a readiness
  probe can fail. Losing the operational receiver degrades the runtime and
  stops admission, which core already enforced and the app now surfaces.

### Vapi barge-in reaches the media graph

- User-speech-start now flushes adapter-local audio and the downstream
  orchestrator media-graph sink queues in the same barge-in operation. The
  discarded graph frames contribute to `VapiMediaHealth::barge_in_dropped`
  and `rvoip_vapi_barge_in_frames_dropped_total`.
- The mock-transport acceptance test backpressures a real bridged caller sink,
  proves audio is parked in the graph, then verifies the speech event drives
  queue depth to zero and accounts for every graph frame dropped.

### Checked RTP/media boundary

- `rvoip_core::rtp_boundary` converts validated RTP packets to payload-only
  `MediaFrame`s with explicit negotiated codec/PT mappings and bounded payload
  allocation. A packet-preserving handle retains marker, CSRCs, extensions,
  padding, SSRC, and sequence identity when no transformation occurred.
- `RtpPacketizer` owns deterministic SSRC, wrapping sequence, and wrapping
  timestamp state. Mismatched frame kind or payload type fails before state
  advances; `Bytes` payloads remain immutable and shared for fanout.
- The provider-neutral `checked_rtp_boundary` example and concrete SIP,
  WebRTC, and UCTP gateway examples all use the same shared API. A dedicated
  fuzz target covers malformed packet-to-frame conversion under fixed input
  and payload bounds.

### Signature freshness

- `Sig9421Verifier` bounds envelope timestamps from above as well as below.
  A far-future `ts` produced a negative age, passed the `age > ttl` test,
  and stayed valid for as long as the sender chose. `DEFAULT_SIG_CLOCK_SKEW`
  (30 s) is the tolerated drift; `with_ttl_and_skew` makes it explicit.

## 0.3.8 — 2026-08-14

This coordinated 44-crate patch release brings AMR-NB and AMR-WB into the
codec set end to end — negotiation, transport, transcoding, and release
evidence — adds record-routed proxy interop to the qualification matrix, and
repairs SIPS dialog and opus-bridge edge cases found on the way.

### AMR codecs

- Add AMR-NB and AMR-WB with IF1 and IF2 interface formats, VAD1/VAD2 and DTX
  reaching the wire, receive-side interleaving reassembly, max-red redundancy
  scheduling with dedup, and CMR damping — bit-exact against the fetched
  TS 26.073/26.101/26.201 material, with no 3GPP sources in the repository.
- Negotiate and obey the SDP mode-set, prove every mode in a live call, and
  attest each rate in the release evidence; long-run soaks cover both
  variants.
- Admit dynamic codecs into the media graph by their negotiated payload type
  (`CodecInfo` now carries it), re-frame packet times AMR cannot accept
  (10 ms joins and 30 ms splits), and label emitted frames so the UCTP pumps
  stop stamping Opus's number on everything else.
- Prove AMR crosses SRTP in process and a QUIC datagram in both directions.

### SIP, proxies, and interop

- Generate a secure fallback Contact for every RFC 3261 §12.1.1 trigger, so
  secure dialogs answer with `sips:` at the TLS-advertised address while
  explicit Contact and plain-SIP behavior are preserved (issue #176). This
  also repairs rvoip-to-rvoip SIPS setup: `Dialog::from_2xx_response` refuses
  a secure dialog whose Contact is not `sips:`, which the old plain fallback
  tripped.
- Learn the UAC route set from the dialog-forming 2xx's Record-Route
  (reversed per §12.1.2), so in-dialog requests stop bypassing
  record-routing proxies; the UAS side reads it from the request.
- Add Kamailio and OpenSIPS registrar-proxy labs with TLS and SRTP through
  rtpengine, opt-in AMR-NB transcoding (the AMR-WB transcode failure is
  attributed to rtpengine), and a per-rate sweep bound to the gate catalog.
- Expose the profiled egress registration's coordinator for
  observation-only event subscriptions; the composite adapter remains the
  sole signaling and lifecycle owner.
- `Config` gains `with_amr_dtx`, `with_amr_auto_cmr`, and
  `with_amr_mode_set` builders (private fields — `Config`'s constructible
  shape stays frozen). DTX and auto-CMR are local media policy; only the
  RFC 4867 `mode-set` is negotiated.
- `CodecInfo` carries the payload type a transport negotiated
  (`payload_type: Option<u8>`). Code constructing `CodecInfo` literals adds
  one field on upgrade; `None` preserves the name-table behavior.

### Media graph and bridges

- Keep opus↔opus bridges passthrough when the two legs numbered opus
  differently: the payload type is a per-leg SDP artifact, so the bypass
  compares name, rate, and channels, and passthrough restamps the sink's
  payload type on egress.
- Make a barge-in flush empty the re-framing accumulator as well as the sink
  queues, so no pre-interruption audio or dead-timeline timestamp survives
  into the first post-flush frame.
- Reach the opus and all-codecs feature sets from the rvoip facade.

### Qualification

`0.3.8` requires a fresh `remote-release` qualification bound to the updated
gate catalog, which adds the AMR per-rate sweep, the proxy-PBX media family,
and the AMR fuzz targets. Because the aggregate is bound to the catalog hash,
no `0.3.7` evidence qualifies this release.

## 0.3.7 — 2026-08-06

This coordinated 44-crate patch release hardens voice-AI and WebRTC media under
backpressure, exposes inbound SIP auth/context on the app facade, and repairs
SIP/WebRTC edge cases that dropped audio, DTMF, or late tracks.

### Vapi and media reliability

- Bound inbound/outbound audio queues so bursts and uplink stalls no longer kill
  the session; keep the RTP clock advancing across underruns and re-converge
  jitter depth on renegotiation.
- Adaptive jitter target, working inbound catch-up, and a symmetric outbound
  drain valve; flush stale playout audio on barge-in.
- Move WebSocket writes off the media loop, isolate control from media
  backpressure, and attribute media logs and health telemetry per call
  (`VapiMediaHealth`, current depth vs high-water, catch-up blocked ticks).

### WebRTC, Connect, and SIP

- Preserve media and unbind under driver backpressure; tolerate WebRTC startup
  backpressure without evicting Connect media routes or sinks.
- Allow primary audio and DTMF when a peer never negotiates MID; attach late
  remote audio tracks; bound per-peer UDP allocation; preserve remote codec
  preference order.
- Route wildcard contacts via the observed source address.
- Surface listener auth and inbound context policy on `SipConfig`
  (`tenant`, `trusted_trunk`, `capture_headers`) so facade apps can do
  DID-based routing and trunk admission.

### Release and workspace

- Publish the exact qualified candidate, keep qualification checkout on `main`,
  and allow signed ancestor release publication when attestation requires it.
- Inherit remaining third-party and `rtc` dependency pins from the workspace so
  version bumps stay single-source.

### Qualification

`0.3.7` requires a fresh, source-bound strict full-beta PASS. Historical
`0.3.2` exception, `0.3.4` carry-forward, and prior `0.3.6` qualification
evidence do not qualify it.

## 0.3.6 — 2026-08-02

This coordinated 44-crate patch release moves full release qualification onto
ephemeral GCP workers, repairs remote gate false failures, and lands SIP/core
correctness fixes needed for reliable attestation.

### Release qualification

- Run complete release qualification on ephemeral GCP workers with parallel
  performance, soak, proxy-interop, and diagnostic profiles.
- Cache exact performance build bundles, stream large artifacts from disk, and
  reuse selective evidence only when digests match.
- Reject failed candidates before deferred gates finish; accelerate long soaks;
  harden burst RSS and FreeSWITCH/PBX readiness checks.
- Automate active release metadata updates in `README.md`,
  `BETA_RELEASE_CHECKLIST.md`, and `RELEASE_NOTES_NEXT.md`.

### SIP, core, and security dependencies

- Publish the established event only after ACK; consume non-2xx ACK at the write
  boundary; tolerate legal final-response retransmission in soak evidence.
- Preserve cross-crate event semantics and make filtered message pagination
  deterministic.
- Send browser DTMF on the negotiated audio source.
- Upgrade jsonwebtoken, OpenTelemetry, and SIP terminal UI dependencies; remove
  the legacy AWS rustls adapter.

### Qualification

`0.3.6` requires a fresh, source-bound strict full-beta PASS. Historical
`0.3.2` exception and `0.3.4` carry-forward evidence do not qualify it.

## 0.3.5 — 2026-07-30

This coordinated 44-crate patch release hardens security and media state,
completes transactional SIP renegotiation, exposes symmetric-RTP NAT policy on
the high-level APIs, and makes Tokio the sole WebRTC runtime.

### Security and media

- Fail closed for placeholder AES-GCM profiles and unsupported DTLS
  construction; incomplete profiles cannot be advertised or negotiated.
- Correct RTP padding and RFC 8285 extensions, RTCP LSR/compound parsing, and
  loss/jitter accounting across rollover, gaps, duplicates, and reordering.
- Separate inbound/outbound and per-SSRC SRTP/SRTCP state, authenticate before
  committing replay state, and cover the result with RFC vectors and pinned
  libSRTP interoperability.
- Generate directional SDES answer keys and accept safely unpadded AES-256 key
  material in compatible mode with secret-safe diagnostics (issue #46).
- Preserve the 0.3.x `Config`, `Event`, `SessionError`, state-table, and
  negotiated-media shapes while exposing new auth, SDES, and renegotiation
  details through bounded additive diagnostic/runtime APIs.

### SIP, codecs, and WebRTC

- Make hold/resume, re-INVITE, UPDATE, delayed offers, authentication retries,
  retransmissions, rollback, and media application transactional and
  exact-generation owned.
- Expose `SipNatConfig` and `SymmetricRtpPolicy` through `EndpointBuilder` and
  `StreamPeerBuilder` (issue #50).
- Use the real Opus backend, make codec names ASCII case-insensitive, and stop
  advertising unavailable Opus or G.722 implementations.
- Remove Smol/async-std runtime support from WebRTC and correct the confirmed
  Chromium audio/SSRC/simulcast SDP regression.
- Preserve bounded, sharded, keyed/no-scan SIP lifecycle paths and make the
  registrar and coordinated workspace pass strict release linting.

### Qualification

`0.3.5` requires a fresh, source-bound strict full-beta PASS. Historical
`0.3.2` exception and `0.3.4` carry-forward evidence do not qualify it.

## 0.3.4 — 2026-07-29

This coordinated 44-crate patch release adds exact inbound-admission terminal
notification, completes RFC 6026 INVITE Accepted lifecycles, and introduces a
bounded RFC 3261 transaction-stateful proxy profile updated by RFC 4320 and
RFC 6026.

### Added

- Exact-generation inbound admission termination notification for cancelled,
  remotely ended, and failed source legs without polling.
- Compact, sharded Timer M/L retention driven by the existing manager-owned
  deadline queues rather than per-transaction runners and sleeper tasks.
- Matched/unmatched proxy CANCEL handling, fork response contexts, multiple
  and late 2xx forwarding, ACK ownership, Timer C, response aggregation, and
  strict/loose routing coverage within the documented bounded profile.
- Fail-closed Kamailio/OpenSIPS interoperability and four-peer beta-report
  attestation tooling for future strict full-beta runs.
- `rvoip-release-carry-forward-attestation-v1` release verification.

### Fixed

- Atomic, generation-protected transaction timer firing removes a saturated
  command-channel race that could strand expired transactions.
- Accepted transactions shed active runners, transports, command queues, and
  active-only locks while preserving RFC retention and exact cleanup.
- INVITE retransmission, late response, Via/route, RFC 3263 failover, and
  stateful-proxy response behavior have focused regression coverage.

### Qualification

The owner approved `0.3.4` with a transparent carry-forward disposition. The
full `0.3.4` beta, four-peer interoperability matrix, and long soaks were not
rerun. Current evidence is the complete workspace release verification and one
clean revision-bound canonical 2,000-CPS/65,000-call real-media PASS. The
immutable `0.3.2` owner-approved exception remains historical background with
strict status `NON-RC` and is not relabeled as a current beta PASS.

## 0.3.3 — 2026-07-29

This unified patch release corrects the vCon wire model, Session-finalization
path, signatures, content hashes, stores, and documentation against
`draft-ietf-vcon-vcon-core` commit
`2342aba64bdb71d9e80ab6e274a3921e2b1c769e`.

### Fixed

- End-of-Session emission now converts snapshots into the canonical
  `rvoip-vcon` model, validates them, serializes with serde, and suppresses
  persistence/`VconReady` on conversion, validation, or serialization failure.
  Inline dialog, analysis, and attachment bodies are preserved as Base64Url.
- The container now uses vCon `0.4.0`, durations in seconds, required analysis
  vendor/encoding data, attachment placement and purpose fields, URL/hash
  dependencies, complete dialog/party fields, and mutually exclusive
  redacted/amended lineage.
- vCon signatures now use JWS General JSON Serialization with appendable
  signatures and certificate references. Compact JWT serialization is no
  longer emitted as a signed vCon.
- New store handles use the specified
  `sha512-<unpadded-base64url-digest>` content hash in memory and PostgreSQL.
  The typed `VconStore` contract exposes the stored content hash, and identical
  canonical documents hash identically across memory and PostgreSQL. Existing
  persisted legacy hashes are not rewritten.
- Federation documentation no longer assigns semantics to reserved core
  `group`; sibling-vCon grouping is deferred to a future named extension
  declared in `extensions[]`.
- Documentation now states the shipped security boundary: core emission is
  unsigned, JWS signing is explicit, JWE is absent, and lineage types do not
  perform redaction.

### Added

- Canonical draft example/schema conformance coverage and a dedicated vCon CI
  job, including live PostgreSQL store tests and affected integration
  boundaries.
- Hash- and commit-bound `--targeted-delta-attestation` release verification.
  It retains unified manifest, workspace compile, and package checks while
  honestly recording that broad beta/workspace test/doc suites were not
  rerun. The approved targeted matrix is rerun and live PostgreSQL evidence is
  machine-verified.

### Breaking vCon changes

- `sign_jws` now accepts a certificate reference and returns `SignedVcon`;
  `append_signature` adds another signer, and verification accepts the General
  JSON form. HMAC algorithms are rejected for this certificate-bound API.
- Dialog `duration_ms` becomes `duration` in seconds. The model adds the
  standard party, dialog, analysis, attachment, extension, and critical
  fields. The undeclared Party `role` field is removed; the core `type` field
  classifies parties (for example, `person`, `bot`, or `organization`), while
  role semantics require a declared extension.
- `redacted: Vec<RedactionRecord>` becomes one optional `Redacted` object and
  gains the mutually exclusive optional `Amended` object.
- Core vCon analysis vendors and attachment placement become required;
  attachment `note` becomes `purpose`; party `did_or_stir` splits into `did`
  and `stir`; and snapshot encoding is fallible. The core byte-store `put`
  contract now also receives `ConversationId` and exposes
  `list_for_conversation` so sibling vCons are linked in index metadata rather
  than through the reserved `group` parameter.

## 0.3.2 — 2026-07-29

This unified release advances the reusable Bridgefu 1.0 foundation across all
44 publishable workspace crates.

### Added

- Hash-bound release-exception reporting for the owner-approved 0.3.2
  candidate, with the strict 106/108 gate result and NON-RC qualification
  preserved rather than rewritten.
- Complete authenticated-principal propagation and ownership checks across
  SIP, WebRTC, UCTP, routes, and operational events.
- Transport-neutral `DataMessage`, arbitrary WebRTC DataChannels, SIP MESSAGE,
  typed initial SIP headers, DTMF, and correlated transfer outcomes.
- Single-consumer `MediaGraph` with directional routes, codec-group
  transcoding, bounded fanout, snapshots, drops/evictions, and metrics.
- Dormant prepare/bind/activate lifecycles for SIP, WebRTC, and Amazon Connect,
  including owned cancellation, terminal events, and bounded drain.
- SIP outbound activation receipts now linearize after the exact session is
  active. Established teardown waits for the peer's successful final BYE
  response while still reclaiming local state on timeout or rejection.
- UCTP 0.2 complete-RTP routing, authenticated raw QUIC/WebTransport sessions,
  virtual publishers, direct-listener limits, and exact cleanup.
- `rvoip-moq` draft-19/MSF-01/LOC-03 publisher, subscriber, origin, relay,
  authorization, compatibility, reconnect, health, and drain abstractions.
- Configurable symmetric RTP, advertised SIP/RTP addresses, RFC 3581 `rport`,
  WebRTC ICE server/NAT policy, and per-exchange WHIP/WHEP versus WS gathering.
- Developer-preview `rvoip-vapi` bidirectional WebSocket agent adapter, exposed
  by the facade's opt-in `vapi` feature and included in `full`.
- High-level `rvoip::app` voice-only admission for SIP or WebRTC customers,
  including transport-neutral accepted-call events, startup-safe event
  retention, explicit SIP/RTP advertisement, and example 14's shared Vapi
  agent server.

### Fixed

- SCIM provisioning now generates policy-safe bootstrap passwords without
  random failures from repeated/sequential characters or username overlap.

### Breaking protocol changes

- UCTP media datagrams now carry a complete RTP packet after the UCTP header.
- Wire-incompatible MOQT draft changes are semver-breaking at the
  `rvoip-moq` compatibility boundary.
- `rvoip_core_traits::connection::Transport` adds the `Vapi` variant; downstream
  exhaustive matches over this public enum must add a corresponding arm.
- `rvoip::app::AppEvent` adds the `InboundCallAccepted` variant; downstream
  exhaustive matches over this public enum must add a corresponding arm.

The private WebRTC/RTC TURN candidate and the dynamic moq-rs publisher-lease
candidate remain outside the consumed dependency graph until project-owner
review. No upstream submission is authorized by this changelog.
