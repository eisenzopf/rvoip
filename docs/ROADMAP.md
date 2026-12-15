# rvoip roadmap

This page lists the larger pieces of work planned for rvoip after 0.5.
Each item says what it is for, what already exists, what is left, what it
depends on, and roughly when it is expected.

## How the roadmap is tracked

- Roadmap items are tracked **here**, not as GitHub issues. Each item that
  started life as an issue links it as "(was #N)". Those issues are closed but
  stay readable, with their original discussion.
- Bugs and small, release-sized changes are still tracked as
  [issues](https://github.com/eisenzopf/rvoip/issues).
- Discussion and contributions are welcome. Open a new issue or a pull request
  and cite the item by its heading, for example "ROADMAP: UCTP reconnect".
- Targets are intentions, not promises:
  - **0.6 (breaking)**: planned for the next breaking release, because it changes
    a public type or trait.
  - **later**: wanted, additive, no release picked yet.
  - **needs design**: the contract must be agreed before code is written.

"Gap" checklists describe the state of `main` at the time of writing: 0.5.4,
or 0.5.5 for the items that note it.

## Contents

1. [AI runtime (Harness and Vapi)](#1-ai-runtime-harness-and-vapi)
2. [Session lifecycle and media continuity](#2-session-lifecycle-and-media-continuity)
3. [UCTP protocol and clients](#3-uctp-protocol-and-clients)
4. [Multi-party and media](#4-multi-party-and-media)
5. [Durable orchestration and app runtime](#5-durable-orchestration-and-app-runtime)
6. [Identity, auth and enterprise extensions](#6-identity-auth-and-enterprise-extensions)
7. [Tooling](#7-tooling)
8. [SIP endpoint for test and lab tools](#8-sip-endpoint-for-test-and-lab-tools)
9. [Future protocols and component trackers](#9-future-protocols-and-component-trackers)
10. [Summary table](#summary-table)

---

## 1. AI runtime (Harness and Vapi)

### Harness AI runtime (was #205)

**Goal:** a provider-neutral AI runtime, so a self-hosted agent (the Harness) can
do what a hosted Vapi agent does, with the same events and controls.

**Exists:** the `rvoip-harness` crate with `InProcessAiAdapter`, attach/detach,
hold/resume fences, and the Vapi adapter in `rvoip-vapi`.

**Gap:** the items below in this section.

**Depends on:** stateful dialog sessions, AI terminal lifecycle, AI participant
provenance, AI input events.

**Target:** 0.6 (breaking), as the umbrella for the items below.

### Stateful Harness dialog sessions with tool continuation (was #81)

**Goal:** each AI attachment keeps its own conversation state and context, and
can ask for a tool call, wait for the typed result, and continue the same turn.

**Exists:** `DialogManager` and `DialogAction` in
`rvoip-core-traits/src/harness.rs`, with a single stateless `turn()` call.

**Gap:**
- [ ] A per-attachment dialog session object that owns context and history.
- [ ] Typed tool request and tool result messages, with correlation ids.
- [ ] Turn continuation after a tool result, with timeouts and cancellation.
- [ ] Session start and end hooks, so providers can set up and release state.
- [ ] Migration notes for existing `DialogManager` implementations.

**Depends on:** nothing; the AI input events item builds on it.

**Target:** 0.6 (breaking). The trait shape changes.

### Provider-neutral AI terminal and failure lifecycle (was #82)

**Goal:** applications learn *why* an AI attachment ended (normal end, provider
failure, connection failure, timeout) in the same way for every provider, so
they can fall back to another provider or a human.

**Exists:** core emits `AiAttached` and `AiDetached`. The Vapi adapter reports
`AgentEnded` for a normal end and, since 0.5.8, a distinct
`VapiAgentOutcome::AgentFailed` with a fixed, redacted `VapiAgentFailure`
(connection failed, failed, timeout) when the provider connection fails or the
leg is ended with a failure or timeout (0.5.8).

**Gap:**
- [x] First slice: a distinct `VapiAgentOutcome::AgentFailed`.
- [ ] A provider-neutral terminal outcome on AI detach (ended, failed, timed out,
      cancelled), with a redacted reason.
- [ ] Harness and Vapi both report through it.
- [ ] Tests for each terminal path, including cleanup ordering.

**Depends on:** nothing.

**Decision (2026-12-12):** Add a separate additive `Event::AiTerminated { attachment_id, outcome }` with a `#[non_exhaustive]` outcome type in 0.5.x, instead of waiting to put the outcome on `AiDetached`. A `Cancelled` outcome for an application's own `end()` changes what callers receive today, so it waits for 0.6.

**Target:** 0.6 (breaking) for the shared outcome type; the Vapi slice can land
earlier if it is additive.

### AI attachment modes: observer, pause and queryable state (was #97)

**Goal:** a supervisor can quiet, pause or demote an AI agent to a silent
observer during a human handoff, without detaching it and losing its state.

**Exists (0.5.5):** Harness `mute` and `unmute` on an in-process AI Connection.
`Receive` silences the AI's output, `Send` stops caller audio reaching it, and
`Both` does both. Mute uses the hold/resume media fence, survives hold and
resume, and providers can read `is_output_muted` and `is_input_muted`.

**Gap:**
- [ ] Observer mode: whether ASR stays on, and gating of autonomous tool
      requests, composed with the handoff `RemainAsObserver` disposition.
- [ ] A paused mode that stops input and output but keeps the dialog session.
- [ ] `operation_id` idempotency and a queryable attachment state.
- [ ] Typed muted and unmuted AI events.
- [ ] Cancel in-flight TTS and observe its outcome before mute acknowledges;
      today muted output is discarded at the fence.
- [ ] Drain agent frames already queued before mute.

**Depends on:** stateful Harness dialog sessions; AI terminal and failure
lifecycle.

**Target:** 0.6 (breaking). The typed events and lifecycle states need
exhaustive enums to change.

### Graceful AI provider teardown on shutdown (was #104)

**Goal:** every AI provider stream is closed cleanly, within a bound, however
its attachment ends.

**Exists (0.5.5):** explicit detach and Connection end signal the attachment,
cancel TTS playback, and await `AsrStream::close` under a bounded timeout
(`Orchestrator::set_provider_teardown_timeout`, default 5 seconds), aborting
only on timeout. A failed or slow close emits `Event::AiTeardownFailed`.
Transcriptions close their ASR stream the same way. The route-failure and
conversation-close paths have dedicated tests, and ending a Session (including
`close_conversation(.., true)`) now tears down the AI attachments on its
Connections, which it previously left running (0.5.8).

**Gap:**
- [ ] Hook Orchestrator-wide graceful shutdown, once an Orchestrator shutdown
      entry point exists.
- [x] Dedicated tests for the route-failure and conversation-close paths, which
      already share the teardown code.
- [ ] Decide whether the AI terminal lifecycle supersedes `AiTeardownFailed`.

**Depends on:** AI terminal and failure lifecycle; an Orchestrator shutdown
entry point (see bounded Session shutdown).

**Target:** later.

### Exactly-once Vapi call creation (was #103)

**Goal:** a crash after Vapi accepts a call, but before the application records
it, never leads to a second paid call.

**Exists (0.5.5):** `VapiAgentCall::external_reference` (redacted unless
revealed), `VapiAdapter::get_call`, `attach_existing_agent` with
`VapiCallInfo::existing_call`, and `VapiAdapter::terminate_call`. Vapi has no
idempotent create, so `VapiCallOptions::with_operation_key` fails with
`IdempotencyUnsupported` before any request is sent.

**Gap:**
- [ ] Exactly-once creation. It needs a provider primitive (create
      idempotency, or lookup by a caller key). A host-side reconcile by
      assistant and creation window is possible but heuristic.
- [ ] Portable accepted / failed / uncertain receipt contracts across
      providers, with a fault-injection test matrix.

**Depends on:** Vapi adding a create idempotency or caller-key lookup;
durable orchestration contracts for the receipts.

**Decision (2026-12-12):** Add `VapiAdapter::list_calls` as a plain query helper and leave any reconcile to the application, which can report a match only as probable. Ask Vapi for an idempotency key on call creation; exactly-once stays open until Vapi offers one.

**Target:** needs design.

### Distinct AI Participant and media provenance (was #98)

**Goal:** an AI agent is a first-class Participant, so recordings, transcripts,
vCons and authorization see who spoke, and which agent and version it was.

**Exists:** mostly done. AI attachments through the current attach path join as
their own Participant with media provenance. The legacy `attach_ai` path joins
an AI Participant to the Session too, leaves it on detach, and reports it
through `Orchestrator::ai_attachment_participant`; a human plus AI call yields a
two-Party vCon (0.5.8).

**Gap:**
- [ ] `AiAttached` carries the Participant id and agent version. This waits for
      0.6: `Event::AiAttached` is an exhaustive variant, so adding fields is a
      breaking change.
- [x] The legacy `attach_ai` path joins a Participant too.
- [x] A test that a human plus AI call yields a two-Party vCon.

**Depends on:** nothing.

**Target:** 0.6 (breaking), for the `AiAttached` fields.

### Provider-neutral AI input events, including DTMF (was #101)

**Goal:** AI agents receive caller input other than speech (DTMF digits first)
through one interface, and each provider states plainly what it supports.

**Exists:** `DialogManager::on_input` receives each keypress as a
`DialogInputEvent::Dtmf` when `supports_input` accepts it (`attach_ai`).
In-process AI sessions read the same events from `InProcessAiMedia::take_input`,
fed by `send_dtmf`. `ConnectionAdapter::dtmf_input_support` reports the
capability; Vapi reports `Unsupported`.

**Gap:**
- [x] An input-event type (DTMF to start) delivered to the dialog manager.
- [x] Harness: deliver received digits; implement `send_dtmf`.
- [x] Vapi: report DTMF input as unsupported. Forward digits if its WebSocket
      transport gains an input message.
- [x] Capability reporting for the AI adapters (in-process and Vapi).
- [ ] Per-call dialog state, so a manager does not key digits by Connection
      itself.

**Depends on:** stateful Harness dialog sessions, for the open item only.

**Target:** 0.6 (breaking), for the open item.

### Attributed speech, transcript and tool-intent events (was #270)

**Goal:** provider-neutral events for "who is speaking", "what was said" and
"the agent asked for this tool", tied to the canonical Session and Participant,
so an application can act on an explicit intent rather than on what was heard.

**Exists:** `Event::TranscriptTurn`. Only the built-in ASR emits it. Vapi speech,
transcript and tool-call messages stay inside the Vapi adapter.

**Gap:**
- [ ] Agree the event set: speech started and stopped, transcript (partial and
      final), tool intent.
- [ ] Attribute each to Session, Participant and AI attachment.
- [ ] Emit from the Vapi adapter and the Harness.
- [ ] Document ordering and delivery guarantees.

**Depends on:** AI participant provenance; stateful Harness dialog sessions (for
tool intent).

**Decision (2026-12-12):** New `Event` variants for AI speech start and stop, transcript and tool intent, attributed by `ParticipantId`, which both Vapi agents and Harness attachments have. Vapi maps its parsed events first; Harness tool intent follows #81.

**Target:** needs design.

---

## 2. Session lifecycle and media continuity

### Same-participant Connection replacement (was #79)

**Goal:** one participant moves a live call from one device or transport to
another (browser to SIP phone, for example) without dropping the call or losing
recordings, transcriptions or listeners.

**Exists:** the bridge half: the two-phase peer handoff in the orchestrator and
the `PeerHandoffCommitted` event.

**Gap:**
- [ ] Recordings, transcriptions and listeners follow the new Connection.
- [ ] An `operation_id` for each replacement.
- [ ] `Started` and `Failed` events, not only the committed one.
- [ ] A continuity test across the switch.

**Depends on:** loss-observable recording (for continuity guarantees).

**Decision (2026-12-12):** Connection-targeted recordings, transcriptions and listeners move to the new Connection when the same participant replaces its Connection. Session-targeted ones follow because recordings cover late joiners (#99).

**Target:** later.

### Different-participant handoff (was #92)

**Goal:** make-before-break handoff between participants (AI to human, human to
AI, human to human) with no unbridge and rebridge gap.

**Exists:** mostly done: two-phase prepare and commit, and the
`PeerHandoffCommitted` event.

**Gap:**
- [ ] Choose what happens to the source Connection (`source_disposition`) in the
      same operation.
- [ ] Harness observer topology during the handoff.
- [ ] Vapi transfer (returns `NotImplemented` today).
- [ ] A recording-continuity test.

**Depends on:** same-participant Connection replacement (shared plumbing);
loss-observable recording.

**Decision (2026-12-12):** Connection-targeted recordings and listeners do not move to a different participant. The "stay on as observer" disposition waits for the 0.6 observer mode (#97).

**Target:** later.

### Loss-observable recording, transcription and vCon (was #99)

**Goal:** recording, transcription and vCon output never lose data silently.
Every participant is covered, pause and resume are strict, and failures are
reported.

**Exists:** the recording, transcription and vCon APIs.

**Gap:**
- [ ] Cover Connections that join after recording starts (today a snapshot is
      taken at start).
- [ ] Transcribe every Connection, not only the first.
- [ ] Make the pause flag a strict fence (no media after pause is acknowledged).
- [ ] `RecordingFailed`, `TranscriptionFailed` and `VconFailed` events.

**Depends on:** nothing.

**Target:** 0.6 (breaking) if new events need exhaustive enums to change;
otherwise later.

### Complete recording-to-vCon provenance (was #87)

**Goal:** every recording can be tied to its finalized vCon and to who was
recorded, without an application-side index, across redaction and device moves.

**Exists (0.5.5):** `Event::RecordingVconLinked` is emitted once per recording,
right after its Session's `VconReady`, with the Session id, the tapped
Connections and the same vCon handle. The cross-crate stream carries it as
`rvoip_core.recording_vcon_linked`.

**Gap:**
- [ ] Participant-level provenance on the link.
- [ ] Multi-file recording sets and device moves.
- [ ] Redaction lineage: a `VconRedacted` replacement re-emits or updates links.
- [ ] Fill `RecordingComplete.vcon_ref` itself (breaking, or the vCon must be
      finalized before the recording completes).
- [ ] Finalize the vCon, and so emit links, when a Session ends automatically
      as its last Connection leaves.

**Depends on:** loss-observable recording and vCon; bounded Session shutdown
(for the automatic-end case).

**Decision (2026-12-12):** Participant-level provenance ships as a new additive event in 0.5.x rather than as fields on `RecordingVconLinked`. Redaction lineage waits until core has a redaction API.

**Target:** later; 0.6 (breaking) for `RecordingComplete.vcon_ref`.

### Quota reporting and process drain (was #111)

**Goal:** applications can see configured, in-use and available capacity for
every tenant quota, and a process drain returns every quota slot.

**Exists (0.5.5):** per-tenant Session admission is atomic. A Session holds
its slot from `Initiating` through `Ending` and returns it exactly once, and
`Orchestrator::tenant_session_usage` reports it. Recording and AI quota resizes
track configured capacity separately from available permits (0.4.0).
`Orchestrator::tenant_recording_usage`, `tenant_ai_usage` and
`tenant_quota_usage` report configured, in-use and available capacity for the
recording and AI quotas (0.5.8).

**Gap:**
- [x] A public configured / in-use / available report for recording and AI
      quotas.
- [ ] An explicit process-drain contract, once an Orchestrator shutdown entry
      point exists.

**Depends on:** bounded Session shutdown.

**Target:** later.

### Bounded Session shutdown that ends transport Connections (was #269)

**Goal:** ending a Session also ends each transport Connection, within a time
bound, before the Session is finalized.

**Exists:** `Orchestrator::end_session` finalizes Session state, subscriptions,
indexes and vCon work, but does not end adapter Connections. Applications end
each Connection themselves first.

**Gap:**
- [ ] Define the order: stop admitting new Connections, end each Connection,
      then finalize.
- [ ] A per-adapter time bound, and what happens when an adapter does not answer.
- [ ] Report the outcome per Connection.
- [ ] Tests for the race where a Connection joins during shutdown.

**Depends on:** nothing.

**Decision (2026-12-12):** `end_session` keeps its current behaviour in 0.5.x; `end_session_bounded` is the opt-in path. Making `end_session` end transport Connections by default is a 0.6 change.

**Target:** needs design.

---

## 3. UCTP protocol and clients

### UCTP reconnect, reachability and Session grace (was #83)

**Goal:** a UCTP client that briefly loses its network can reconnect and resume
the same Session within a grace period.

**Exists:** the wire model names a session token for reconnect, but the resume
token is not kept, and `AuthKeepalive` is not dispatched.

**Gap:**
- [ ] Issue and keep a resume token.
- [ ] Dispatch keepalives and track reachability.
- [ ] A Session grace period on transport loss, with events for lost, resumed
      and expired.
- [ ] Reconnect tests for QUIC, WebTransport and WebSocket.

**Depends on:** nothing.

**Decision (2026-12-12):** A reconnecting client presents its token as `AuthResponse { method: "session-resume", credential }`, with no wire change. Tokens live behind a `SessionTokenStore` trait shared across connections, with an in-memory default. A core Session can outlive its last Connection for an opt-in grace window, off by default.

**Target:** later.

### UCTP call control and attended transfer (was #84)

**Goal:** browser and native clients get the same call control as SIP (hold,
resume, transfer), and attended transfer works across UCTP and SIP legs.

**Exists:** on QUIC, WebTransport and WebSocket, hold, resume and transfer return
`NotImplemented`. SIP rejects `TransferTarget::Connection` and
`TransferTarget::Session`.

**Gap:**
- [ ] Hold and resume on the UCTP adapters.
- [ ] Blind and attended transfer on the UCTP adapters.
- [ ] Portable attended-transfer semantics, with correlation of the consult leg.
- [ ] SIP support for Connection and Session transfer targets.

**Depends on:** nothing.

**Decision (2026-12-12):** Transfer uses `connection.update` with action `transfer` and a details object naming the target through the existing `TransferTarget` variants. An attended transfer names the consult Connection it replaces in those details.

**Target:** later.

### UCTP mobile push (was #89)

**Goal:** a sleeping native client can be woken for an inbound call.

**Exists:** not started. `CONVERSATION_PROTOCOL.md` lists mobile push as an
open item.

**Gap:**
- [ ] `push.register` and push delivery messages.
- [ ] A pluggable push-delivery hook (no vendor SDK in core).
- [ ] Wake, reconnect and answer flow.

**Depends on:** UCTP reconnect.

**Decision (2026-12-12):** Push is an application profile, `rvoip.push/1`, with a `PushDeliveryHook` trait for vendor delivery. It builds on #83 resume.

**Target:** later.

### UCTP application profile (was #266)

**Goal:** a written, versioned contract for applications that coordinate
messaging and voice in one Conversation over UCTP, so applications stop copying
experimental payloads.

**Exists:** the dispatch code shipped in 0.4.0.

**Gap:**
- [ ] A wire specification for the profile.
- [ ] A migration table from the experimental payloads.
- [ ] Test vectors in Rust and JavaScript.

**Depends on:** nothing.

**Decision (2026-12-12):** The existing experimental conversation payloads are frozen as the versioned standard profile `conversation-control/1`, with a migration table from the experimental names.

**Target:** needs design.

### Complete the `rvoip-client` UCTP surface (was #96)

**Goal:** `rvoip-client` is a usable native UCTP endpoint for desktop and
mobile apps.

**Exists:** the crate and its UCTP connection. `reject`, `hold`, `resume`, `mute`,
`dtmf` and `send_message` return `NotImplemented`.

**Gap:**
- [ ] Implement each of the methods above.
- [ ] A client state model that apps can observe.
- [ ] End-to-end tests against the UCTP server adapters.

**Depends on:** UCTP call control; UCTP reconnect.

**Target:** later.

### Official `@rvoip` TypeScript packages (was #106)

**Goal:** published, tested TypeScript packages for browser clients using
`rvoip.webrtc.v1` and `rvoip.data.v1`, so each application does not build its
own.

**Exists:** a private, experimental `sdk/uctp-js`.

**Gap:**
- [ ] Package the wire codecs and the WebRTC/WSS client.
- [ ] Shared test vectors with the Rust side.
- [ ] Publish to npm as part of the release train.

**Depends on:** UCTP application profile (for its payloads).

**Decision (2026-12-12):** Publishing waits for an `@rvoip` npm organisation and token, which the owner sets up. The WebRTC browser client follows `conversation-control/1` (#266).

**Target:** later.

---

## 4. Multi-party and media

### WebSocket/WebRTC multi-publisher subscriber streams (was #90)

**Goal:** multi-party calls still work in browsers when WebTransport is not
available.

**Exists:** multi-publisher subscriber streams over WebTransport. The
WebSocket and WebRTC fallback has a known gap in `rvoip-websocket`.

**Gap:**
- [ ] Subscriber streams with several publishers on the fallback path.

**Depends on:** the webrtc-rs media plane work.

**Decision (2026-12-12):** A renegotiated WebRTC track is announced with `connection.update` action `subscriber-track`, whose details carry the mid, the SSRC and the UCTP `stream_local_id`. The spec defines this before code uses it.

**Target:** later.

### Multi-party SFU (was #91)

**Goal:** large conferences and advanced multi-party contact-center media
through a selective forwarding unit.

**Exists:** the MCU mixer. The SFU is marked V2 in `docs/GAP_PLAN.md`.

**Gap:**
- [ ] SFU forwarding with per-subscriber layer choice.
- [ ] Integration with UCTP subscriber streams.
- [ ] Scale and quality tests.

**Depends on:** WebSocket/WebRTC multi-publisher subscriber streams.

**Decision (2026-12-12):** Layer choice lives per subscriber in core fan-out, set through a `set_subscriber_layer` call. Browser simulcast follows #90.

**Target:** later.

### RTCP and media feedback across transcoding bridges (was #109)

**Goal:** quality feedback (loss, jitter, NACK, PLI and similar) means the right
thing when a bridge changes SSRC, sequence numbers, timestamps or payload.

**Exists:** RTCP parsing and generation, and an aggregate `QualitySnapshot`.

**Gap:**
- [ ] A bridge-level feedback contract that translates or terminates feedback
      when packet identity changes.
- [ ] Expose per-leg feedback to applications.
- [ ] Tests across transcoding and repacketization.

**Depends on:** nothing.

**Decision (2026-12-12):** A bridge forwards a keyframe request from the outgoing leg as a new, rate-limited request on the incoming leg; it does not answer it locally.

**Target:** needs design.

### Managed broadcast and publication authority (was #110)

**Goal:** compose a broadcast from managed media routes and keep publication
safe when several replicas could publish the same stream.

**Exists:** `BroadcastPublisher`, managed MediaGraph routes and virtual
publishers, and a read-only MoQ publication authority.

**Gap:**
- [ ] Managed broadcast composition.
- [ ] A replica-safe publication authority (one writer at a time, fenced).
- [ ] Failover tests.

**Depends on:** durable orchestration contracts (for the shared authority).

**Decision (2026-12-12):** Mixed broadcasts compose the existing mixer with `attach_broadcast_publisher`, so a mix is one source to the publisher.

**Target:** needs design.

---

## 5. Durable orchestration and app runtime

### Durable orchestration and recovery contracts (was #112)

**Goal:** optional, versioned storage contracts so Conversations and Sessions
can survive a process restart and be recovered.

**Exists:** a `ConversationStore` trait with `put`, `get`, `delete` and `list`.
`Config::conversation_store` is accepted but not used by the orchestrator.

**Gap:**
- [ ] Revisions and atomic state transitions.
- [ ] Idempotency keys and recorded effects.
- [ ] Recovery on start-up.
- [ ] Wire the configured store into the orchestrator lifecycle.

**Depends on:** nothing.

**Decision (2026-12-12):** Revisions live in a new `#[non_exhaustive]` `ConversationRecord { conversation, revision }` with compare-and-swap methods on a `VersionedConversationStore` trait, since `Conversation` cannot take fields in 0.5.x. On start-up, Conversations are restored and Sessions that were live are marked failed; media is not revived.

**Target:** needs design.

### Resumable Conversation journal subscriptions (was #267)

**Goal:** authorized clients can follow a Conversation's activity from a cursor
and pick up where they left off after a reconnect.

**Exists:** process-local event broadcast; no durable journal.

**Gap:**
- [ ] A journal with cursors, snapshots and history.
- [ ] Live subscriptions with leases, expiry and membership checks.
- [ ] Cancel on peer close.

**Depends on:** durable orchestration contracts.

**Decision (2026-12-12):** A journal entry is a per-Conversation sequence number, kind and payload; the cursor is that sequence number. An in-process `ConversationJournal` trait with a memory implementation lands in 0.5.x; UCTP subscribe and resume messages need 0.6 wire types.

**Target:** needs design.

### Durable messaging connectors (was #268)

**Goal:** asynchronous messaging (SMS first) with a durable outbox, provider
receipts and reconciliation after a restart, in a Conversation that outlives
any voice Session.

**Exists:** nothing; a live `ConnectionAdapter` cannot express this.

**Gap:**
- [ ] Decide whether this belongs in rvoip or in an application.
- [ ] If in scope: a new extension crate with outbox, submission claims, receipts
      and inbound messages, and restart reconciliation.

**Depends on:** durable orchestration contracts.

**Decision (2026-12-12):** Out of scope for rvoip: durable messaging connectors belong in applications, built on #112 and #267.

**Target:** needs design.

### `RvoipApp` multi-call runtime (was #108)

**Goal:** `rvoip::app` runs many calls at once, each with its own state, so it
can be embedded as a service.

**Exists:** drain, health and worker support. `AppState` still holds a single
call.

**Gap:**
- [ ] Per-call state and ownership.
- [ ] Per-call cleanup and limits.
- [ ] Tests with concurrent calls.

**Depends on:** nothing.

**Target:** 0.6 (breaking).

### `RvoipApp` routing, directory and assignment, and real UCTP start-up (was #113)

**Goal:** `rvoip::app` supports real routing and assignment beyond one
customer and one employee, and starts a real UCTP listener.

**Exists:** `Customer` and `Employee` roles, `AssignmentPolicy::Fixed`, a static
directory and a placeholder `UctpConfig`.

**Gap:**
- [ ] Pluggable routing, directory and assignment.
- [ ] Real UCTP configuration and start-up.

**Depends on:** `RvoipApp` multi-call runtime.

**Target:** 0.6 (breaking).

### Remote `ConnectionAdapter` over UCTP (was #114)

**Goal:** split deployments, where public edges handle signaling and media and
workers run the calls, can treat a remote leg as a normal `ConnectionAdapter`.

**Exists:** the UCTP transports and staged adapter primitives.

**Gap:**
- [ ] A control protocol over mutually authenticated UCTP.
- [ ] A new crate with the remote adapter.
- [ ] Lifecycle tests for staged activation, backpressure and restart.

**Depends on:** UCTP reconnect.

**Decision (2026-12-12):** Mutual TLS on the UCTP transports comes first, as additive configuration. The edge-to-worker control protocol is designed after #83 resume lands.

**Target:** needs design.

---

## 6. Identity, auth and enterprise extensions

### Production storage for SAML, SCIM, LDAP and WebAuthn (was #94)

**Goal:** the enterprise identity extensions can be used in production
directly, not only behind an external identity gateway.

**Exists:** the extensions, with in-memory storage. LDAP has no TLS policy.

**Gap:**
- [ ] Storage traits with persistent implementations for each extension.
- [ ] A SAML replay store (can ship on its own).
- [ ] An LDAP TLS policy (can ship on its own).
- [ ] WebAuthn credential storage.

**Depends on:** nothing.

**Decision (2026-12-12):** SCIM groups get a store trait with SQLite and Postgres implementations in users-core. A Redis SAML replay store lives in `rvoip-redis` behind a feature. WebAuthn ceremonies stay single-node, with sticky routing documented; webauthn-rs state serialisation stays off.

**Target:** later.

### Trusted-network authentication and strict Bearer parsing (was #118)

**Goal:** a first-class way to say "authenticated because it came from a
trusted network", and shared strict HTTP Bearer parsing helpers.

**Exists:** `PrincipalOwnershipKey`. `AuthenticationMethod` has no
trusted-network variant.

**Gap:**
- [ ] A trusted-network `AuthenticationMethod` variant, with the matching CIDR.
- [ ] A strict Bearer header parser and principal-binding helpers.

**Depends on:** nothing.

**Target:** 0.6 (breaking). `AuthenticationMethod` is an exhaustive enum.

---

## 7. Tooling

### `rvoip-testkit` (was #116)

**Goal:** one dev-only crate of reusable fakes and conformance tests, so
extension crates and applications test the same lifecycle rules.

**Exists:** many hand-written fake adapters and media streams across the test
trees; the Harness test-reference feature is the closest shared piece.

**Gap:**
- [ ] Fake `ConnectionAdapter`, `MediaStream`, signaling and store.
- [ ] Conformance suites for adapters, media, lifecycle and stores.
- [ ] Use it in at least one in-tree adapter's tests.

**Depends on:** nothing.

**Target:** later.

---

## 8. SIP endpoint for test and lab tools

### Typed SIP failure outcomes on `Endpoint` (was #368)

**Goal:** a SIP test tool can read why a call or request failed (the final
status, its reason, or the dispatch stage that failed) from the returned
error, without turning off redaction of addresses and headers.

**Exists (0.5.6):** `EndpointBuilder::trace_passthrough_for_development` turns
on a verbatim SIP trace for lab use. The final status of a rejected call is
available from the `CallFailedDetailed` event, and from 0.5.8 also from the
returned error: `SessionError::call_rejection()` gives a `CallRejection` with the
status code and its standard reason phrase, keeping the error text redacted.
Typed REGISTER dispatch reasons are planned for a 0.5.x patch (#567).

**Gap:**
- [ ] Typed rejection variants on `SessionError`, for example a call rejected
      with its status, instead of redacted `Other` text read through
      `call_rejection()`.
- [ ] Typed dispatch reasons for every request, not only REGISTER, carried
      from sip-dialog without parsing message text.
- [ ] Mark `SessionError` and sip-dialog's `ApiError` `#[non_exhaustive]` so
      later outcomes can be added without a breaking release.

**Depends on:** nothing.

**Target:** 0.6 (breaking). New variants on today's exhaustive error enums
are breaking changes.

### Per-packet RTP receive tap and send interceptor (was #369)

**Goal:** a test tool can see every RTP and RTCP packet of a call as it
arrives, and drop, delay, reorder or duplicate packets it sends, to measure
and deliberately degrade calls.

**Exists:** decoded-frame audio (`send_audio`, `subscribe_to_audio`),
aggregate `media_quality()`, and `rtp_diagnostics(true)` log lines.

**Gap:**
- [ ] An opt-in receive tap per call: arrival time, SSRC, sequence number,
      timestamp, payload type, marker and length, with the raw bytes optional
      (before and after SRTP).
- [ ] An opt-in send-side hook between packetisation and the socket, after
      sequence numbers are assigned, that can drop, delay, reorder or
      duplicate a packet.
- [ ] Bounded queues and back-pressure, so a slow tap never stalls media, and
      no cost when the hooks are off.

**Depends on:** nothing.

**Decision (2026-12-12):** One tap per direction on plaintext RTP: after SRTP decryption on receive and before encryption on send, in the RTP session layer. It is opt-in through `Config`, held as an `Option` checked once per packet, so it costs nothing when off.

**Target:** needs design.

### Outbound SIP over WebSocket on `Endpoint` (was #370)

**Goal:** an `Endpoint` can register and place calls through a PBX's SIP
WebSocket listener, as browser softphones do (RFC 7118).

**Exists:** WebSocket connections in the transport crate on the server side,
and `send_raw_bytes`.

**Gap:**
- [ ] `EndpointTransport` options for `ws://` and `wss://` outbound
      connections with the `sip` subprotocol.
- [ ] Keep the connection, with keep-alives, for registration and dialogs.
- [ ] Contact and Via per RFC 7118, and TLS verification as for `Tls`.
- [ ] Interop tests against Asterisk, FreeSWITCH and Kamailio WebSocket
      listeners.

Media stays plain RTP or SRTP; DTLS-SRTP and ICE are a separate question.

**Depends on:** nothing. Adding `EndpointTransport` variants is breaking
unless the enum becomes `#[non_exhaustive]` first.

**Decision (2026-12-12):** The `ws://` or `wss://` URL is an outbound proxy: the registrar and request URIs stay SIP URIs, the URL becomes the first route, and the pool key is the URL authority and path. It ships as an `EndpointBuilder` method with a client-only WebSocket transport, without a new `EndpointTransport` variant.

**Target:** 0.6 (breaking).

---

## 9. Future protocols and component trackers

These items were planned before the issue-based items above. They are
research or direction, not scheduled work, and a published crate, feature flag
or experimental demo is not a production-readiness or interoperability claim.

### Component trackers

Detailed plans that stay with their component. Their acceptance criteria and
history live in the linked file, not here.

| Track | Status | Detailed tracker |
|---|---|---|
| Open-internet media hardening | Active | [`docs/PRODUCTION_HARDENING_ROADMAP.md`](PRODUCTION_HARDENING_ROADMAP.md) — DTLS fragmentation, crypto review, CI/hygiene follow-through |
| Cross-product architecture gaps | Active | [`docs/GAP_PLAN.md`](GAP_PLAN.md) — deferred v1.x/v2 work and protocol adapters |
| UCTP completion | Active | [`crates/uctp/rvoip-uctp/UCTP_GAP_PLAN.md`](../crates/uctp/rvoip-uctp/UCTP_GAP_PLAN.md) — browser bidi-stream interoperability and per-session SIP codec override |
| SIP standards promotion | Active | [`docs/sip/SIP_RFC_COMPLIANCE.md`](sip/SIP_RFC_COMPLIANCE.md#roadmap-rollup) — partial/type-only behaviors to promote with executable evidence |
| SIP transport reliability | Active | [`crates/sip/sip-transport/TODO.md`](../crates/sip/sip-transport/TODO.md) — failover, recovery, backpressure, load/stress, and interoperability |

### Future protocols and products

Status: **Future** is a desired direction, not scheduled. **Research** needs
standards, interoperability, dependency or product validation before work is
committed.

| Initiative | Status | Intended integration |
|---|---|---|
| SIP-over-QUIC | Future | Add a QUIC transport to `rvoip-sip-transport`; keep the SIP transaction/dialog layers transport-neutral. |
| RTP-over-QUIC (RoQ) | Future | Add a codec-agnostic `rvoip-roq` adapter for RTP/RTCP over QUIC DATAGRAMs and, where useful, QUIC streams. Preserve UCTP's distinct datagram framing and bridge at the media-adapter boundary. |
| **Lyra V2 over UCTP, RTP, SIP, and RoQ** | Research | Add an optional Lyra V2 codec backend, an experimental RTP payload mapping, UCTP capability negotiation, SIP SDP integration, and a Lyra-over-RoQ end-to-end proof. See the workstream below. |
| Media over QUIC (MoQ) | Future | Extend the existing MoQ crates toward broadcast-scale fan-out and UCTP/WebRTC bridging. |
| Multi-party SFU/MCU products | Future | Build integrated products on the shipped media and subscription-routing primitives. |
| AAuth production graduation | Future | Graduate the experimental standards work after security and deployment evidence mature. |
| Deeper AI participants | Future | Add multi-agent orchestration beyond the current pluggable provider harness. |
| QUIC multipath/NAT traversal | Research | Re-evaluate `noq` or equivalent when direct peer-to-peer and mobile multipath requirements justify a `quinn`-compatible change. |

### Lyra V2 and RTP over QUIC (research)

#### Goal

Demonstrate a bidirectional voice session that encodes 20 ms PCM frames with
Lyra V2, packetizes them as RTP, and carries the same RTP stream over either
ordinary UDP or RoQ. The proof must work through both a UCTP Session and a SIP
call controlled by `rvoip-sip`.

This is initially an **experimental, controlled-endpoint profile**. Lyra does
not currently have an IETF-standard RTP payload format or a broadly deployed
IANA/SDP registration, and RoQ is not yet a broadly deployed production
transport. The roadmap must not imply third-party interoperability until a
stable specification and independent test evidence exist.

#### Component ownership

1. **`rvoip-codec-core` — Lyra V2 codec backend**
   - Add an opt-in feature and isolate the Google Lyra/TFLite native dependency
     from default builds.
   - Support mono 20 ms frames, 3.2/6/9.2 kbps, and the Lyra V2-supported
     external sample rates.
   - Expose encode/decode, bitrate selection, packet-loss concealment behavior,
     and capability metadata through the existing codec abstractions.

2. **`rvoip-rtp-core` — experimental Lyra RTP profile**
   - Add packetizer/depacketizer support using a dynamic payload type.
   - Define the controlled-profile SDP shape, initially following the proven
     experimental convention `lyra/<clock-rate>/1` with a `bitrate` `fmtp`
     parameter.
   - Specify timestamp increments, frame aggregation rules, marker behavior,
     loss handling, and maximum packet size. Keep the profile explicitly
     namespaced/experimental until standardized.

3. **`rvoip-uctp` — Lyra capability and bridge support**
   - Advertise Lyra V2 clock rates, bitrates, frame duration, and experimental
     RTP profile in `CapabilityDescriptor` negotiation.
   - Carry Lyra RTP packets through the existing UCTP media datagram framing;
     do not create a second codec-specific UCTP wire format.
   - Add codec selection, mismatch refusal, and optional transcoding fallback
     for UCTP-to-SIP bridges.

4. **`rvoip-roq` — RTP/RTCP over QUIC**
   - Implement RoQ flow-ID mapping over QUIC DATAGRAMs first; evaluate stream
     modes separately so reliable delivery cannot accidentally add
     head-of-line latency to conversational audio.
   - Remain codec-agnostic, with Lyra V2 as the first low-bitrate audio proof
     and Opus/G.711 as interoperability controls.
   - Define RTCP/congestion-control ownership and whether QUIC transport
     feedback can safely replace any RTCP feedback in each deployment mode.

5. **`rvoip-sip` — negotiation and end-to-end product integration**
   - Offer/answer the experimental Lyra RTP profile in SDP only when enabled.
   - Complete the existing per-session codec-override gap so re-INVITEs and
     UCTP/SIP bridges can select Lyra without changing global codec policy.
   - Support SIP signaling with a media leg using Lyra RTP over UDP and a
     bridged media leg using the same RTP packets over RoQ.
   - Treat RoQ as a media transport selected by the media adapter, not as a new
     SIP message encoding. SIP-over-QUIC remains a separate roadmap item.

#### Proof and qualification gates

- Codec golden vectors and encode/decode round trips for every supported
  bitrate and enabled clock rate.
- RTP sequence/timestamp, loss, reordering, aggregation, and SDP negotiation
  tests.
- UCTP Lyra-to-Lyra loopback and UCTP-to-SIP bridge tests.
- `rvoip-sip` calls using Lyra/RTP over UDP, then the same RTP flow tunneled over
  QUIC DATAGRAMs through `rvoip-roq`.
- Comparison runs against Opus and G.711 under clean, lossy, reordered, and
  mobile-path-migration conditions.
- Measure mouth-to-ear latency, CPU, memory, packet-loss behavior, and actual
  wire bitrate at 20, 40, and 100 ms packetization intervals. Report codec,
  RTP/RTCP, QUIC, and IP/UDP overhead separately.
- Security review of QUIC-only transport encryption versus retaining SRTP for
  end-to-end protection across a terminating RoQ gateway.
- Independent endpoint interoperability before removing the experimental
  label or making a compatibility claim.

---

## Summary table

| Item | Was | Theme | Target |
|---|---|---|---|
| Harness AI runtime | #205 | AI runtime | 0.6 (breaking) |
| Stateful Harness dialog sessions | #81 | AI runtime | 0.6 (breaking) |
| AI terminal and failure lifecycle | #82 | AI runtime | 0.6 (breaking) |
| AI attachment modes and observer | #97 | AI runtime | 0.6 (breaking) |
| Graceful AI provider teardown on shutdown | #104 | AI runtime | later |
| Exactly-once Vapi call creation | #103 | AI runtime | needs design |
| AI Participant and provenance | #98 | AI runtime | 0.6 (breaking) |
| AI input events, including DTMF | #101 | AI runtime | shipped except per-call state, 0.6 |
| Attributed speech, transcript and tool-intent events | #270 | AI runtime | needs design |
| Same-participant Connection replacement | #79 | Session lifecycle | later |
| Different-participant handoff | #92 | Session lifecycle | later |
| Loss-observable recording and vCon | #99 | Session lifecycle | later / 0.6 |
| Recording-to-vCon provenance | #87 | Session lifecycle | later / 0.6 |
| Quota reporting and process drain | #111 | Session lifecycle | later |
| Bounded Session shutdown | #269 | Session lifecycle | needs design |
| UCTP reconnect and grace | #83 | UCTP | later |
| UCTP call control and attended transfer | #84 | UCTP | later |
| UCTP mobile push | #89 | UCTP | later |
| UCTP application profile | #266 | UCTP | needs design |
| `rvoip-client` UCTP surface | #96 | UCTP | later |
| `@rvoip` TypeScript packages | #106 | UCTP | later |
| Multi-publisher subscriber streams | #90 | Multi-party and media | later |
| Multi-party SFU | #91 | Multi-party and media | later |
| RTCP across transcoding bridges | #109 | Multi-party and media | needs design |
| Managed broadcast and publication authority | #110 | Multi-party and media | needs design |
| Durable orchestration contracts | #112 | Orchestration | needs design |
| Conversation journal subscriptions | #267 | Orchestration | needs design |
| Durable messaging connectors | #268 | Orchestration | needs design |
| `RvoipApp` multi-call runtime | #108 | Orchestration | 0.6 (breaking) |
| `RvoipApp` routing and UCTP start-up | #113 | Orchestration | 0.6 (breaking) |
| Remote `ConnectionAdapter` over UCTP | #114 | Orchestration | needs design |
| Production identity storage | #94 | Identity and auth | later |
| Trusted-network auth and Bearer parsing | #118 | Identity and auth | 0.6 (breaking) |
| `rvoip-testkit` | #116 | Tooling | later |
| Typed SIP failure outcomes on `Endpoint` | #368 | SIP endpoint | 0.6 (breaking) |
| Per-packet RTP tap and send interceptor | #369 | SIP endpoint | needs design |
| Outbound SIP over WebSocket | #370 | SIP endpoint | 0.6 (breaking) |
