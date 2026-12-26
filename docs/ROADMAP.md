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

## Scope of 0.6

Approved on 2026-12-16. 0.6 takes work that breaks existing code; work that can
be added later without breaking anyone waits.

1. **`RvoipApp` multi-call runtime** (#108).
   [Design](../crates/rvoip/docs/MULTI_CALL_DESIGN.md).
2. **`RvoipApp` routing, directory and assignment, and UCTP start-up** (#113),
   after item 1.
3. **Stateful AI dialog sessions with tool continuation** (#81).
   [Design](../crates/extensions/rvoip-harness/docs/DIALOG_SESSIONS_DESIGN.md).
4. **Ending a Session ends its transport Connections by default** (#269).
5. **Small breaking changes, made together** so users migrate once: typed SIP
   failures (#368), `AiAttached` fields (#98), a `Cancelled` AI outcome (#82),
   trusted-network authentication (#118), a vCon reference on
   `RecordingComplete` (#87), ID types with a private field, and a cheaper
   recording-sink type. Shared (`Arc<str>`) storage for IDs and SIP hosts was
   measured slower and not adopted.

AI attachment modes (#97) and UCTP journal subscriptions (#267) join only if
they are ready in time. The types they need become extendable in 0.6, where
possible, so that they can follow in a 0.6.x release.

"Gap" checklists describe 0.5.10. A ticked item has shipped; "Shipped in
0.5.10" says what that release added, with its pull requests. The "Exists"
text above it describes the state before that release.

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

**Exists:** each attachment opens its own `DialogSession` through a
`DialogProvider` (`rvoip-core-traits/src/harness.rs`). The session keeps its own
state, can greet the caller, and is closed exactly once.

**Design:** [accepted](../crates/extensions/rvoip-harness/docs/DIALOG_SESSIONS_DESIGN.md).

**Gap:**
- [x] A per-attachment dialog session object that owns context and history.
- [x] Typed tool request and tool result messages, with correlation ids.
- [x] Turn continuation after a tool result, with timeouts and cancellation.
- [x] The same tools for in-process agents.
- [x] Session start and end hooks, so providers can set up and release state.
- [x] A migration guide for existing `DialogManager` implementations:
  [Migrating to 0.6](MIGRATING_0.6.md).
- [x] An example agent with a tool:
  [example 11](../examples/11-ai-harness-demo/).

**Depends on:** nothing; the AI input events item builds on it.

**Target:** 0.6 (breaking). The trait shape changes.

### Provider-neutral AI terminal and failure lifecycle (was #82)

**Goal:** applications learn *why* an AI attachment ended (normal end, provider
failure, connection failure, timeout) in the same way for every provider, so
they can fall back to another provider or a human.

**Exists (before 0.5.10):** core emits `AiAttached` and `AiDetached`. The Vapi adapter reports
`AgentEnded` for a normal end and, since 0.5.8, a distinct
`VapiAgentOutcome::AgentFailed` with a fixed, redacted `VapiAgentFailure`
(connection failed, failed, timeout) when the provider connection fails or the
leg is ended with a failure or timeout (0.5.8).

**Shipped in 0.5.10:** `Event::AiTerminated` reports once, just before
`AiDetached`, whether an attachment `Ended`, `Failed` (provider or media) or
`TimedOut`, with no provider text. (#616)

**Gap:**
- [x] First slice: a distinct `VapiAgentOutcome::AgentFailed`.
- [x] A provider-neutral terminal outcome on AI detach (ended, failed, timed
      out), with a redacted reason.
- [x] A `Cancelled` outcome, for an attachment the application detached.
- [ ] Harness and Vapi both report through it.
- [ ] Tests for each terminal path, including cleanup ordering.

**Depends on:** nothing.

**Decision (2026-12-12):** Add a separate additive `Event::AiTerminated { attachment_id, outcome }` with a `#[non_exhaustive]` outcome type in 0.5.x, instead of waiting to put the outcome on `AiDetached`. A `Cancelled` outcome for an application's own `end()` changes what callers receive today, so it waits for 0.6.

**Target:** 0.6 (breaking) for a `Cancelled` outcome; the rest is additive.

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

**Target:** 0.6 if ready, otherwise 0.6.x. The enums it needs become
extendable in 0.6.

### Graceful AI provider teardown on shutdown (was #104)

**Goal:** every AI provider stream is closed cleanly, within a bound, however
its attachment ends.

**Exists (before 0.5.10):** explicit detach and Connection end signal the attachment,
cancel TTS playback, and await `AsrStream::close` under a bounded timeout
(`Orchestrator::set_provider_teardown_timeout`, default 5 seconds), aborting
only on timeout. A failed or slow close emits `Event::AiTeardownFailed`.
Transcriptions close their ASR stream the same way. The route-failure and
conversation-close paths have dedicated tests, and ending a Session (including
`close_conversation(.., true)`) now tears down the AI attachments on its
Connections, which it previously left running (0.5.8).

**Shipped in 0.5.10:** `Orchestrator::drain_ai_attachments`,
`drain_transcriptions` and `RvoipApp::drain_for_shutdown` tear down every live
provider stream at shutdown. (#590)

**Gap:**
- [x] Hook Orchestrator-wide graceful shutdown, once an Orchestrator shutdown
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

**Exists (before 0.5.10):** `VapiAgentCall::external_reference` (redacted unless
revealed), `VapiAdapter::get_call`, `attach_existing_agent` with
`VapiCallInfo::existing_call`, and `VapiAdapter::terminate_call`. Vapi has no
idempotent create, so `VapiCallOptions::with_operation_key` fails with
`IdempotencyUnsupported` before any request is sent.

**Shipped in 0.5.10:** `VapiAdapter::list_calls` lists calls by assistant,
creation window and metadata. A match is only probable, so creation is still not
exactly-once. (#597)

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
- [x] `AiAttached` carries the Participant id and agent version. The variant is
      now `#[non_exhaustive]`, so later fields are not a breaking change.
- [x] The legacy `attach_ai` path joins a Participant too.
- [x] A test that a human plus AI call yields a two-Party vCon.

**Depends on:** nothing.

**Target:** 0.6 (breaking), for the `AiAttached` fields.

### Provider-neutral AI input events, including DTMF (was #101)

**Goal:** AI agents receive caller input other than speech (DTMF digits first)
through one interface, and each provider states plainly what it supports.

**Exists (after 0.5.10):** `DialogSession::on_input` receives each keypress as a
`DialogInputEvent::Dtmf` when the provider's `supports_input` accepts it (`attach_ai`).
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

**Exists (before 0.5.10):** `Event::TranscriptTurn`. Only the built-in ASR emits it. Vapi speech,
transcript and tool-call messages stay inside the Vapi adapter.

**Shipped in 0.5.10:** `AiSpeechStarted`, `AiSpeechStopped`, `AiTranscript` and
`AiToolIntent`, attributed to the speaker's Participant. Vapi agents publish
them when a call opts in. (#617, #636)

**Gap:**
- [x] Agree the event set: speech started and stopped, transcript (partial and
      final), tool intent.
- [x] Attribute each to Session, Participant and AI attachment.
- [ ] Emit from the Vapi adapter and the Harness.
- [ ] Document ordering and delivery guarantees.

**Depends on:** AI participant provenance; stateful Harness dialog sessions (for
tool intent).

**Decision (2026-12-12):** New `Event` variants for AI speech start and stop, transcript and tool intent, attributed by `ParticipantId`, which both Vapi agents and Harness attachments have. Vapi maps its parsed events first; Harness tool intent follows #81.

**Target:** later. Harness tool intent follows the stateful dialog sessions.

---

## 2. Session lifecycle and media continuity

### Same-participant Connection replacement (was #79)

**Goal:** one participant moves a live call from one device or transport to
another (browser to SIP phone, for example) without dropping the call or losing
recordings, transcriptions or listeners.

**Exists (before 0.5.10):** the bridge half: the two-phase peer handoff in the orchestrator and
the `PeerHandoffCommitted` event.

**Shipped in 0.5.10:** recordings, transcriptions and listeners move with a
participant who changes Connection, and `PeerHandoffStarted` and
`PeerHandoffFailed` join the committed event. (#606, #624)

**Gap:**
- [x] Recordings, transcriptions and listeners follow the new Connection.
- [ ] An `operation_id` for each replacement.
- [x] `Started` and `Failed` events, not only the committed one.
- [ ] A continuity test across the switch.

**Depends on:** loss-observable recording (for continuity guarantees).

**Decision (2026-12-12):** Connection-targeted recordings, transcriptions and listeners move to the new Connection when the same participant replaces its Connection. Session-targeted ones follow because recordings cover late joiners (#99).

**Target:** later.

### Different-participant handoff (was #92)

**Goal:** make-before-break handoff between participants (AI to human, human to
AI, human to human) with no unbridge and rebridge gap.

**Exists (before 0.5.10):** mostly done: two-phase prepare and commit, and the
`PeerHandoffCommitted` event.

**Shipped in 0.5.10:** `commit_peer_handoff_with_disposition` keeps or ends the
source Connection as part of the commit. (#607)

**Gap:**
- [x] Choose what happens to the source Connection (`source_disposition`) in the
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

**Exists (before 0.5.10):** the recording, transcription and vCon APIs.

**Shipped in 0.5.10:** Session recordings cover Connections that join later,
`pause_recording` is strict, `start_session_transcription_per_member`
transcribes every Connection, and lost output is reported as events. (#604,
#605)

**Gap:**
- [x] Cover Connections that join after recording starts (today a snapshot is
      taken at start).
- [x] Transcribe every Connection, not only the first.
- [x] Make the pause flag a strict fence (no media after pause is acknowledged).
- [x] `RecordingFailed`, `TranscriptionFailed` and `VconFailed` events.

**Depends on:** nothing.

**Target:** done in 0.5.10.

### Complete recording-to-vCon provenance (was #87)

**Goal:** every recording can be tied to its finalized vCon and to who was
recorded, without an application-side index, across redaction and device moves.

**Exists (before 0.5.10):** `Event::RecordingVconLinked` is emitted once per recording,
right after its Session's `VconReady`, with the Session id, the tapped
Connections and the same vCon handle. The cross-crate stream carries it as
`rvoip_core.recording_vcon_linked`.

**Shipped in 0.5.10:** `RecordingParticipantProvenance` says who each recording
heard, with one event per Connection, and a Session that ends by itself
finalizes its vCon. (#588, #625)

**Gap:**
- [x] Participant-level provenance on the link.
- [ ] Multi-file recording sets and device moves.
- [ ] Redaction lineage: a `VconRedacted` replacement re-emits or updates links.
- [ ] Fill `RecordingComplete.vcon_ref` itself (breaking, or the vCon must be
      finalized before the recording completes).
- [x] Finalize the vCon, and so emit links, when a Session ends automatically
      as its last Connection leaves.

**Depends on:** loss-observable recording and vCon; bounded Session shutdown
(for the automatic-end case).

**Decision (2026-12-12):** Participant-level provenance ships as a new additive event in 0.5.x rather than as fields on `RecordingVconLinked`. Redaction lineage waits until core has a redaction API.

**Target:** 0.6 (breaking) for `RecordingComplete.vcon_ref`; later for the rest.

### Quota reporting and process drain (was #111)

**Goal:** applications can see configured, in-use and available capacity for
every tenant quota, and a process drain returns every quota slot.

**Exists (before 0.5.10):** per-tenant Session admission is atomic. A Session holds
its slot from `Initiating` through `Ending` and returns it exactly once, and
`Orchestrator::tenant_session_usage` reports it. Recording and AI quota resizes
track configured capacity separately from available permits (0.4.0).
`Orchestrator::tenant_recording_usage`, `tenant_ai_usage` and
`tenant_quota_usage` report configured, in-use and available capacity for the
recording and AI quotas (0.5.8).

**Shipped in 0.5.10:** `Orchestrator::drain_sessions` ends every Session within
a budget and lists any tenant still holding a quota slot. (#591)

**Gap:**
- [x] A public configured / in-use / available report for recording and AI
      quotas.
- [x] An explicit process-drain contract, once an Orchestrator shutdown entry
      point exists.

**Depends on:** bounded Session shutdown.

**Target:** done in 0.5.10.

### Bounded Session shutdown that ends transport Connections (was #269)

**Goal:** ending a Session also ends each transport Connection, within a time
bound, before the Session is finalized.

**Exists (before 0.5.10):** `Orchestrator::end_session` finalizes Session state, subscriptions,
indexes and vCon work, but does not end adapter Connections. Applications end
each Connection themselves first.

**Shipped in 0.5.10:** `Orchestrator::end_session_bounded` stops admission, ends
each Connection under a time bound, finalizes the Session and reports each
outcome. (#589)

**Gap:**
- [x] Define the order: stop admitting new Connections, end each Connection,
      then finalize.
- [x] A per-adapter time bound, and what happens when an adapter does not answer.
- [x] Report the outcome per Connection.
- [x] Tests for the race where a Connection joins during shutdown.

**Depends on:** nothing.

**Decision (2026-12-12):** `end_session` keeps its current behaviour in 0.5.x; `end_session_bounded` is the opt-in path. Making `end_session` end transport Connections by default is a 0.6 change.

**Done for 0.6:** `end_session`, and `close_conversation` with `force`, hang up
every call within `Config::session_end_timeout` (5 s by default) and report each
outcome. `end_session_keep_connections` keeps the old behaviour. Calls bridged
from another Session stay up, and a recording of the whole Session runs until it
is stopped, as before.

**Target:** 0.6 (breaking).

---

## 3. UCTP protocol and clients

### UCTP reconnect, reachability and Session grace (was #83)

**Goal:** a UCTP client that briefly loses its network can reconnect and resume
the same Session within a grace period.

**Exists (before 0.5.10):** the wire model names a session token for reconnect, but the resume
token is not kept, and `AuthKeepalive` is not dispatched.

**Shipped in 0.5.10:** single-use session tokens with `session-resume`,
`auth.keepalive` with an optional idle check, and an opt-in Session grace period
with started, rejoined and expired events. (#596, #614, #623)

**Gap:**
- [x] Issue and keep a resume token.
- [x] Dispatch keepalives and track reachability.
- [x] A Session grace period on transport loss, with events for lost, resumed
      and expired.
- [ ] Reconnect tests for QUIC, WebTransport and WebSocket.

**Depends on:** nothing.

**Decision (2026-12-12):** A reconnecting client presents its token as `AuthResponse { method: "session-resume", credential }`, with no wire change. Tokens live behind a `SessionTokenStore` trait shared across connections, with an in-memory default. A core Session can outlive its last Connection for an opt-in grace window, off by default.

**Target:** later.

### UCTP call control and attended transfer (was #84)

**Goal:** browser and native clients get the same call control as SIP (hold,
resume, transfer), and attended transfer works across UCTP and SIP legs.

**Exists (before 0.5.10):** on QUIC, WebTransport and WebSocket, hold, resume and transfer return
`NotImplemented`. SIP rejects `TransferTarget::Connection` and
`TransferTarget::Session`.

**Shipped in 0.5.10:** hold, resume, and blind and attended transfer on the
QUIC, WebTransport and WebSocket adapters, with the consult Connection named in
`details.replaces`. (#611, #621)

**Gap:**
- [x] Hold and resume on the UCTP adapters.
- [x] Blind and attended transfer on the UCTP adapters.
- [x] Portable attended-transfer semantics, with correlation of the consult leg.
- [ ] SIP support for Connection and Session transfer targets.

**Depends on:** nothing.

**Decision (2026-12-12):** Transfer uses `connection.update` with action `transfer` and a details object naming the target through the existing `TransferTarget` variants. An attended transfer names the consult Connection it replaces in those details.

**Target:** later.

### UCTP mobile push (was #89)

**Goal:** a sleeping native client can be woken for an inbound call.

**Exists (before 0.5.10):** not started. `CONVERSATION_PROTOCOL.md` lists mobile push as an
open item.

**Shipped in 0.5.10:** the `rvoip.push/1` profile with `push.register`,
`push.unregister` and the `PushDeliveryHook` trait. rvoip ships no APNs or FCM
implementation. (#626)

**Gap:**
- [x] `push.register` and push delivery messages.
- [x] A pluggable push-delivery hook (no vendor SDK in core).
- [ ] Wake, reconnect and answer flow.

**Depends on:** UCTP reconnect.

**Decision (2026-12-12):** Push is an application profile, `rvoip.push/1`, with a `PushDeliveryHook` trait for vendor delivery. It builds on #83 resume.

**Target:** later.

### UCTP application profile (was #266)

**Goal:** a written, versioned contract for applications that coordinate
messaging and voice in one Conversation over UCTP, so applications stop copying
experimental payloads.

**Exists (before 0.5.10):** the dispatch code shipped in 0.4.0.

**Shipped in 0.5.10:** `conversation-control/1`, specified in
`CONVERSATION_PROTOCOL.md` §18 with a migration section and vectors run by the
Rust and JavaScript tests. (#602)

**Gap:**
- [x] A wire specification for the profile.
- [x] A migration table from the experimental payloads.
- [x] Test vectors in Rust and JavaScript.

**Depends on:** nothing.

**Decision (2026-12-12):** The existing experimental conversation payloads are frozen as the versioned standard profile `conversation-control/1`, with a migration table from the experimental names.

**Target:** done in 0.5.10.

### Complete the `rvoip-client` UCTP surface (was #96)

**Goal:** `rvoip-client` is a usable native UCTP endpoint for desktop and
mobile apps.

**Exists (before 0.5.10):** the crate and its UCTP connection. `reject`, `hold`, `resume`, `mute`,
`dtmf` and `send_message` return `NotImplemented`.

**Shipped in 0.5.10:** `accept`, `reject`, `hold`, `resume`, `mute` and
`send_dtmf` over QUIC, and observable client and Session state.
(#612)

**Since 0.5.10:** `Client::send_message` sends on the Conversation's one live
Connection.

**Gap:**
- [x] Implement each of the methods above.
- [x] A client state model that apps can observe.
- [ ] End-to-end tests against the UCTP server adapters.

**Depends on:** UCTP call control; UCTP reconnect.

**Target:** later.

### Official `@rvoip` TypeScript packages (was #106)

**Goal:** published, tested TypeScript packages for browser clients using
`rvoip.webrtc.v1` and `rvoip.data.v1`, so each application does not build its
own.

**Exists (before 0.5.10):** a private, experimental `sdk/uctp-js`.

**Shipped in 0.5.10:** npm packaging metadata and a CI pack check for
`sdk/uctp-js`, and wire vectors shared with the Rust tests. The package stays
private. (#581, #586)

**Gap:**
- [ ] Package the wire codecs and the WebRTC/WSS client.
- [x] Shared test vectors with the Rust side.
- [ ] Publish to npm as part of the release train.

**Depends on:** UCTP application profile (for its payloads).

**Decision (2026-12-12):** Publishing waits for an `@rvoip` npm organisation and token, which the owner sets up. The WebRTC browser client follows `conversation-control/1` (#266).

**Target:** later.

---

## 4. Multi-party and media

### WebSocket/WebRTC multi-publisher subscriber streams (was #90)

**Goal:** multi-party calls still work in browsers when WebTransport is not
available.

**Exists (before 0.5.10):** multi-publisher subscriber streams over WebTransport. The
WebSocket and WebRTC fallback has a known gap in `rvoip-websocket`.

**Shipped in 0.5.10:** one WebRTC audio track per subscribed publisher over
WebSocket, behind `UctpWsConfig::with_webrtc_subscriber_tracks`. (#610)

**Gap:**
- [x] Subscriber streams with several publishers on the fallback path.

**Depends on:** the webrtc-rs media plane work.

**Decision (2026-12-12):** A renegotiated WebRTC track is announced with `connection.update` action `subscriber-track`, whose details carry the mid, the SSRC and the UCTP `stream_local_id`. The spec defines this before code uses it.

**Target:** done in 0.5.10.

### Multi-party SFU (was #91)

**Goal:** large conferences and advanced multi-party contact-center media
through a selective forwarding unit.

**Exists (before 0.5.10):** the MCU mixer. The SFU is marked V2 in `docs/GAP_PLAN.md`.

**Shipped in 0.5.10:** per-subscriber layer choice in core fan-out with
`set_publisher_stream_layer` and `set_subscriber_layer`. (#622)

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

**Exists (before 0.5.10):** RTCP parsing and generation, and an aggregate `QualitySnapshot`.

**Shipped in 0.5.10:** per-Connection feedback through `connection_quality` and
`connection_feedback_stats`, and the core relay for keyframe requests. Bridges
connect only audio streams and no transport feeds the relay yet, so it has no
effect on calls until video bridging exists. (#592, #627)

**Gap:**
- [ ] A bridge-level feedback contract that translates or terminates feedback
      when packet identity changes.
- [x] Expose per-leg feedback to applications.
- [ ] Tests across transcoding and repacketization.

**Depends on:** nothing.

**Decision (2026-12-12):** A bridge forwards a keyframe request from the outgoing leg as a new, rate-limited request on the incoming leg; it does not answer it locally.

**Target:** needs design.

### Managed broadcast and publication authority (was #110)

**Goal:** compose a broadcast from managed media routes and keep publication
safe when several replicas could publish the same stream.

**Exists (before 0.5.10):** `BroadcastPublisher`, managed MediaGraph routes and virtual
publishers, and a read-only MoQ publication authority.

**Shipped in 0.5.10:** `attach_broadcast_publisher` and
`conference_attach_broadcast_publisher`, and a fenced, Redis-backed publication
authority with failover tests. (#587, #609, #629)

**Gap:**
- [x] Managed broadcast composition.
- [x] A replica-safe publication authority (one writer at a time, fenced).
- [x] Failover tests.

**Depends on:** durable orchestration contracts (for the shared authority).

**Decision (2026-12-12):** Mixed broadcasts compose the existing mixer with `attach_broadcast_publisher`, so a mix is one source to the publisher.

**Target:** done in 0.5.10.

---

## 5. Durable orchestration and app runtime

### Durable orchestration and recovery contracts (was #112)

**Goal:** optional, versioned storage contracts so Conversations and Sessions
can survive a process restart and be recovered.

**Exists (before 0.5.10):** a `ConversationStore` trait with `put`, `get`, `delete` and `list`.
`Config::conversation_store` is accepted but not used by the orchestrator.

**Shipped in 0.5.10:** `VersionedConversationStore` with compare-and-swap
writes, `recover_conversations` at start-up, and opt-in mirroring to the
configured store. (#615, #630)

**Gap:**
- [x] Revisions and atomic state transitions.
- [ ] Idempotency keys and recorded effects.
- [x] Recovery on start-up.
- [x] Wire the configured store into the orchestrator lifecycle.

**Depends on:** nothing.

**Decision (2026-12-12):** Revisions live in a new `#[non_exhaustive]` `ConversationRecord { conversation, revision }` with compare-and-swap methods on a `VersionedConversationStore` trait, since `Conversation` cannot take fields in 0.5.x. On start-up, Conversations are restored and Sessions that were live are marked failed; media is not revived.

**Target:** needs design.

### Resumable Conversation journal subscriptions (was #267)

**Goal:** authorized clients can follow a Conversation's activity from a cursor
and pick up where they left off after a reconnect.

**Exists (before 0.5.10):** process-local event broadcast; no durable journal.

**Shipped in 0.5.10:** `ConversationJournal` with an in-memory implementation:
read or subscribe from a cursor and continue without gaps or duplicates. It is
in-process and not durable. (#631)

**Gap:**
- [ ] A journal with cursors, snapshots and history.
- [ ] Live subscriptions with leases, expiry and membership checks.
- [ ] Cancel on peer close.

**Depends on:** durable orchestration contracts.

**Decision (2026-12-12):** A journal entry is a per-Conversation sequence number, kind and payload; the cursor is that sequence number. An in-process `ConversationJournal` trait with a memory implementation lands in 0.5.x; UCTP subscribe and resume messages need 0.6 wire types.

**Target:** 0.6 if ready, otherwise later, for the UCTP subscribe and resume
messages.

### Durable messaging connectors (was #268)

**Goal:** asynchronous messaging (SMS first) with a durable outbox, provider
receipts and reconciliation after a restart, in a Conversation that outlives
any voice Session.

**Exists:** nothing; a live `ConnectionAdapter` cannot express this.

**Gap:**
- [x] Decide whether this belongs in rvoip or in an application.
- [ ] If in scope: a new extension crate with outbox, submission claims, receipts
      and inbound messages, and restart reconciliation.

**Depends on:** durable orchestration contracts.

**Decision (2026-12-12):** Out of scope for rvoip: durable messaging connectors belong in applications, built on #112 and #267.

**Target:** needs design.

### `RvoipApp` multi-call runtime (was #108)

**Goal:** `rvoip::app` runs many calls at once, each with its own state, so it
can be embedded as a service.

**Exists:** drain, health and worker support. Each caller gets its own `Call`,
Conversation and Session, under a call limit, and all of it is released when the
call ends. The application handles a call in `on_call`, in that call's own task.

**Design:** [accepted](../crates/rvoip/docs/MULTI_CALL_DESIGN.md).

**Gap:**
- [x] Per-call state and ownership.
- [x] Per-call cleanup and the call limit.
- [x] `on_call`, and message handlers that cannot delay other calls.
- [x] Lossless lifecycle events, tenants and quotas.
- [x] User legs: `connect_user` (`connect_employee` in 0.6.0), timeouts and
  directory fixes.
- [x] Call routing, `adopt`, new events and shutdown.
- [x] Tests with 1,000 concurrent calls, on a test adapter.
- [ ] Many concurrent SIP calls in CI. The test with 1,000 bridged SIP calls is
  run by hand, because it needs a raised open-file limit.

**Depends on:** nothing.

**Target:** done in 0.6.0; the SIP test in CI later.

### `RvoipApp` routing, directory and assignment, and real UCTP start-up (was #113)

**Goal:** `rvoip::app` supports real routing and assignment beyond one
customer and one employee, and starts a real UCTP listener.

**Exists (before 0.6.0):** `Customer` and `Employee` roles,
`AssignmentPolicy::Fixed`, a static directory and a placeholder `UctpConfig`.

**Gap:**
- [x] Pluggable routing, directory and assignment: `CallRouter`, optional
  assignment and `UserDirectory`.
- [x] Real UCTP configuration and start-up: a WebSocket listener, TLS off
  loopback, and a role hook that makes a peer a user.
- [ ] Finish the neutral names in 0.7: rename `AppError::EmployeeBusy` and
  `EmployeeUnavailable`, `AppEventKind::EmployeeLeft`,
  `LegEndReason::EmployeeLeft` and the `assigned_employee` event fields, and
  remove the names deprecated in 0.6.1.

**Depends on:** `RvoipApp` multi-call runtime.

**Target:** done in 0.6.0; the last names in 0.7 (breaking).

### Remote `ConnectionAdapter` over UCTP (was #114)

**Goal:** split deployments, where public edges handle signaling and media and
workers run the calls, can treat a remote leg as a normal `ConnectionAdapter`.

**Exists (before 0.5.10):** the UCTP transports and staged adapter primitives.

**Shipped in 0.5.10:** opt-in mutual TLS on the QUIC, WebTransport and WebSocket
transports. (#628)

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

**Exists (before 0.5.10):** the extensions, with in-memory storage. LDAP has no TLS policy.

**Shipped in 0.5.10:** a shared SAML replay store in Redis, SCIM groups in
SQLite and PostgreSQL, and an LDAP TLS policy. WebAuthn credentials are shared
through users-core; its ceremonies need sticky routing. (#584, #585, #594, #598,
#599)

**Gap:**
- [x] Storage traits with persistent implementations for each extension.
- [x] A SAML replay store (can ship on its own).
- [x] An LDAP TLS policy (can ship on its own).
- [x] WebAuthn credential storage.

**Depends on:** nothing.

**Decision (2026-12-12):** SCIM groups get a store trait with SQLite and Postgres implementations in users-core. A Redis SAML replay store lives in `rvoip-redis` behind a feature. WebAuthn ceremonies stay single-node, with sticky routing documented; webauthn-rs state serialisation stays off.

**Target:** done in 0.5.10.

### Trusted-network authentication and strict Bearer parsing (was #118)

**Goal:** a first-class way to say "authenticated because it came from a
trusted network", and shared strict HTTP Bearer parsing helpers.

**Exists (before 0.5.10):** `PrincipalOwnershipKey`. `AuthenticationMethod` has no
trusted-network variant.

**Shipped in 0.5.10:** `parse_bearer_authorization` and
`ensure_principal_binding` in `rvoip-auth-core`. (#583)

**Gap:**
- [ ] A trusted-network `AuthenticationMethod` variant, with the matching CIDR.
- [x] A strict Bearer header parser and principal-binding helpers.

**Depends on:** nothing.

**Target:** 0.6 (breaking). `AuthenticationMethod` is an exhaustive enum.

---

## 7. Tooling

### `rvoip-testkit` (was #116)

**Goal:** one dev-only crate of reusable fakes and conformance tests, so
extension crates and applications test the same lifecycle rules.

**Exists (before 0.5.10):** many hand-written fake adapters and media streams across the test
trees; the Harness test-reference feature is the closest shared piece.

**Shipped in 0.5.10:** the unpublished `rvoip-testkit` crate: a fake
`ConnectionAdapter` and `MediaStream`, and conformance suites for the message,
Conversation and vCon stores. rvoip-core's tests use it. (#608, #619)

**Gap:**
- [ ] Fake `ConnectionAdapter`, `MediaStream`, signaling and store.
- [ ] Conformance suites for adapters, media, lifecycle and stores.
- [ ] Use it in at least one in-tree adapter's tests.

**Depends on:** nothing.

**Target:** 0.5.11 to publish the crate; later for the rest.

---

## 8. SIP endpoint for test and lab tools

### Typed SIP failure outcomes on `Endpoint` (was #368)

**Goal:** a SIP test tool can read why a call or request failed (the final
status, its reason, or the dispatch stage that failed) from the returned
error, without turning off redaction of addresses and headers.

**Exists (before 0.5.10):** `EndpointBuilder::trace_passthrough_for_development` turns
on a verbatim SIP trace for lab use. The final status of a rejected call is
available from the `CallFailedDetailed` event, and from 0.5.8 also from the
returned error: `SessionError::call_rejection()` gives a `CallRejection` with the
status code and its standard reason phrase, keeping the error text redacted.
Typed REGISTER dispatch reasons are planned for a 0.5.x patch (#567).

**Shipped in 0.5.10:** `SessionError::request_dispatch_reason()` gives a typed
reason and method for failed calls, out-of-dialog requests and in-dialog BYE,
REFER, INFO, UPDATE and NOTIFY. (#601, #633)

**Gap:**
- [x] Typed rejection variants on `SessionError`, for example a call rejected
      with its status, instead of redacted `Other` text read through
      `call_rejection()`. 0.6 adds `SessionError::CallRejected { rejection }`;
      a call that ended or was cancelled before the wait finished is still
      `Other`.
- [x] Typed dispatch reasons for every request, not only REGISTER, carried
      from sip-dialog without parsing message text.
- [x] Mark `SessionError` and sip-dialog's `ApiError` `#[non_exhaustive]` so
      later outcomes can be added without a breaking release (0.6).

**Depends on:** nothing.

**Target:** 0.6 (breaking). New variants on today's exhaustive error enums
are breaking changes.

### Per-packet RTP receive tap and send interceptor (was #369)

**Goal:** a test tool can see every RTP and RTCP packet of a call as it
arrives, and drop, delay, reorder or duplicate packets it sends, to measure
and deliberately degrade calls.

**Exists (before 0.5.10):** decoded-frame audio (`send_audio`, `subscribe_to_audio`),
aggregate `media_quality()`, and `rtp_diagnostics(true)` log lines.

**Shipped in 0.5.10:** per-call receive taps and send interceptors on plaintext
RTP, and the bounded `RtpTapRecorder`. They are off by default. RTCP is not
covered. (#613, #620)

**Gap:**
- [x] An opt-in receive tap per call: arrival time, SSRC, sequence number,
      timestamp, payload type, marker and length, with the raw bytes optional
      (before and after SRTP).
- [x] An opt-in send-side hook between packetisation and the socket, after
      sequence numbers are assigned, that can drop, delay, reorder or
      duplicate a packet.
- [x] Bounded queues and back-pressure, so a slow tap never stalls media, and
      no cost when the hooks are off.

**Depends on:** nothing.

**Decision (2026-12-12):** One tap per direction on plaintext RTP: after SRTP decryption on receive and before encryption on send, in the RTP session layer. It is opt-in through `Config`, held as an `Option` checked once per packet, so it costs nothing when off.

**Target:** done in 0.5.10 for RTP; RTCP later.

### Outbound SIP over WebSocket on `Endpoint` (was #370)

**Goal:** an `Endpoint` can register and place calls through a PBX's SIP
WebSocket listener, as browser softphones do (RFC 7118).

**Exists (before 0.5.10):** WebSocket connections in the transport crate on the server side,
and `send_raw_bytes`.

**Shipped in 0.5.10:** `Config::with_websocket_outbound` and
`EndpointBuilder::websocket_outbound`, with RFC 7118 `.invalid` Via and Contact
hosts and verified `wss://`. (#632, #644)

**Gap:**
- [x] `EndpointTransport` options for `ws://` and `wss://` outbound
      connections with the `sip` subprotocol.
- [x] Keep the connection, with keep-alives, for registration and dialogs.
- [x] Contact and Via per RFC 7118, and TLS verification as for `Tls`.
- [ ] Interop tests against Asterisk, FreeSWITCH and Kamailio WebSocket
      listeners.

Media stays plain RTP or SRTP; DTLS-SRTP and ICE are a separate question.

**Depends on:** nothing. Adding `EndpointTransport` variants is breaking
unless the enum becomes `#[non_exhaustive]` first.

**Decision (2026-12-12):** The `ws://` or `wss://` URL is an outbound proxy: the registrar and request URIs stay SIP URIs, the URL becomes the first route, and the pool key is the URL authority and path. It ships as an `EndpointBuilder` method with a client-only WebSocket transport, without a new `EndpointTransport` variant.

**Target:** later, for the interop tests.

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
| AI attachment modes and observer | #97 | AI runtime | 0.6 if ready, or 0.6.x |
| Graceful AI provider teardown on shutdown | #104 | AI runtime | later |
| Exactly-once Vapi call creation | #103 | AI runtime | needs design |
| AI Participant and provenance | #98 | AI runtime | 0.6 (breaking) |
| AI input events, including DTMF | #101 | AI runtime | 0.6 (breaking) |
| Attributed speech, transcript and tool-intent events | #270 | AI runtime | later |
| Same-participant Connection replacement | #79 | Session lifecycle | later |
| Different-participant handoff | #92 | Session lifecycle | later |
| Loss-observable recording and vCon | #99 | Session lifecycle | done (0.5.10) |
| Recording-to-vCon provenance | #87 | Session lifecycle | later / 0.6 |
| Quota reporting and process drain | #111 | Session lifecycle | done (0.5.10) |
| Bounded Session shutdown | #269 | Session lifecycle | 0.6 (breaking) |
| UCTP reconnect and grace | #83 | UCTP | later |
| UCTP call control and attended transfer | #84 | UCTP | later |
| UCTP mobile push | #89 | UCTP | later |
| UCTP application profile | #266 | UCTP | done (0.5.10) |
| `rvoip-client` UCTP surface | #96 | UCTP | later |
| `@rvoip` TypeScript packages | #106 | UCTP | later |
| Multi-publisher subscriber streams | #90 | Multi-party and media | done (0.5.10) |
| Multi-party SFU | #91 | Multi-party and media | later |
| RTCP across transcoding bridges | #109 | Multi-party and media | needs design |
| Managed broadcast and publication authority | #110 | Multi-party and media | done (0.5.10) |
| Durable orchestration contracts | #112 | Orchestration | needs design |
| Conversation journal subscriptions | #267 | Orchestration | 0.6 if ready, or later |
| Durable messaging connectors | #268 | Orchestration | out of scope |
| `RvoipApp` multi-call runtime | #108 | Orchestration | done (0.6.0) |
| `RvoipApp` routing and UCTP start-up | #113 | Orchestration | done (0.6.0) |
| Remote `ConnectionAdapter` over UCTP | #114 | Orchestration | needs design |
| Production identity storage | #94 | Identity and auth | done (0.5.10) |
| Trusted-network auth and Bearer parsing | #118 | Identity and auth | 0.6 (breaking) |
| `rvoip-testkit` | #116 | Tooling | 0.5.11 / later |
| Typed SIP failure outcomes on `Endpoint` | #368 | SIP endpoint | 0.6 (breaking) |
| Per-packet RTP tap and send interceptor | #369 | SIP endpoint | done (0.5.10) |
| Outbound SIP over WebSocket | #370 | SIP endpoint | later |
