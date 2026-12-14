# rvoip 0.5.10 Release Notes

<!-- hand-written:summary:start -->
rvoip 0.5.10 is a large additive patch. It adds graceful shutdown that drains Sessions, AI attachments and transcriptions; peer handoff with recordings that follow the participant to a new device; SIP over WebSocket toward an outbound proxy (RFC 7118); UCTP call control (hold, resume, transfer, session resume, keepalive, mutual TLS, mobile push and the `conversation-control/1` profile); and multi-party media work (per-subscriber tracks and layers, broadcast from a Connection or a conference mix). It also removes per-frame allocations from media routing, recording and fan-out, and fixes several recording, vCon and SAML replay issues. A few defaults change where the old behaviour was wrong or undocumented; read Compatibility before upgrading.

The workspace publishes all 49 public crates together; the Rust requirement is 1.95.
<!-- hand-written:summary:end -->

## Highlights

<!-- hand-written:highlights:start -->
- Graceful shutdown: `RvoipApp::drain_for_shutdown` and `Orchestrator::drain_sessions` end calls, stop recordings and drain AI and transcription work within a budget. `RvoipApp::drain` is unchanged.
- Peer handoff: `PeerHandoffStarted`/`PeerHandoffFailed` events, `commit_peer_handoff_with_disposition`, and recordings, transcriptions and listeners that move with a participant who changes device, with `RecordingParticipantProvenance` saying who each recording heard.
- SIP over WebSocket (RFC 7118) toward an outbound proxy with `Config::with_websocket_outbound`, using a stable `.invalid` Via and Contact host as the RFC describes. Off unless set.
- UCTP: hold, resume and transfer on the QUIC, WebTransport and WebSocket adapters; session-token resume; `auth.keepalive` with an optional idle check; opt-in mutual TLS; the `rvoip.push/1` and `conversation-control/1` profiles; `rvoip-client` call control over QUIC.
- Multi-party media: one WebRTC track per subscribed publisher, per-subscriber layer choice, and broadcast publishing from a Connection or a conference mix.
- Session recordings now cover Connections that join later, and `pause_recording` is strict. Lost recording, transcription and vCon output is reported as events.
- Hot paths: a single-sink bridge routes a frame with no allocation, recording sinks get a non-blocking fast path, and fan-out no longer allocates per subscriber lookup. New allocation-count tests hold these in place.
- Identity: shared SAML replay stores, durable SCIM groups, LDAP TLS policy, strict bearer parsing, and 503 (retryable) SCIM replies on store failures.
<!-- hand-written:highlights:end -->

Each change is listed under "Changes in this release" below.

## Release checks

This release uses `release-patch-smoke`: regular unit, integration, regression,
example, and doc tests; explicit direct ICE and TURN relay checks; formatting,
Clippy, feature-bundle builds, and package inventory checks. Final crate
archives are built and verified once by the protected publisher. Signed evidence binds
the complete selected gate set to the qualified source commit. See the
qualification record below and the GitHub release attachments for commands,
results, and fresh/reused evidence.

## Performance evaluation

**NOT RUN for 0.5.10.** The shorter path intentionally omits benchmarks, load,
long-running soak/fuzz campaigns, and extended external interoperability jobs.
The 0.5.0 benchmark reports remain historical evidence for their recorded
commits and environments; they are not a new performance measurement of 0.5.10.
General-user 10,000 CPS full-media capability remains outside this release's
claims.

## Interoperability

The extended Asterisk, FreeSWITCH, Jambonz OSS, Kamailio, OpenSIPS, and SIPp
release matrix was not repeated by this patch profile. Regular automated
integration tests remain included. Use the full release profile when that
extended qualification is required.

For context, the [published 0.5.0 notes](https://github.com/eisenzopf/rvoip/blob/v0.5.0/docs/release/RELEASE_NOTES_NEXT.md)
describe the Jambonz OSS 0.9.15 profile: `Endpoint`, `StreamPeer`, and
`CallbackPeer` over UDP, PCMU/PCMA audio, DTMF, CANCEL, and transfer. Its
exclusions include G.729, AMR, TLS/SRTP, WebRTC, and PSTN. Those boundaries
remain historical; this patch does not claim a fresh execution or expand
them. The transfer `Referred-By` header remains optional.

## Compatibility

<!-- hand-written:compatibility:start -->
0.5.10 is source-compatible with 0.5.9: every API change is additive (new methods, new `#[non_exhaustive]` types and variants, and trait methods with defaults). New capabilities are off by default unless noted below.

These defaults change:

- UCTP hold: a peer that sends `connection.update` `action: "hold"` now stops receiving server media until it sends `resume`; before, the update was acknowledged and media kept flowing. (#611)
- UCTP `auth.keepalive` with a missing or stale session token is answered with `401 auth/invalid-session-token`; before, it was dropped silently. (#614)
- The UCTP coordinator handles `session.reject` for an unanswered Session (ending it with reason `rejected`) instead of dropping it. (#612)
- `rvoip-vapi`: a call that Vapi ends with a provider-side failure reason now resolves to `AgentFailed(ProviderError)`, and a silence or maximum-duration end to `AgentFailed(Timeout)`, instead of `AgentEnded`. (#582)
- When a peer handoff commits to the same participant on a new device, recordings, transcriptions and listeners on the source Connection move to the new one; before, they stopped when the source ended. (#624)
- Session recordings now cover Connections that join after the recording starts and keep running when a member hangs up, as documented. `pause_recording` now waits (up to 3 seconds) for in-progress writes and drops queued frames, so nothing reaches the sink after it returns. (#605)
- A Session that ends because its last Connection left now finalizes its vCon (`VconReady`, then `RecordingVconLinked`) as `end_session` does. (#588)
- `rvoip-scim` answers `/Users` and `/Groups` store failures with `503` instead of `400`. (#618, #647)
<!-- hand-written:compatibility:end -->

Applications upgrading from 0.4.x must also follow the breaking-change
migrations in the historical 0.5.0 changelog.

<!-- generated:changes:start -->
## Changes in this release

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
<!-- generated:changes:end -->

<!-- generated:qualification:start -->
## Qualification record

Candidate `3c74310b6df97c351cdd640fd6d586c6804bf928` passed `77` gates in the protected `release-patch-smoke` [workflow run](https://github.com/eisenzopf/rvoip/actions/runs/49325805410): workspace crate tests, integration and regression tests, standalone examples, doc tests, direct ICE and TURN relay regressions, and package inventory checks. Benchmarks, load/soak tests, long fuzz campaigns, and external interoperability qualification were intentionally not run. This is reduced patch qualification.

The `0.5.10` version-bump commit must pass the same profile, bound to its exact commit, before protected publication. Reused receipts require matching inputs; the release archives include the accepted-gate ledger and explicit NOT RUN performance report.
<!-- generated:qualification:end -->
