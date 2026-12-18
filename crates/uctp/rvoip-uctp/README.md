# rvoip-uctp

> ⚠️ **Experimental surface** (unified `0.4.x` release) — API-unstable; expect breaking changes before `1.0`.

UCTP (Universal Conversation Transport Protocol) — envelopes, state machine, capability negotiation, and substrate helpers shared by rvoip-quic, rvoip-webtransport, and rvoip-websocket

Part of the [**rvoip**](https://github.com/eisenzopf/rvoip) workspace (the "rvoip 3"
unified real-time-communications stack). Published so the
[`rvoip`](https://crates.io/crates/rvoip) facade can expose it behind the `uctp`
feature — see the [workspace README](https://github.com/eisenzopf/rvoip) and
`docs/INTERFACE_DESIGN.md` for how it fits into the architecture.

## Compatibility and media framing

`rvoip_uctp::UCTP_COMPATIBILITY` is the authoritative, serializable
compatibility descriptor for diagnostics. It reports the exact crate release,
accepted envelope and datagram versions, raw-QUIC and WebTransport ALPNs, and
the media profile. Crate semver is deliberately separate from wire versions.

QUIC and WebTransport media use an eight-byte UCTP header followed by one
complete RTP packet. New adapters should use `RtpDatagram`,
`pack_rtp_datagram`, and `unpack_rtp_datagram`; these APIs generate or validate
the RTP header and cannot accidentally emit codec payload bytes alone. The raw
`MediaDatagram` helpers remain hidden compatibility APIs for the alpha adapter
line.

Applications that need packet-loss, reorder, SSRC-restart, talkspurt, or RTP
header-extension input can use `observe_rtp_datagram` directly, or configure a
QUIC/WebTransport adapter's bounded RTP ingress receiver. Each
`RtpIngressObservation` retains the complete validated packet and its
authenticated core route before `MediaFrame` normalization. Padding remains
observable as a byte count but is never included in the codec payload.

Normal `RtpDatagram` packing represents a new RTP hop and deliberately emits
`marker=false`, no CSRCs or header extensions, and no padding. Exact packet
identity is preserved only by the explicit `pack_observed_rtp_datagram` API;
bridges should not copy hop-specific metadata blindly.

For packet-capture conformance runs, set `SSLKEYLOGFILE` and explicitly call
`enable_server_key_log_from_env` / `enable_client_key_log_from_env` on the
rustls configurations before constructing the quinn endpoints. The helpers do
nothing unless both conditions are met; rvoip never turns traffic-secret
logging on implicitly. Supply that key log to Wireshark or tshark when
inspecting the encrypted QUIC capture. The checked-in
`tests/fixtures/uctp_full_rtp.pcap.hex` fixture separately pins the decrypted
application-datagram bytes used by the automated conformance suite.

## Authenticated resource and Stream binding

`PeerResourceBindings` maps peer-controlled wire Session/Connection IDs to
canonical application resources through a `SessionBindingResolver`. It checks
principal expiry on cached as well as new bindings, prevents ownership changes
during refresh, permits sibling wire Connections to share one core leg only
inside the same wire Session, and rejects cross-Session aliasing. The
`BoundSubscriptionHandler` removes unreachable wire mappings before exact
registry cleanup. Publisher teardown includes the expected publisher
Connection, so it cannot delete a same-named replacement.

QUIC and WebTransport install that same binding authority directly on the
`UctpCoordinator` before ingress starts. Initial authentication and refresh
update it before peer auth state changes, and `session.invite` resolution must
succeed before a Session machine, timer, or `InboundInvite` event is created.
The substrate event pump repeats authentication and lookup idempotently only
to construct its core Route.

QUIC and WebTransport enable the coordinator's external `BindMediaStreams`
event. The adapter must return an all-or-nothing vector containing one unique,
nonzero peer-global ID per negotiated Stream. The coordinator validates the
entire batch before reserving IDs and emits no `stream.opened` on failure;
another `connection.ready` may retry. Announced IDs are not reused during the
physical peer lifetime.

## Conversation dispatch

`conversation_ops::consume_conversation_event` fulfils `conversation.create`,
`conversation.list`, and `conversation.close` envelopes against the
`rvoip_core::Orchestrator`. Substrate adapters (QUIC, WebTransport, WebSocket)
call it from their coordinator event loop so those oneshots are never dropped;
any other event is returned for the adapter to map. Replies are the typed
`ConversationOpenedReply`, `ConversationListReply`, and
`ConversationClosedReply` in `state::events`.

Conversation operations are scoped to the peer that created them. The adapter
passes the peer's authenticated principal in a `ConversationRequester`.
`conversation.create` stamps the Conversation with the principal's tenant
(a different `tenant_id` is answered `403 auth tenant-mismatch`) and records
the principal as its owner. `conversation.list` returns only the peer's own
Conversations; `conversation.close`, and a `conversation.create` naming an
existing `cid`, work only on them, and any other `cid` is answered
`404 not-found unknown-cid`. `set_conversation_visibility` with
`ConversationVisibility::Tenant` widens this to Conversations created by any
principal of the same issuer and tenant. Conversations an application opens
itself through the Orchestrator belong to no peer; a create hook that picks
such a `cid` marks it with `ConversationRequester::with_app_chosen_cid` so the
peer can join it.

`conversation.close` hangs up the Conversation's calls, all at once and for at
most 3 s (or `Config::session_end_timeout`, if that is shorter). It runs in its
own task, so a call that is slow to hang up does not hold up the peer's other
events, and `conversation.closed` is sent once the Conversation is closed.

## Features

- `dev-dangerous` — disables client-side certificate verification. For tests
  and demos only; never enable in production builds.

## License

Licensed under the MIT License — see [LICENSE](https://github.com/eisenzopf/rvoip/blob/main/LICENSE).

## Opt-in application command profiles

A host can implement `application::ApplicationHandler` to expose its command
profile through the existing UCTP envelope. The wire behaviour is specified in
[`docs/CONVERSATION_PROTOCOL.md` §17](https://github.com/eisenzopf/rvoip/blob/main/docs/CONVERSATION_PROTOCOL.md#17-application-command-profiles),
with shared Rust/JavaScript vectors in `tests/vectors/application_profile/`.
The standard profile `conversation-control/1` (§18) has typed payloads and
request rules in `payloads::conversation_control` (`PROFILE`, `parse_request`).
It is served only when a host installs a handler for it. Install it on the coordinator before
connecting ingress. The WebSocket and QUIC adapters provide
`UctpWsConfig::with_application_handler` and
`UctpQuicConfig::with_application_handler` and install the handler for each peer.
The profile name is advertised in `auth.challenge.server_capabilities.application_profiles`;
clients opt in with an explicit string `payload.profile`. Only one handler is
installed per coordinator in this experimental API.

Profile commands pass the coordinator's version, signature, authentication,
resource-authorization and handler-scope gates before dispatch. The default
required scope is `uctp:conversation-control`. The handler receives the complete
request, authenticated principal, bounded peer output channel and cancellation
token. Replies are correlated to the request and inherit omitted Conversation,
Session and Connection IDs. With a handler installed, unknown profiles return an
explicit capability error; profile-free envelopes keep their existing dispatch
path. Without a handler the profile branch never runs, so a `payload.profile`
field is ordinary data and the envelope is dispatched exactly as before.

Handlers run inline on the peer's signaling driver, so each `handle`/`replay`
call is bounded by `UctpCoordinatorCaps::application_handler_timeout` (default
`APPLICATION_HANDLER_TIMEOUT`, 5 s). On expiry the handler future is dropped and
the peer receives `error 504 transient/application-handler-timeout`; spawn
long-running work and report it through the bounded output channel instead.

The host must authorize Conversation membership and every referenced recipient
or resource before effects, validate its profile's command schema, and persist
idempotency across reconnects. The coordinator's bounded peer replay cache calls
`replay` rather than executing `handle` twice; it is not a durable idempotency
store. A replay implementation must compare stored command content and may only
retrieve an existing outcome. The default replay implementation rejects duplicates.
Observer work should use the cancellation token and bounded channel without
blocking media. This hook does not standardize a travel workflow or add a new
wire version; WebTransport adapter configuration is not added here.

`UctpWsAdapter::inbound_context` exposes peer-selected Conversation/Session/medium
hints only to the authenticated route owner. These hints are not proof of
Conversation membership; the host must authorize admission separately.
