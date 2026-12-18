# Universal Conversation Transport Protocol (UCTP) — v0 specification

**Status:** v0 working draft. This is the **wire/SDK protocol** that implements the conceptual model defined in `voip-3-conversation-model.md`. Best-effort first pass; will iterate.

**Companion documents:**
- `voip-3-conversation-model.md` — the conceptual model (Conversation / Session / Message / Participant / Connection / Stream). Source of truth for terminology. **Not modified by this document.**
- `INTERFACE_DESIGN.md` — the rvoip Rust library that implements UCTP server-side and bridges to SIP / WebRTC.
- `PRD.md` — scope and product role of the rvoip library.

---

## 1. What UCTP is, what it isn't

The Universal Conversation Transport Protocol is a **substrate-agnostic application protocol** for real-time voice, video, and messaging engagements. It speaks the voip-3 nouns directly on the wire: a UCTP message refers to a `Conversation`, a `Session`, a `Connection`, a `Stream`, a `Message`, or a `Participant`, by ID and by intent.

UCTP runs over multiple substrates:

| Substrate | Role | Notes |
|---|---|---|
| **QUIC** | preferred for native apps, embedded devices, server-server | bidirectional streams carry UCTP envelopes; datagrams carry media |
| **WebTransport** | preferred for browsers and modern mobile WebViews | bidi streams carry UCTP envelopes; WT datagrams carry media |
| **WebSocket** | fallback for older browsers and constrained networks | UCTP envelopes as text frames; media via co-negotiated WebRTC PeerConnection |
| **(SIP / WebRTC)** | **not substrates** — interop boundaries | Gatewayed at the rvoip server boundary; never tunneled |

UCTP is what apps speak. SIP and WebRTC are what other systems speak, and a UCTP-speaking server (rvoip-based or otherwise) translates between UCTP and those protocols at the gateway boundary. **UCTP-over-SIP and UCTP-over-WebRTC are explicitly not supported** — that direction would be tunneling, which loses the per-protocol semantics that make SIP and WebRTC useful in their own right.

UCTP is similar in shape to:
- Matrix Client-Server API (substrate-agnostic, JSON-over-anything, durable Conversations)
- IETF MoQ (transport-agnostic media)
- WebRTC signaling protocols (capability negotiation, offer/answer)

UCTP is **not** similar to:
- SIP (which conflates signaling with session identity and uses dialogs as the unit of orchestration)
- IRC / XMPP (which model rooms and presence at the protocol level rather than as application concerns)

### 1.1 Layering

```
Application (mobile app, web app, desktop app, embedded device, AI agent)
   │
   │ uses an SDK that speaks UCTP
   ▼
Universal Conversation Transport Protocol — voip-3 nouns on the wire
   │
   │ travels over a substrate
   ▼
Substrate (QUIC | WebTransport | WebSocket)
   │
   ▼
Network
```

A UCTP-speaking server (Thelve, the canonical example) terminates UCTP from clients, terminates SIP from PSTN/SBCs, terminates WebRTC from third-party widgets, and bridges between them at the Session level. From a client's perspective there is only UCTP; the server does the mapping.

---

## 2. Design principles

1. **One protocol, many substrates.** The same UCTP envelope is valid over QUIC, WebTransport, or WebSocket. Substrates differ only in framing rules (§4).
2. **voip-3 nouns are first-class.** Every envelope identifies which Conversation / Session / Connection / Stream / Message / Participant it concerns.
3. **Signaling and media are separate.** Signaling is reliable and ordered (streams). Media is unreliable and unordered (datagrams). Never mix.
4. **JSON-first; binary later.** v0 uses JSON envelopes for human readability and tooling. A binary encoding (CBOR or a custom format) is reserved for v1 once the schema is stable.
5. **Capabilities, not assumptions.** Endpoints advertise what they can do; the Session negotiates the intersection. No protocol-level assumption that everyone supports Opus, H.264, etc.
6. **Forward compatibility.** Unknown envelope types and unknown payload fields are silently ignored by old endpoints. Required new behavior is gated on a capability flag.
7. **Idempotency where it matters.** Lifecycle transitions (`session.end`, `connection.end`, `message.send`) can be retried with the same envelope ID without side effects.
8. **Servers can speak both directions.** UCTP is symmetric — a server can send a session.start to a client just as a client can to a server. Telephony's caller/callee asymmetry is a property of the Participant role, not the protocol.
9. **Multi-party is first-class.** A Session is N-Participant by design (not 2-Participant with optional fan-out). N=2 is a degenerate case. Multi-party media routing is server-side; SFU/MCU machinery may be used internally but is not exposed at the UCTP wire (see §7.7).

---

## 3. Wire format — envelopes

Every UCTP message is a JSON envelope with a fixed top-level shape:

```json
{
  "v": 1,
  "type": "session.start",
  "id": "01HXYZ...ULID",
  "ts": "2026-05-09T18:23:11.412Z",
  "cid": "conv_01HXYZ...",
  "sid": "sess_01HXYZ...",
  "connid": null,
  "in_reply_to": null,
  "payload": { ... }
}
```

| Field | Type | Required | Notes |
|---|---|---|---|
| `v` | integer | yes | Protocol version. v0 = 1. |
| `type` | string | yes | Dotted message type, e.g. `session.start`, `message.send`. See §6 for the catalog. |
| `id` | ULID | yes | Globally unique envelope ID. Used for idempotency and correlation. |
| `ts` | ISO-8601 UTC | yes | Sender's clock. Receivers do not trust this for ordering — only for display/diagnostics. |
| `cid` | string \| null | conditional | Conversation ID. Required for any envelope tied to a Conversation. Null only for connection-level envelopes (auth, keepalive). |
| `sid` | string \| null | conditional | Session ID. Required for envelopes scoped to a Session. |
| `connid` | string \| null | conditional | Connection ID. Required for envelopes scoped to a specific Connection within a Session. |
| `in_reply_to` | ULID \| null | optional | Envelope ID being responded to. Used for request/response correlation. |
| `payload` | object | yes | Type-specific body. May be `{}` for envelopes that carry only routing fields. |

### 3.1 ID format

All IDs are ULIDs (RFC-flavor; 26 chars Crockford base32). Prefixes are conventions to aid debugging:

- `conv_` — Conversation
- `sess_` — Session
- `conn_` — Connection
- `strm_` — Stream
- `msg_`  — Message
- `part_` — Participant
- `id_`   — Identity (local to this server)
- `f_`    — Identity sourced from a federated peer server (see §13)
- `dev_`  — Device

Prefixes are advisory; receivers must not depend on them for routing logic. The `id_` / `f_` distinction is the one exception: a server MUST NOT silently treat a federated `f_` Identity as if it were locally homed.

### 3.2 Reserved fields

Unknown top-level fields are ignored. Unknown payload fields are ignored. This is the forward-compatibility seam.

### 3.3 Binary encoding (deferred)

A binary encoding is planned for v1. Likely candidates: CBOR (general-purpose, schema-flexible) or a hand-rolled wire format if profiling shows CBOR overhead is significant. The schema in this document defines the abstract envelope; encoding is an implementation choice.

---

## 4. Substrate framing

QUIC and WebTransport always run over TLS; WebSocket runs over TLS (`wss://`) except where a deployment accepts plain `ws://`, which belongs only on a trusted local link. A server may also require mutual TLS, with a client certificate verified during the handshake; this suits server-to-server links such as an edge talking to a worker. A connection without an acceptable client certificate is refused before any UCTP envelope is exchanged, and plain `ws://` is refused outright. The client certificate gates the transport only: it is not bound to the principal that authenticates over it, so bearer authentication (§5) still applies on top and decides who the peer is.

### 4.1 QUIC (native apps, embedded, server-server)

- **Signaling:** one bidirectional stream per logical UCTP channel. Each envelope is length-prefixed (4-byte big-endian uint32 followed by JSON bytes). Multiple envelopes per stream are allowed.
- **Media:** QUIC datagrams. One datagram per RTP packet. Datagrams carry standard RTP headers preceded by an 8-byte UCTP datagram header (version, flags, `stream_local_id`, and datagram sequence). See §10.
- **Connection migration:** QUIC's native connection migration is supported; the UCTP-level Connection ID is invariant across QUIC migration events.
- **Multiple Streams over one QUIC connection:** allowed. The UCTP `Connection` is decoupled from the QUIC connection — one QUIC connection can carry several UCTP `Connection`s (e.g., for a Participant with multiple Devices on the same physical link, though that's unusual).

### 4.2 WebTransport (browsers, modern mobile)

- **Signaling:** one bidirectional WT stream per logical UCTP channel; same length-prefixed framing as QUIC.
- **Media:** WT datagrams; same shape as QUIC datagrams.
- **Connection lifetime:** tied to the WT session; reconnection requires a fresh UCTP `auth` exchange (§5).

### 4.3 WebSocket (fallback)

- **Signaling:** each WebSocket text frame contains exactly one JSON envelope.
- **Media:** WebSocket cannot carry low-latency unreliable media efficiently. UCTP over WebSocket negotiates a **co-located WebRTC PeerConnection** for media: signaling stays on WebSocket; media flows over a WebRTC `RTCPeerConnection` that is signaled via UCTP envelopes (§7.4) but uses WebRTC's own DTLS-SRTP transport. From the application's perspective this is still "UCTP" — the SDK hides the dual-transport detail.
- **Why this hybrid:** WebSocket-over-TCP head-of-line blocking is fatal for real-time audio. Browsers without WebTransport must still get usable media, so we use the substrate they already have.

### 4.4 SIP and WebRTC are NOT substrates

UCTP does not run over SIP and does not run over WebRTC. When a UCTP server interconnects with a SIP endpoint or a WebRTC peer, the server **gateways** at the Session level: a SIP `Dialog` becomes one `Connection` in a UCTP `Session`; a WebRTC `RTCPeerConnection` becomes one `Connection`. The gateway translates SIP/WebRTC events into UCTP envelopes for UCTP-speaking participants in the same Session and vice versa. This is interop, not tunneling.

---

## 5. Identity, authentication, and reachability

### 5.1 Lifecycle

```
client opens substrate transport
   │
   ▼
client sends {type:"auth.hello"}              ── advertises device + capabilities
   │
server replies {type:"auth.challenge"}        ── nonce, accepted methods
   │
client sends {type:"auth.response"}           ── credential proof
   │
server replies {type:"auth.session"}          ── session token + reachability state
   │
client periodically {type:"auth.keepalive"}   ── refreshes reachability
   │
client sends {type:"auth.bye"}                ── graceful logout
```

### 5.2 Envelopes

#### `auth.hello` (client → server)
```json
{
  "type": "auth.hello",
  "id": "01HXYZ...",
  "ts": "...",
  "cid": null,
  "payload": {
    "device": {
      "id": "dev_01HXYZ...",
      "kind": "mobile" | "web" | "desktop" | "embedded" | "server",
      "platform": "ios" | "android" | "browser-chrome-122" | "linux-x86_64" | ...,
      "sdk_version": "rvoip-client/0.1.0"
    },
    "auth_methods": ["bearer", "oauth2", "passkey", "sip-digest"],
    "capabilities": { /* CapabilityDescriptor — see §8 */ }
  }
}
```

#### `auth.challenge` (server → client)
```json
{
  "type": "auth.challenge",
  "in_reply_to": "<auth.hello.id>",
  "payload": {
    "nonce": "...",
    "accepted_methods": ["bearer", "oauth2"],
    "server_capabilities": { /* CapabilityDescriptor */ }
  }
}
```

#### `auth.response` (client → server)
```json
{
  "type": "auth.response",
  "in_reply_to": "<auth.challenge.id>",
  "payload": {
    "method": "bearer",
    "credential": "<bearer token>" | "<signed challenge>" | ...
  }
}
```

#### `auth.session` (server → client)
```json
{
  "type": "auth.session",
  "in_reply_to": "<auth.response.id>",
  "payload": {
    "identity_id": "id_01HXYZ...",
    "participant_id": "part_01HXYZ...",
    "session_token": "...",          // opaque server-issued token; used for reconnect
    "expires_at": "...",
    "assurance": "identified",       // IdentityAssurance level (§5.6)
    "reachability": [ /* ReachabilityHint[] — see §5.3 */ ]
  }
}
```

#### `auth.keepalive` (client → server, periodic)
```json
{
  "type": "auth.keepalive",
  "payload": { "session_token": "..." }
}
```

`session_token` must be the token from the latest `auth.session` (a new one replaces the old after `auth.refresh`). The server acknowledges a valid keepalive with `ack` (`in_reply_to` the keepalive) and answers a wrong or missing token with `error 401 auth/invalid-session-token`. Any authenticated envelope also counts as a sign of life; a server may report a peer it has not heard from within its idle timeout as unreachable without closing the transport.

#### Session resume (client → server)
A client that lost its transport reconnects and answers `auth.challenge` with `auth.response { "method": "session-resume", "credential": "<session_token>" }`, using the token from its latest `auth.session`. If the server recorded that token, it restores the principal the token was issued to and replies with a new `auth.session` carrying a fresh `session_token`. Each token resumes at most once. A token replaced by `auth.refresh`, or ended by `auth.bye` or a deliberate server close, no longer resumes; a transport that merely drops keeps its token. Resume does not re-validate the original credential, so a credential revoked at its issuer can still resume until the session token's `expires_at`. An unknown, spent or expired token gets `error 401 auth/invalid-session-token`; a server that does not support resume answers `error 401 auth/session-resume-not-configured`, and the client falls back to its original credential. Resume restores authentication only: Sessions are reattached according to the §7.3 grace window.

#### `auth.bye` (either direction)
```json
{
  "type": "auth.bye",
  "payload": { "reason": "user-logout" | "session-expired" | "server-shutdown" }
}
```

### 5.3 ReachabilityHint

Once authenticated, the client knows what addresses it can be reached on (for inbound Sessions). The server tells the client its current reachability state, which the client may pin or extend.

```json
{
  "transport": "quic" | "webtransport" | "websocket" | "sip" | "webrtc",
  "address": "cp.example.com:4433" | "sip:alice@example.com" | "...",
  "expires_at": "...",
  "priority": 100,                     // lower = preferred
  "device_id": "dev_01HXYZ..."
}
```

A single Identity may have multiple Devices, each with one or more Reachability hints across substrates. A server uses these to decide where to deliver an inbound `session.invite` for that Identity.

### 5.4 Auth methods supported in v0

| Method | Use case | Status |
|---|---|---|
| `bearer` | Plain bearer token for legacy / dev clients | Supported |
| `oauth2-dpop` | OAuth 2.1 access token + DPoP proof (RFC 9449) — production default | Supported |
| `oidc` | OIDC ID token, optionally bound to a key via `openid-key-binding` | Supported |
| `passkey` | WebAuthn / FIDO2 challenge-response with device key | Supported |
| `sip-digest` | Preserves SIP-world auth for hybrid deployments | Supported (legacy) |
| `aauth` | Hardt's [agent auth protocol](https://aauth.dev) (`draft-hardt-oauth-aauth-protocol`) — per-agent keypair, RFC 9421 HTTP Message Signatures, no bearer tokens, identity gradient native | **Experimental** in v0 |

The auth method list is extensible; new methods can be added in v1+ without protocol changes.

### 5.5 Per-request signing (RFC 9421)

Substrates that carry HTTP-shaped requests (UCTP-over-WebTransport, UCTP-over-WebSocket, UCTP-over-QUIC-h3) MAY add per-request [RFC 9421 HTTP Message Signatures](https://datatracker.ietf.org/doc/rfc9421/) to envelopes. The headers used are:

| Header | RFC | Purpose |
|---|---|---|
| `Signature` | 9421 | The signature value over the covered components |
| `Signature-Input` | 9421 | Names of the covered components and signature parameters |
| `Signature-Key` | Hardt sister draft | Public JWK identifying the agent that signed the request |
| `Signature-Agent` | Hardt sister draft | Public JWK of the delegating agent / user-side key, when delegation is in play |

A server that receives a signed envelope verifies the signature against the registered signing keys for the Identity claimed in `auth.session.payload.identity_id` and updates the Connection's `IdentityAssurance` accordingly. Servers MAY require signed requests for any envelope that crosses an assurance threshold (e.g., `session.invite` to a UserAuthorized-required Session).

#### 5.5.1 Inline envelope signatures

For non-HTTP substrates (QUIC datagrams, raw WS frames) the RFC 9421 headers can't ride alongside the envelope, so v0.x defines an **inline** signature shape that carries the same information inside the envelope itself:

```json
{
  "v": 1,
  "type": "session.invite",
  "id": "env_...",
  "ts": "<iso-ts>",
  "cid": "conv_...",
  "sid": "sess_...",
  "payload": { ... },
  "signature": {
    "keyid": "key:agent-7:2026",
    "alg": "EdDSA",
    "sig": "<base64url-no-pad>"
  }
}
```

**Covered components.** The signature is computed over the JSON Canonical Form (RFC 8785) of the envelope **with the `signature` field omitted**. Concretely, the verifier:

1. Parses the envelope.
2. Clones it and removes the `signature` field from the clone.
3. Serializes the clone using JCS (sorted keys, no insignificant whitespace, escapes per RFC 8785).
4. Verifies `signature.sig` over the byte sequence from step 3 using the public key resolved via `signature.keyid`.

The serialized base therefore includes the full set of envelope fields: `v`, `type`, `id`, `ts`, `cid`, `sid`, `connid`, `in_reply_to`, and `payload`. Optional fields (e.g. `sid` on connection-level envelopes) participate only when present — JCS omits absent keys.

**Algorithm support.** Verifiers MUST support `EdDSA` (Ed25519). They SHOULD also support `ES256` (ECDSA P-256) and MAY support `PS256` / `RS256`. The `signature.alg` field uses the JWA names from RFC 7518.

**Replay protection.** Verifiers MUST cache `envelope.id` for at least the duration of `Connection.session.lifetime`, with a default cache TTL of 5 minutes. A signed envelope whose `id` is already in the cache MUST be rejected with `error 401-1 invalid-signature` and a `reason` of `replay-detected`. Verifiers MUST also reject envelopes whose `ts` is older than the cache TTL.

**Failure modes:**

| Condition | Response |
|---|---|
| `signature.sig` doesn't verify against the resolved key | `error 401-1 invalid-signature` |
| `signature.keyid` doesn't resolve to a known public key | `error 401-1 invalid-signature` (do not leak which) |
| `signature.alg` not in verifier's supported set | `error 401-1 invalid-signature` |
| `envelope.id` already seen | `error 401-1 invalid-signature` reason=`replay-detected` |
| `envelope.ts` older than cache TTL | `error 401-1 invalid-signature` reason=`stale-timestamp` |
| Required-signed envelope arrives without `signature` field | `error 401-1 invalid-signature` reason=`signature-required` |

Whether a given envelope type requires a signature is policy: by default no envelopes do, but a deployment MAY configure the verifier to require signatures on (for example) every envelope whose `sid` references a Session at `user-authorized` assurance.

#### 5.5.2 rvoip secure coordinator profile

Production rvoip coordinators apply the same security gate to commands and correlated replies before either reaches an application waiter: protocol version, bounded identifier validation, configured RFC 9421 verification, authenticated-principal expiry, command scope, replay protection, then Session/Connection ownership. A reply with a mismatched type, `sid`, or `connid` cannot consume another route's waiter.

- Envelope and correlation IDs are limited to 128 bytes of URI-unreserved ASCII. `env_<uuid>` is canonical, but bounded ULIDs and application-defined IDs remain valid.
- Replay caches default to five minutes and are bounded. Pre-authentication `auth.hello`/`auth.response` use a separate eight-entry cache; security-cleared authenticated traffic uses the normal bounded cache.
- Default scopes are `uctp:session` for call/Connection control, `uctp:data` for DTMF and `message.send`, and `uctp:subscribe` for subscribe/unsubscribe. The explicit `legacy_permissive` coordinator profile disables these checks for trusted development only.
- Payload identity fields such as `session.invite.from` and `connection.offer.by_participant` are assertions, not authority. The coordinator derives and canonicalizes ownership from the retained `AuthenticatedPrincipal`.
- Secure defaults cap one peer at 32 Sessions, 64 Connections, and 16 cumulative opened Streams per Connection. Reoffers cannot reset the Stream budget.
- A substrate peer must authenticate within 10 seconds. Principal expiry, signaling EOF, coordinator backpressure cancellation, or any peer-pump exit drains the coordinator and cancels sibling signaling/media tasks. QUIC and WebTransport media readers and writers share that lifecycle.

Raw QUIC, WebTransport, and WebSocket use this same coordinator profile. Deployments that change a limit or scope policy should expose the effective values in diagnostics.

### 5.6 IdentityAssurance gradient

Every authenticated Connection has an `IdentityAssurance` value, returned in `auth.session.payload.assurance`. The gradient is:

| Level | Meaning |
|---|---|
| `anonymous` | No identity claimed |
| `pseudonymous` | Ephemeral keypair the peer can re-prove ownership of, not bound to a durable Identity |
| `identified` | Durable Identity authenticated; no specific authorization granted yet |
| `task-scoped` | Identity + delegation: this token may take this specific action on this specific resource, expiring at a known time |
| `user-authorized` | Identity acts on behalf of a user with declared scopes; highest level |

Servers may require a minimum level for a Session via `identity_assurance_required` in the CapabilityDescriptor (see §8). Connections below the minimum are rejected with `403 forbidden-for-assurance-level` (§11).

### 5.7 Identity vs Participant vs Device

Per voip-3:
- **Identity** is the durable real-world entity (`id_*`).
- **Device** is a physical or software endpoint (`dev_*`).
- **Participant** is an Identity's appearance in a specific Conversation, with a `kind` (human/ai/system/external) and `role` (customer/agent/supervisor/observer/...).

Authentication binds (Identity, Device) to a session_token. When that authenticated client joins a Conversation, a Participant is created (or an existing one is rebound to the new Connection).

### 5.8 Identity envelopes

Three envelopes manage assurance changes after the initial `auth.session`. They cover the case where a client needs to step up from one assurance level to another mid-Session — for example, joining a Session whose `identity_assurance_required` exceeds its current `identity_assurance_offered`.

#### `identity.assurance-changed` (S→C)
Emitted when a Connection's `IdentityAssurance` is updated — typically because step-up auth completed, a delegation expired, or a signing key was revoked.

```json
{
  "type": "identity.assurance-changed",
  "connid": "conn_...",
  "payload": {
    "identity_id": "id_...",
    "previous_assurance": "pseudonymous",
    "new_assurance": "identified",
    "reason": "step-up-passkey-completed" | "delegation-expired" | "key-revoked" | "...",
    "changed_at": "..."
  }
}
```

#### `identity.step-up-request` (S→C)
The server requests the client to present higher-assurance credentials. Triggered when the client sends an envelope that requires assurance above its current level (e.g., `session.invite` to a Session with `identity_assurance_required: user-authorized` from a Connection at `identified`).

```json
{
  "type": "identity.step-up-request",
  "connid": "conn_...",
  "payload": {
    "required_assurance": "task-scoped" | "user-authorized",
    "accepted_methods": ["passkey", "oauth2-dpop", "aauth"],
    "nonce": "...",
    "reason": "session-requires-higher-assurance" | "tenant-policy" | "...",
    "context": {
      "blocked_envelope_id": "<id of the envelope that triggered the request>"
    }
  }
}
```

The blocked envelope is held server-side until step-up succeeds (or fails / times out, in which case it is rejected with `error` code `403-1`).

#### `identity.step-up-response` (C→S)
The client supplies the higher-assurance credential.

```json
{
  "type": "identity.step-up-response",
  "in_reply_to": "<identity.step-up-request.id>",
  "payload": {
    "method": "passkey" | "oauth2-dpop" | "aauth",
    "credential": "<method-specific>"
  }
}
```

On success the server emits `identity.assurance-changed` and processes the originally-blocked envelope. On failure the server emits `error` with code `401-2 step-up-failed` and discards the blocked envelope.

---

### 5.9 Mobile push (`rvoip.push/1`)

Mobile clients sleep, so a server must wake them through the platform's push service before it can offer a call. Push is an application profile: a server that supports it lists `"rvoip.push/1"` in `auth.challenge` `server_capabilities.application_profiles`, and every push command carries `"profile": "rvoip.push/1"` in its payload. Commands need the `uctp:push` scope.

```json
{ "type": "push.register",
  "payload": { "profile": "rvoip.push/1", "platform": "apns",
               "token": "<device token>", "app_id": "com.example.app" } }

{ "type": "push.unregister",
  "payload": { "profile": "rvoip.push/1", "registration_id": "preg_..." } }
```

- `platform` names the push service in lowercase letters, digits, `-` and `_` (for example `apns`, `fcm`, `webpush`). `token` is the device token from that service and is secret. `app_id` is optional.
- Both commands are answered with `ack` carrying `registration_id`. Registering the same platform and token again returns the same registration; `push.unregister` answers with `"removed": true | false` and never reveals another principal's registrations. A malformed command is refused with `error` 400.
- A server keeps a bounded number of registrations per principal and drops the oldest first. Registering again renews a registration; one not renewed within the server's registration lifetime expires, so clients re-register periodically (for example on each launch). A server whose registry is full refuses a new principal's registration with `error` 503. A replayed command is answered with the original outcome.

When a call needs a sleeping device, the server's delivery hook sends the platform a payload of this shape, which the device receives unchanged:

```json
{ "profile": "rvoip.push/1", "kind": "incoming-session",
  "cid": "conv_...", "sid": "sess_...", "from": "...", "expires_at": "..." }
```

The device then reconnects, resumes with its session token (§5.2 Session resume) or authenticates afresh, and answers the Session with `session.accept`. If the push service reports the token as no longer valid, the server removes the registration.

## 6. Envelope catalog (overview)

The full v0 catalog. Each is detailed in §7–§11.

| Type | Direction | Purpose |
|---|---|---|
| **Auth (§5)** | | |
| `auth.hello` | C→S | Open authenticated session |
| `auth.challenge` | S→C | Issue challenge |
| `auth.response` | C→S | Respond to challenge |
| `auth.session` | S→C | Confirm authenticated session |
| `auth.keepalive` | C→S | Refresh |
| `auth.bye` | bidi | Graceful close |
| **Conversation (§7)** | | |
| `conversation.create` | C→S, S→C | Open a Conversation explicitly |
| `conversation.opened` | S→C | Notify Participants of open |
| `conversation.closed` | S→C | Notify Participants of close |
| `conversation.list` | C→S | Query Conversations the Participant is in |
| **Session (§7)** | | |
| `session.invite` | bidi | Invite Participants to start a Session |
| `session.accept` | bidi | Accept an invite |
| `session.reject` | bidi | Reject an invite (with reason) |
| `session.cancel` | bidi | Cancel an invite before it's accepted |
| `session.started` | S→C | Session became Active (multicast to Participants) |
| `session.ended` | S→C | Session ended (multicast to Participants) |
| `session.update` | bidi | Mid-session change (codec re-negotiation, role change, etc.) |
| `session.participant.joined` | S→C | A Participant joined |
| `session.participant.left` | S→C | A Participant left |
| **Connection / Stream (§7)** | | |
| `connection.offer` | bidi | Negotiate a Connection's media plane |
| `connection.answer` | bidi | Respond to an offer |
| `connection.ready` | S→C | Connection's media plane is established |
| `connection.update` | bidi | Mid-call connection change (hold, mute, codec) |
| `connection.end` | bidi | End a single Connection |
| `stream.opened` | S→C | A media Stream started flowing |
| `stream.closed` | S→C | A media Stream ended |
| `stream.subscribe` | bidi | Subscribe to peer Streams in a multi-party Session (§7.7) |
| `stream.unsubscribe` | bidi | Unsubscribe from previously-subscribed peer Streams (§7.7) |
| `stream.active-speaker` | S→C | Advisory active-speaker change in a multi-party Session (§7.7) |
| **Message (§9)** | | |
| `message.send` | bidi | Send a Message in a Conversation |
| `message.delivered` | S→C | Delivery receipt |
| `message.read` | bidi | Read receipt |
| `message.history` | C→S | Fetch historical Messages |
| **Capabilities (§8)** | | |
| `capability.advertise` | bidi | Re-advertise capabilities mid-session |
| **DTMF / control (§7.5)** | | |
| `dtmf.send` | bidi | Send DTMF digits on a Connection |
| `dtmf.received` | S→C | DTMF received from far end |
| **vCon (§7.6)** | | |
| `recording.vcon-ready` | S→C | Emitted at session.ended when the Session's vCon is validated and persisted |
| `recording.vcon-fetch` | C→S | Request retrieval of a previously emitted vCon by handle |
| `recording.vcon-fetched` | S→C | Response carrying the vCon body or a download URL |
| **Quality (§10.3)** | | |
| `connection.quality` | bidi | Per-Stream quality snapshot (loss, jitter, RTT, MOS, bitrate) |
| **Identity (§5.6/§5.8)** | | |
| `identity.assurance-changed` | S→C | A Connection's IdentityAssurance was updated mid-Session (e.g., step-up auth completed) |
| `identity.step-up-request` | S→C | Server requests the client to present higher-assurance credentials |
| `identity.step-up-response` | C→S | Client supplies higher-assurance credentials |
| **Errors / control (§11)** | | |
| `error` | bidi | Out-of-band error report |
| `ack` | bidi | Generic acknowledgment |

---

## 7. Lifecycle on the wire

### 7.1 Conversation lifecycle

A Conversation may be **implicit** (created when the first envelope referencing it arrives, if the server's policy allows) or **explicit** (`conversation.create` issued first). For Thelve and most production servers, explicit creation is the default — it carries metadata (tenant, customer reference, channel binding) the server needs.

```
          C→S: conversation.create {tenant_id, metadata}
          S→C: conversation.opened {cid, participants:[]}
              │
              │ (Messages and/or Sessions added over time)
              │
          C→S: (last Participant leaves OR explicit conversation.close)
          S→C: conversation.closed {cid, reason}
```

A Conversation's **closure rule** is server-policy. UCTP defines two reference policies:
- **`ephemeral`** — close the Conversation when its last Session ends and no Messages have arrived in N seconds (default 60s).
- **`persistent`** — never auto-close; close only on explicit request.

The policy is set at `conversation.create` time (`payload.policy`) and may be changed via `conversation.update` (deferred to v1).

#### `conversation.create` (C→S)
```json
{
  "type": "conversation.create",
  "cid": null,
  "payload": {
    "tenant_id": "...",
    "policy": "ephemeral" | "persistent",
    "idle_close_secs": 60,
    "metadata": { /* application-specific key/value pairs */ },
    "initial_participants": [
      { "identity_id": "id_...", "role": "customer" | "agent" | "supervisor" | "observer" | "..." }
    ]
  }
}
```

`tenant_id` is required for production servers; the server assigns the resulting `cid`. `idle_close_secs` is honored only when `policy = ephemeral`. `initial_participants` is optional — Participants may also be added implicitly when they join Sessions or send Messages.

#### `conversation.opened` (S→C)
```json
{
  "type": "conversation.opened",
  "cid": "conv_...",
  "in_reply_to": "<conversation.create.id, when in response to a create>",
  "payload": {
    "tenant_id": "...",
    "policy": "ephemeral" | "persistent",
    "idle_close_secs": 60,
    "participants": [
      {
        "participant_id": "part_...",
        "identity_id": "id_...",
        "kind": "human" | "ai" | "system" | "external",
        "role": "customer" | "agent" | "supervisor" | "observer" | "...",
        "display_name": "..."
      }
    ],
    "opened_at": "...",
    "metadata": { ... }
  }
}
```

Emitted on initial open (with `in_reply_to`) and as the response payload for matching entries in `conversation.list` (without `in_reply_to`, or with `in_reply_to` pointing at the `conversation.list` envelope).

#### `conversation.closed` (S→C)
```json
{
  "type": "conversation.closed",
  "cid": "conv_...",
  "payload": {
    "reason_code": 200,
    "reason": "normal-closure" | "idle-timeout" | "explicit-close" | "policy-eviction" | "tenant-deleted",
    "closed_at": "..."
  }
}
```

Multicast to every Participant currently subscribed to the Conversation.

#### `conversation.list` (C→S)
```json
{
  "type": "conversation.list",
  "cid": null,
  "payload": {
    "filter": {
      "tenant_id": "...",
      "participant_id": "part_...",
      "identity_id": "id_...",
      "state": "open" | "closed" | "all",
      "since": "...",
      "until": "..."
    },
    "cursor": "...",
    "limit": 50
  }
}
```

> **Response.** The server replies with a stream of `conversation.opened` envelopes (one per matching Conversation), each carrying `in_reply_to` set to the `conversation.list` envelope's `id`, terminated by an `ack` whose payload includes `next_cursor` (string) when more results remain.

#### Scope of conversation operations

Conversation operations are scoped to the peer that created them. A Conversation opened by `conversation.create` belongs to the authenticated principal that sent it and carries that principal's tenant; a `tenant_id` naming another tenant is answered `error 403` (`auth`, `tenant-mismatch`). `conversation.list` returns only the peer's own Conversations. `conversation.close`, and a `conversation.create` naming an existing `cid`, act only on them; any other `cid` is answered `error 404` (`not-found`, `unknown-cid`), the same as a `cid` that does not exist. A server may widen the scope to every Conversation of the peer's tenant.

### 7.2 Session lifecycle

```
Initiator            Server                Invitee(s)
   │                    │                       │
   │ session.invite ───►│                       │
   │                    │── session.invite ────►│
   │                    │                       │
   │                    │◄─── session.accept ───│
   │◄─── session.accept │  (relayed)            │
   │                    │                       │
   │ connection.offer ─►│ (per Participant)     │
   │                    │── connection.offer ──►│
   │◄── connection.answer ◄── connection.answer │
   │                    │                       │
   │                    │── session.started ───►│ (multicast)
   │◄── session.started │                       │
   │                    │                       │
   │   ◄── media flows over substrates ──►      │
   │                    │                       │
   │                    │◄─── session.end ──────│ (any Participant)
   │                    │── session.ended ─────►│ (multicast)
   │◄── session.ended   │                       │
```

#### `session.invite`
```json
{
  "type": "session.invite",
  "cid": "conv_...",
  "sid": "sess_...",
  "payload": {
    "from": "part_...",
    "to": ["part_..."]  | ["id_..."]  | ["sip:bob@example.com"],
    "medium": "voice" | "video" | "voice+video" | "screen-share" | "text-chat" | "mixed",
    "intent": "synchronous-engagement",
    "capabilities_offer": { /* CapabilityDescriptor — initiator's offer */ }
  }
}
```

The `to` field accepts Participant IDs (already in the Conversation), Identity IDs (server resolves to Participant), or interop URIs (`sip:`, `tel:`, etc. — server gateways).

#### `session.accept`
```json
{
  "type": "session.accept",
  "in_reply_to": "<session.invite.id>",
  "sid": "sess_...",
  "payload": {
    "by": "part_...",
    "capabilities_answer": { /* CapabilityDescriptor — invitee's answer */ }
  }
}
```

The Session enters `Active` once at least one invitee has accepted **and** at least one Connection per accepted Participant is `connection.ready`.

#### `session.reject`
```json
{
  "type": "session.reject",
  "in_reply_to": "<session.invite.id>",
  "payload": {
    "by": "part_...",
    "reason_code": 486,
    "reason": "busy"
  }
}
```

#### `session.end`
```json
{
  "type": "session.end",
  "sid": "sess_...",
  "payload": {
    "by": "part_...",
    "reason_code": 200,
    "reason": "normal-clearing"
  }
}
```

#### `session.update`
Used for: codec re-negotiation, role change (escalate "observer" → "agent"), medium upgrade ("text-chat" → "voice+text-chat"). Idempotent; latest wins.

```json
{
  "type": "session.update",
  "sid": "sess_...",
  "payload": {
    "kind": "codec-renegotiate" | "role-change" | "medium-upgrade",
    "details": { ... }
  }
}
```

#### `session.cancel`
Cancels a `session.invite` before it has been accepted. After acceptance, use `session.end` instead.

```json
{
  "type": "session.cancel",
  "in_reply_to": "<session.invite.id>",
  "sid": "sess_...",
  "payload": {
    "by": "part_...",
    "reason_code": 487,
    "reason": "request-cancelled"
  }
}
```

#### `session.started` (S→C, multicast)
Emitted to every Participant once the Session enters `Active` (per the boundary rule in §7.3).

```json
{
  "type": "session.started",
  "sid": "sess_...",
  "cid": "conv_...",
  "payload": {
    "started_at": "...",
    "participants_present": ["part_...", "..."],
    "active_connections": [
      {
        "connid": "conn_...",
        "participant_id": "part_...",
        "transport": "quic" | "webtransport" | "websocket+webrtc" | "sip-interop" | "webrtc-interop"
      }
    ],
    "negotiated_capabilities": { /* CapabilityIntersection — see §8 */ }
  }
}
```

#### `session.ended` (S→C, multicast)
Emitted once the Session transitions to `Ended` (last Connection terminated and the §7.3 grace window elapsed without reconnect).

```json
{
  "type": "session.ended",
  "sid": "sess_...",
  "cid": "conv_...",
  "payload": {
    "ended_at": "...",
    "by": "part_..." | null,
    "reason_code": 200,
    "reason": "normal-clearing" | "all-connections-ended" | "session-failed" | "grace-window-expired" | "...",
    "vcon_handle": { /* see §7.6; present only if the vCon was finalized synchronously, otherwise delivered later via recording.vcon-ready */ }
  }
}
```

#### `session.participant.joined` (S→C, multicast)
```json
{
  "type": "session.participant.joined",
  "sid": "sess_...",
  "cid": "conv_...",
  "payload": {
    "participant": {
      "participant_id": "part_...",
      "identity_id": "id_..." | "f_...",
      "kind": "human" | "ai" | "system" | "external",
      "role": "customer" | "agent" | "supervisor" | "observer" | "...",
      "display_name": "...",
      "joined_at": "..."
    },
    "via_connection": "conn_..."
  }
}
```

#### `session.participant.left` (S→C, multicast)
```json
{
  "type": "session.participant.left",
  "sid": "sess_...",
  "cid": "conv_...",
  "payload": {
    "participant_id": "part_...",
    "left_at": "...",
    "reason": "explicit-leave" | "all-connections-ended" | "kicked" | "transferred-out"
  }
}
```

### 7.3 Session boundary rules

A Session is `Active` while **at least one Connection is in state `Connected` OR a `connection.offer`/`connection.answer` is in flight**. When the last Connection ends and no negotiation is in flight, the server sends `session.ended`.

Reconnection within a grace window (default 30s) is **not** a new Session — it is a new Connection within the existing Session. The grace window is server-policy and may be set at `session.invite` time. After the grace window, the Session has ended; reconnecting requires a new `session.invite`.

This addresses voip-3's open question on Session boundaries (voip-3 §11 does not specify; we settle it here).

### 7.4 Connection lifecycle

A Connection is one Participant's transport-bound attach to a Session. The same Participant may have multiple simultaneous Connections (rare; example: a worker on both a SIP desk phone and a UCTP mobile app).

```
connection.offer  ─► capabilities + substrate-specific media setup
connection.answer ◄─ negotiated codecs + answer to media setup
connection.ready  ◄─ media flowing in both directions
   │
   │ (mid-life: connection.update for hold/mute/codec change)
   │
connection.end    ─► stops media; Session may continue if other Connections live
```

#### `connection.offer`
```json
{
  "type": "connection.offer",
  "sid": "sess_...",
  "connid": "conn_...",
  "payload": {
    "by_participant": "part_...",
    "substrate": "quic" | "webtransport" | "websocket+webrtc" | "sip-interop" | "webrtc-interop",
    "capabilities": { /* CapabilityDescriptor */ },
    "streams_offered": [
      {
        "id": "strm_...",
        "kind": "audio" | "video" | "data",
        "direction": "sendrecv" | "sendonly" | "recvonly",
        "codec_preferences": ["opus", "g.711-mu", "g.711-a"]
      }
    ],
    "substrate_setup": { /* see §10; e.g. WebRTC SDP-frag for websocket+webrtc */ }
  }
}
```

#### `connection.answer`
Mirrors `offer`; selects codecs from the offerer's preferences within the answerer's capabilities.

#### `connection.update`
- Hold: `payload.action = "hold"` — sets all media Streams to `sendonly`/`recvonly` per direction.
- Resume: `payload.action = "resume"` — restores `sendrecv`.
- Mute: `payload.action = "mute"` with `payload.streams = ["strm_..."]`.
- Unmute: `payload.action = "unmute"`, the inverse of `mute`. A receiver that does not know an action acknowledges and ignores it.
- Codec re-negotiation: `payload.action = "renegotiate-media"` with new `codec_preferences`.
- Transfer: `payload.action = "transfer"` asks the receiver to transfer the Connection named by `connid`. `payload.details.target` names exactly one target: `{ "uri": "sip:..." }`, `{ "session": "sess_..." }` or `{ "connection": "conn_..." }`. A Connection target is an attended transfer, and `payload.details.replaces` names the consult Connection the transferred party replaces; `replaces` is not valid with other targets. A malformed target is refused with `error` 400. The receiver acknowledges the request; acknowledgement does not mean the transfer succeeded. The target and `replaces` are untrusted input from the peer: the receiver must check that the peer may transfer this Connection to that target before acting on it.
- Transfer status: `payload.action = "transfer-status"` reports progress on a transfer, with `payload.details = { "status_code": 202, "reason": "Accepted" }`. Codes follow SIP: 202 accepted, other 1xx progress, other 2xx success, 3xx and above failure. A final status (2xx other than 202, or 3xx and above) ends the transfer. A status for a Connection with no transfer outstanding is acknowledged and otherwise ignored.

```json
{
  "type": "connection.update",
  "sid": "sess_...",
  "connid": "conn_...",
  "payload": {
    "action": "transfer",
    "details": { "target": { "connection": "conn_consult" }, "replaces": "conn_consult" }
  }
}
```

#### `connection.end`
```json
{
  "type": "connection.end",
  "connid": "conn_...",
  "payload": {
    "reason_code": 200,
    "reason": "normal-clearing"
  }
}
```

#### `stream.opened` (S→C)
Emitted once a media Stream begins flowing on a Connection (after `connection.ready` has fired and frames are observed in both directions, per stream direction).

```json
{
  "type": "stream.opened",
  "connid": "conn_...",
  "sid": "sess_...",
  "payload": {
    "stream": {
      "strm_id": "strm_...",
      "kind": "audio" | "video" | "screenshare" | "data",
      "codec": { "name": "opus", "params": { "sample_rate": 48000, "channels": 2 } },
      "direction": "sendrecv" | "sendonly" | "recvonly",
      "stream_local_id": 7,
      "opened_at": "..."
    }
  }
}
```

`stream_local_id` is the physical-peer-scoped 16-bit handle that appears in
datagram headers (§10.1). It is assigned while processing `connection.ready`,
after the substrate has bound the negotiated Stream, and is announced here.

#### `stream.closed` (S→C)
```json
{
  "type": "stream.closed",
  "connid": "conn_...",
  "sid": "sess_...",
  "payload": {
    "strm_id": "strm_...",
    "closed_at": "...",
    "reason_code": 200,
    "reason": "normal-clearing" | "codec-renegotiated" | "endpoint-removed" | "transport-error"
  }
}
```

When `reason = codec-renegotiated`, a new `stream.opened` for the same `strm_id` (or a new `strm_id`, depending on the negotiation outcome) follows immediately.

### 7.5 DTMF

```json
{
  "type": "dtmf.send",
  "connid": "conn_...",
  "payload": {
    "digits": "1234#",
    "duration_ms": 100,
    "method": "rfc4733" | "info"  // the gateway translates to RFC 2833 / SIP INFO for SIP interop
  }
}
```

UCTP-native Connections deliver DTMF as `dtmf.received` envelopes. The gateway translates SIP DTMF (RFC 2833 / SIP INFO) into `dtmf.received` for UCTP-speaking peers in the same Session.

#### `dtmf.received` (S→C)
```json
{
  "type": "dtmf.received",
  "connid": "conn_...",
  "sid": "sess_...",
  "payload": {
    "digits": "1234#",
    "duration_ms": 100,
    "received_at": "...",
    "source": "uctp-native" | "sip-rfc4733" | "sip-info" | "webrtc"
  }
}
```

`source` lets the consumer attribute DTMF correctly when bridging across substrates (e.g., distinguish in-band SIP DTMF that survived translation from native UCTP DTMF).

### 7.6 vCon emission and retrieval

UCTP servers emit a [vCon](https://datatracker.ietf.org/doc/draft-ietf-vcon-vcon-core/) (the IETF Virtualized Conversations envelope) for **every Session at session.ended**, regardless of whether audio recording was enabled. The vCon is the durable JSON record of who joined, what happened, and what analyses were attached. The built-in end-of-Session path validates and persists unsigned canonical JSON. Applications may explicitly sign a vCon with JWS General JSON Serialization; signing is not automatic, and JWE encryption is not implemented. See `INTERFACE_DESIGN.md` §3.9 / §11.4 for the server-side construction.

#### `recording.vcon-ready` (server → client, multicast to Session participants)
```json
{
  "type": "recording.vcon-ready",
  "cid": "conv_...",
  "sid": "sess_...",
  "payload": {
    "vcon_handle": {
      "url": "https://store.example.com/vcons/01HXYZ.vcon",
      "content_hash": "sha512-GLy6IPaIUM1GqzZqfIPZlWjaDsNgNvZM0iCONNThnH0a75fhUM6cYzLZ5GynSURREvZwmOh54-2lRRieyj82UQ"
    }
  }
}
```

The vCon is **not** delivered inline — clients fetch it explicitly via `recording.vcon-fetch`. This keeps `recording.vcon-ready` small (it broadcasts to all Session participants) while letting consumers pull only the vCons they want.

#### `recording.vcon-fetch` (client → server)
```json
{
  "type": "recording.vcon-fetch",
  "payload": {
    "uuid": "01HXYZ..."           // OR url+content_hash; either form acceptable
  }
}
```

#### `recording.vcon-fetched` (server → client, response)
```json
{
  "type": "recording.vcon-fetched",
  "in_reply_to": "<recording.vcon-fetch.id>",
  "payload": {
    "delivery": "inline" | "url",  // small vCons inline; large ones return a download URL
    "vcon": "<vCon JSON or JWS General JSON body>", // when delivery=inline
    "url": "https://...",          // when delivery=url; URL carries access token in query string or via co-issued Bearer
    "expires_at": "..."            // when delivery=url
  }
}
```

Access policy: a vCon is fetchable by participants of the Session (via their `auth.session` token) plus any tenant-level role granted vCon-read scope. The server enforces; UCTP carries the request and response.

### 7.7 Multi-party Sessions

A Session may contain any number of Participants (N ≥ 1). voip-3 §6.3 / §9.8 describes multi-Participant Sessions as first-class: each Participant brings their own Connection(s) and Streams; the Session does not require uniformity. UCTP supports this directly:

- **Participant lifecycle** is per §7.2 — `session.participant.joined` / `session.participant.left` is multicast to every other Participant when membership changes.
- **Stream publishing.** Each Participant's Streams are advertised via their own `connection.offer` / `connection.answer`. After `connection.ready` fires, those Streams become available for subscription by other Participants.
- **Stream subscription is explicit.** After `session.started`, a Participant subscribes to peer Streams via `stream.subscribe`. They may subscribe by `strm_id`, by `from_participant`, or by Stream `kind`. A Participant does **not** receive media from Streams it has not subscribed to.
- **Datagram fan-out is server-side.** A publisher's datagrams (§10.1) arrive at the server keyed by the authenticated physical peer and `stream_local_id`. The server resolves that binding to its canonical Session, Connection, and Stream, then forwards each datagram to every Participant subscribed to that `strm_id`, rewriting `stream_local_id` to the subscriber peer's binding. `datagram_seq` MAY be re-numbered per egress binding.
- **Active speaker** (advisory, optional): the server MAY emit `stream.active-speaker` envelopes when audio-energy detection identifies a new dominant speaker. Clients MUST NOT rely on it for correctness; missing events do not mean no one is speaking.
- **No SFU envelopes.** Servers may use SFU/MCU machinery internally (selective forwarding, simulcast/SVC, mixing matrices) to scale large Sessions, but no SFU-specific envelopes are exposed at the UCTP wire. From a Participant's perspective, the protocol is unchanged regardless of N.
- **1:1 is N=2.** A 2-Participant Session uses the same envelopes and lifecycle as a 50-Participant Session.

#### `stream.subscribe` (bidi)
```json
{
  "type": "stream.subscribe",
  "sid": "sess_...",
  "connid": "conn_...",
  "payload": {
    "by_participant": "part_...",
    "subscriptions": [
      { "strm_id": "strm_..." }
      | { "from_participant": "part_..." }
      | { "from_participant": "part_...", "kinds": ["audio", "video"] }
    ]
  }
}
```

Each entry in `subscriptions` is one of the three forms shown. A `from_participant`-only entry subscribes to all of that peer's current and future Streams; adding `kinds` filters to a subset. The server responds with `ack` when the routing table is updated, or `error` (404 not-found if any `strm_id` or `from_participant` is unknown; 488 incompatible-capabilities if codec sets don't align).

#### `stream.unsubscribe` (bidi)
```json
{
  "type": "stream.unsubscribe",
  "sid": "sess_...",
  "connid": "conn_...",
  "payload": {
    "strm_ids": ["strm_..."]
  }
}
```

Removes routing-table entries for the listed Streams toward this Connection. Idempotent.

#### `stream.active-speaker` (S→C, advisory)
```json
{
  "type": "stream.active-speaker",
  "sid": "sess_...",
  "payload": {
    "active_participant": "part_..." | null,
    "strm_id": "strm_...",
    "changed_at": "..."
  }
}
```

`active_participant: null` indicates silence / no dominant speaker. Detection algorithm is implementation-policy; servers may emit at any cadence or not at all.

#### Subscriber tracks on WebSocket+WebRTC (S→C renegotiation and `subscriber-track`)

On QUIC and WebTransport a subscriber learns which media belongs to which
Stream from `stream_local_id` in each datagram (§10.1). On the WebSocket
fallback (§10.2) media arrives as WebRTC tracks on the subscriber's
PeerConnection instead. When a subscription (above) adds or removes a
publisher's Stream, the server changes the subscriber's PeerConnection itself
and then says which track carries which Stream. The browser's initial
`connection.offer` is unchanged.

**1. Server re-offer.** The server adds a `sendonly` track (or, for removal,
sets its m-line `inactive`) and sends a new SDP offer on the subscriber's
Connection with the existing renegotiation action:

```json
{
  "type": "connection.update",
  "id": "env_offer",
  "sid": "sess_...",
  "connid": "conn_subscriber",
  "payload": {
    "action": "renegotiate-media",
    "details": {
      "substrate_setup": { "kind": "websocket+webrtc", "sdp": "<complete SDP offer>" }
    }
  }
}
```

The offer is a complete §10.2.1 SDP. For an added track, its m-line carries
`a=sendonly` and `a=ssrc:<ssrc> ...` for the SSRC the server will send.

**2. Client answer.** The client applies the offer and replies with a
correlated `connection.update` with `action: "renegotiate-media"` and
`details.substrate_setup` holding its complete SDP answer; a
`renegotiate-media` reply whose `substrate_setup` is absent or `null` is not an
answer. A client that supports server re-offers but cannot apply this one
replies with an `error` other than `488` or `501`, for example `500`
`transient`; the server rolls back its offer and MAY re-offer later.

**3. Announcement.** Only after the answer is applied does the server send:

```json
{
  "type": "connection.update",
  "id": "env_track",
  "sid": "sess_...",
  "connid": "conn_subscriber",
  "payload": {
    "action": "subscriber-track",
    "streams": ["strm_publisher_audio"],
    "details": { "mid": "1", "ssrc": 305419896, "stream_local_id": 7 }
  }
}
```

| Field | Rule |
|---|---|
| `streams` | Exactly one entry: the publisher's `strm_id` the track carries. |
| `details.mid` | Nonempty string: the `a=mid` of the m-line in the subscriber's PeerConnection. |
| `details.ssrc` | Integer 0–4294967295: the RTP SSRC the server sends on that m-line for this Stream. |
| `details.stream_local_id` | Integer 0–65535: the subscriber peer's handle for this Stream, the same value its `stream.opened` (§7.4) announces, so applications can join track events to Stream events. |
| `details.removed` | Optional boolean. `true` announces that the track no longer carries the Stream; the preceding re-offer set the m-line `inactive`. Absent or `false` announces an added track; the preceding re-offer's m-line for `mid` is `sendonly` with `a=ssrc:<ssrc>`. |

The client replies `ack`. One announcement covers one track. A new
announcement for a `mid` replaces the earlier mapping for that `mid`. The
server forwards media on the SSRC only after it has sent the announcement.

**Glare.** Renegotiation follows WebRTC *perfect negotiation*. The server is
the impolite peer and the client the polite one. If the client has its own
`renegotiate-media` offer outstanding when a server offer arrives, the client
rolls back its own offer and answers the server's. The server does not apply a
client offer that collides with its own pending offer; it replies to that
offer with `error 409` `conflict` / `renegotiation-glare`. After the server's
negotiation completes, the client may send its change again under a new
envelope id.

**Backward compatibility.** A peer that does not implement server-initiated
renegotiation sends no SDP answer. rvoip's coordinator treats
`renegotiate-media` as a codec-only change; a re-offer carries no
`codec_preferences`, so the coordinator replies `error 488`
`incompatible-capabilities`. Other peers may reply `error 501` or a plain
`ack`. Any of these three replies means the peer does not support subscriber
tracks: the server rolls back its offer, does not forward the Stream on that
Connection, sends no `subscriber-track`, and SHOULD NOT re-offer on that
Connection again. Clients never send `subscriber-track`.

Wire vectors for these exchanges, both valid and invalid, live in
`crates/uctp/rvoip-uctp/tests/vectors/subscriber_track/`. The Rust tests and
the `sdk/uctp-js` tests both run them. This revision defines the wire format;
the `rvoip-websocket` fallback implementation follows it separately.

---

## 8. Capability negotiation

A `CapabilityDescriptor` describes what an endpoint can encode/decode and what protocol features it supports.

```json
{
  "audio_codecs": [
    {"name": "opus", "params": {"sample_rate": 48000, "channels": 2, "fec": true}},
    {"name": "g.711-mu", "params": {"sample_rate": 8000}},
    {"name": "g.711-a", "params": {"sample_rate": 8000}}
  ],
  "video_codecs": [
    {"name": "h264", "params": {"profile": "baseline", "level": "3.1"}},
    {"name": "vp9", "params": {}}
  ],
  "data_protocols": ["text", "json", "binary"],
  "dtmf_modes": ["rfc4733", "info"],
  "max_streams_per_connection": 8,
  "transport_features": [
    "media-datagrams",
    "connection-migration",
    "session-resumption",
    "0rtt"
  ],
  "interop": ["sip", "webrtc"],     // present only if the endpoint can be gatewayed to/from these

  "identity_assurance_offered": "identified",      // §5.6 gradient
  "identity_assurance_required": "task-scoped"     // optional; minimum the peer requires from peers
}
```

Servers MAY require a minimum `identity_assurance` for a Session via `identity_assurance_required` in their offer. Connections whose `identity_assurance_offered` falls short are rejected with `403 forbidden-for-assurance-level` (§11). When two Connections of different assurance levels are in the same Session and their requirements are mutually compatible, the Session's effective assurance is the lower of the two; the vCon `parties[]` records each Participant's individual level.

### 8.1 Negotiation algorithm

At `connection.offer` / `connection.answer` exchange:

1. The offerer lists `streams_offered` with `codec_preferences` (ordered).
2. For each offered stream, the answerer:
   - Walks the offerer's `codec_preferences` in order
   - Picks the first codec it supports (i.e., advertises in its own `CapabilityDescriptor.audio_codecs` or `video_codecs`)
   - Returns it in the answer
3. If no codec matches for a stream, that stream is rejected; the rest may proceed.
4. If the result leaves the Connection with zero usable Streams, the answerer rejects the offer with reason `488 Not Acceptable Here`.

### 8.2 Mid-session re-negotiation

`connection.update` with `action: "renegotiate-media"` re-runs the algorithm. Used for: bandwidth adaptation, switching to a more efficient codec mid-call, transcoding fallback after detecting loss.

### 8.3 Transcoding

If two Connections in the same Session have **disjoint** codec sets and the server (gateway) supports transcoding for that codec pair, the server inserts a transcoder in the media path. Common case: G.711 (SIP / PSTN) ↔ Opus (UCTP-native). The server advertises which transcoding pairs it supports via its own `CapabilityDescriptor.transport_features` (e.g., `transcode-g711-opus`).

If transcoding is unsupported and codec sets are disjoint, the Session fails with reason `488` and the gateway does not bridge.

### 8.4 Re-advertising capabilities mid-Session (`capability.advertise`)

A peer that gains, loses, or changes capabilities mid-Session uses `capability.advertise` to re-publish its descriptor. Common triggers: a Connection adds a video Stream after starting audio-only; an operator policy installs or revokes a codec; an endpoint detects degraded network and prefers a more efficient codec.

```json
{
  "type": "capability.advertise",
  "connid": "conn_...",
  "sid": "sess_...",
  "payload": {
    "by_participant": "part_...",
    "capabilities": { /* CapabilityDescriptor — see §8 */ },
    "trigger": "endpoint-change" | "operator-policy" | "renegotiation-requested" | "network-adapt"
  }
}
```

Receivers compare the new descriptor to the negotiated set; if the intersection changes, the receiver MAY initiate `connection.update {action: renegotiate-media}` (per §8.2) to apply the new agreement. `capability.advertise` is idempotent — latest wins per `(connid, by_participant)`.

---

## 9. Messaging

Messages are atomic asynchronous events in a Conversation. They do not require a Session.

### 9.1 `message.send`

```json
{
  "type": "message.send",
  "cid": "conv_...",
  "payload": {
    "msg_id": "msg_...",
    "from": "part_...",
    "to": ["part_..."] | "all",
    "label": "rvoip-messages",        // DataChannel/application label; defaults to rvoip-messages
    "content_type": "text/plain" | "application/json" | "application/octet-stream" | "image/png" | ...,
    "reliability": { "mode": "reliable_ordered" },
    "body": "Hello, world",
    "body_encoding": "utf8" | "base64",
    "attachments": [
      {
        "id": "...",
        "content_type": "image/png",
        "url": "https://...",
        "size_bytes": 12345
      }
    ],
    "in_reply_to_msg": "msg_..."       // optional; threads/replies
  }
}
```

`label`, `reliability`, and `body_encoding` are optional on legacy payloads;
their defaults are `rvoip-messages`, `reliable_ordered`, and `utf8`. New
senders MUST set `body_encoding` to `base64` for arbitrary binary bytes. The
current UCTP QUIC, WebTransport, and WebSocket signaling substrates provide
reliable ordered delivery and reject other reliability modes with an explicit
`422 capability/unsupported-reliability` error. A gateway may preserve richer
reliability policies when translating directly to a WebRTC DataChannel.

The transport-neutral DataMessage profile carries `connid` on the envelope so
the receiver can enforce connection ownership and route the event to the
correct application leg. Message IDs, labels, content types, and decoded
bodies are validated before delivery; the decoded inline body limit is 64 KiB.
For this profile, `payload.from` is a legacy presentation field only: receivers
MUST derive the authoritative sender from the authenticated Connection route
and MUST NOT use `from` for ownership or authorization.

### 9.2 Receipts

`message.delivered` (server→client when the message reaches the recipient's substrate) and `message.read` (client→server, relayed to other Participants) are independent. Either can be disabled by client preference.

#### `message.delivered` (S→C)
```json
{
  "type": "message.delivered",
  "cid": "conv_...",
  "payload": {
    "msg_id": "msg_...",
    "to_participant": "part_...",
    "delivered_at": "...",
    "via_connection": "conn_..."
  }
}
```

`via_connection` is optional and identifies which Connection received the delivery (useful when a Participant has multiple Devices).

#### `message.read` (bidi)
```json
{
  "type": "message.read",
  "cid": "conv_...",
  "payload": {
    "msg_id": "msg_...",
    "by_participant": "part_...",
    "read_at": "..."
  }
}
```

A client sends `message.read` to the server when the user views the Message; the server relays it to other Participants in the Conversation as `message.read` envelopes. Senders should not block on receipt arrival — receipts are advisory.

### 9.3 History

`message.history` queries past Messages in a Conversation. Pagination via `cursor`. Server may apply per-tenant retention rules and return only the visible window.

#### `message.history` (C→S)
```json
{
  "type": "message.history",
  "cid": "conv_...",
  "payload": {
    "since": "...",
    "until": "...",
    "since_msg_id": "msg_...",
    "cursor": "...",
    "limit": 100,
    "include_attachments": true
  }
}
```

All filter fields are optional. When `include_attachments = false`, replayed `message.send` envelopes carry an `attachments[]` summary (`id`, `content_type`, `size_bytes`) without the body or URL — clients can fetch full attachments lazily.

> **Response.** The server replays matching Messages as a stream of `message.send` envelopes (each with `in_reply_to` set to the `message.history` envelope's `id`) in chronological order, terminated by an `ack` whose payload includes `next_cursor` (string) when more results remain.

### 9.4 Large attachments

Attachments larger than ~64KB use **out-of-band upload**: client `PUT`s the binary to a server-issued upload URL (HTTPS), receives a content URL, and sends `message.send` with the URL in `attachments[].url`. UCTP envelopes themselves stay JSON-friendly.

---

## 10. Media transport (Streams)

### 10.1 Datagram framing (QUIC and WebTransport)

Each media datagram carries one media frame, framed as:

```
+----+----+----+----+----+----+----+----+
|        UCTP datagram header (8 bytes)   |
+---------------------------------------+
|          payload (RTP packet)         |
+---------------------------------------+
```

UCTP datagram header:
```
0       1       2       3       4       5       6       7
+-------+-------+-------+-------+-------+-------+-------+-------+
| ver=1 |  flags  |    stream_local_id (uint16, big-endian)   |
+---------------------------------------------------------------+
|              datagram_seq (uint32, big-endian)                |
+---------------------------------------------------------------+
```

- `stream_local_id` is a physical-peer-scoped, nonzero 16-bit handle bound at
  `connection.ready`. It maps to an authenticated canonical Session,
  Connection, and `strm_*` Stream ID and is never reused during that peer's
  lifetime.
- `datagram_seq` lets the receiver detect loss and out-of-order arrival without parsing RTP.
- Payload is a standard RTP packet (RFC 3550) including its own RTP header.

An implementation MUST reject a datagram whose bytes after the UCTP header are
only codec payload or otherwise do not parse as a complete RTP packet. In
`rvoip-uctp`, the checked `pack_rtp_datagram` / `unpack_rtp_datagram` APIs are
the conformance boundary; the opaque raw framing helpers exist only for alpha
API compatibility.

An implementation MAY expose a bounded pre-normalization observation stream.
RVoIP's QUIC and WebTransport adapters expose equivalent opt-in streams that
associate the parsed RTP packet with its authenticated core route. Observer
backpressure MUST NOT delay media. The observation retains RTP sequence,
timestamp, SSRC, marker, CSRCs, parsed extensions, and validated padding size;
the codec payload excludes padding.

When forwarding a generic codec-payload frame, RVoIP treats the egress as a new
RTP hop: marker defaults false, CSRC and extension lists are empty, and padding
is omitted. Applications must explicitly choose the lossless observed-packet
serializer if exact packet identity is required; bridges must not blindly copy
hop-specific RTP metadata.

This dual-header approach (UCTP datagram header + RTP header) is intentional: the UCTP header makes the datagram self-describing for routing across many Connections on one substrate; the RTP header preserves compatibility with codecs and tooling that expect RTP.

In multi-party Sessions (§7.7), `stream_local_id` names a Stream binding for a
logical Connection, but every value MUST also be unique and non-reused for the
lifetime of the physical QUIC/WebTransport peer. The datagram header contains
no Session or Connection discriminator, so per-Connection allocators would be
ambiguous when one peer multiplexes several Connections. The server rewrites
this header during fanout using the subscriber peer's global handle while
leaving the RTP payload unchanged. `datagram_seq` MAY be re-numbered per
egress Connection if loss-detection statistics differ.

### 10.2 WebSocket fallback (no datagrams)

When UCTP runs over WebSocket, media does **not** flow on the WebSocket. Instead, the Connection negotiates a co-located WebRTC PeerConnection. The signaling for the PeerConnection (ICE candidates, DTLS fingerprints, SDP) is carried as `connection.offer`/`connection.answer` payload fields under `substrate_setup`. The PeerConnection's media uses standard WebRTC DTLS-SRTP.

This is the only case where UCTP envelopes carry SDP-shaped payloads. The SDP is for the WebRTC media plane only — not for the Session, not for the Connection's UCTP-level identity.

#### 10.2.1 `substrate_setup` schema for WebSocket+WebRTC

```json
"substrate_setup": {
  "kind": "websocket+webrtc",
  "sdp": "v=0\r\no=- 0 0 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:0\r\na=rtpmap:111 opus/48000/2\r\na=ice-ufrag:...\r\na=ice-pwd:...\r\na=fingerprint:sha-256 AB:CD:...\r\na=setup:actpass\r\na=candidate:1 1 udp 2113937151 192.0.2.1 12345 typ host\r\n..."
}
```

- `kind` MUST be `"websocket+webrtc"` (reserved for future variants).
- `sdp` MUST be a complete SDP offer (in `connection.offer`) or answer (in `connection.answer`) carrying:
  - `a=ice-ufrag` / `a=ice-pwd` — ICE credentials
  - `a=fingerprint:<algorithm> <hex>` — DTLS fingerprint
  - `a=candidate:...` — all ICE candidates gathered before sending (no trickle-ICE in v0; see §10.2.2)
  - `a=setup:actpass`/`active`/`passive` — DTLS role per RFC 5763 §5
- v0 implementations gather all candidates via `RTCPeerConnection`'s `gathering_complete_promise()` (or equivalent) before emitting the `connection.offer` — peers do not need to support trickle ICE.

#### 10.2.2 Trickle ICE

Trickle ICE — emitting candidates incrementally as they're gathered — uses the `connection.ice-candidate` envelope. v0 implementations MAY skip trickle and emit a full-SDP offer/answer; trickle is opt-in via the offerer / answerer's `WebRtcConfig.trickle_ice` flag (see rvoip-webrtc).

**Envelope shape:**

```json
{
  "v": 1,
  "type": "connection.ice-candidate",
  "id": "env_...",
  "ts": "<iso-ts>",
  "cid": "conv_...",
  "sid": "sess_...",
  "connid": "conn_...",
  "payload": {
    "candidate": "candidate:1 1 udp 2122260223 192.0.2.1 5060 typ host",
    "sdp_m_line_index": 0,
    "sdp_mid": "0"
  }
}
```

The payload mirrors the browser-native `RTCIceCandidateInit` shape:

| Field | Type | Meaning |
|---|---|---|
| `candidate` | string | SDP `a=candidate:` attribute value (without the leading `a=`). An **empty string** signals end-of-candidates for the given `sdp_mid`. |
| `sdp_m_line_index` | u16 | Zero-based index of the m-line this candidate belongs to. |
| `sdp_mid` | string | The m-line's `a=mid:` value. |

**Validity window:** valid from immediately after the initial `connection.offer` / `connection.answer` exchange until the Session ends. Either peer MAY send candidates at any time; envelopes do not require a reply. End-of-candidates is signalled by sending one envelope with `candidate=""`.

**Backward compatibility:** servers that do not understand the envelope SHOULD silently ignore it (per §3.2 forward-compat rule). Peers that need to know whether the remote supports trickle infer it from the presence of `a=ice-options:trickle` in the SDP exchanged in `connection.offer` / `connection.answer`.

### 10.3 RTCP / quality feedback

Quality reports (loss, jitter, RTT, MOS) are carried as `connection.quality` envelopes (signaling channel), not as RTCP-on-datagrams. RTCP is preserved when interoperating with SIP/WebRTC, but UCTP-native peers exchange structured quality JSON.

```json
{
  "type": "connection.quality",
  "connid": "conn_...",
  "payload": {
    "interval_ms": 5000,
    "streams": [
      {
        "strm_id": "strm_...",
        "loss_pct": 0.4,
        "jitter_ms": 12,
        "rtt_ms": 80,
        "mos": 4.1,
        "bitrate_bps": 32000,
        "packets_sent": 250,
        "packets_received": 249
      }
    ]
  }
}
```

Cadence: default every 5s; tunable per Connection via `connection.update`.

---

## 11. Errors and acknowledgment

### 11.1 `error` envelope

```json
{
  "type": "error",
  "in_reply_to": "<offending envelope id, if applicable>",
  "payload": {
    "code": 488,
    "category": "protocol" | "auth" | "media" | "policy" | "transient" | "capability" | "application",
    "reason": "incompatible-capabilities",
    "details": { /* type-specific */ }
  }
}
```

`capability` marks a request the receiver understands but this server
does not offer, for example an unadvertised application profile (§17.2) or
`488` incompatible capabilities. `application` marks an error produced by an
application profile handler (§17.4) rather than by the protocol layer.

### 11.2 Error code ranges

| Range | Category | Examples |
|---|---|---|
| 200–299 | informational / success | 200 normal-clearing |
| 400–499 | client error | 401 unauthenticated, 401-1 invalid-signature (RFC 9421 verification failed), 401-2 step-up-failed (`identity.step-up-response` rejected by server), 403 forbidden, 403-1 forbidden-for-assurance-level (Connection's assurance below Session minimum), 404 not-found, 408 timeout, 409 conflict, 409-1 vcon-redaction-conflict (concurrent redaction attempts), 410 gone, 411 vcon-not-found, 486 busy, 487 request-cancelled (matches `session.cancel`), 488 incompatible-capabilities |
| 500–599 | server error | 500 internal, 501 not-implemented (the receiver recognized the envelope type but cannot service it on this connection — e.g. `connection.update action=renegotiate-media` on an adapter that has not wired re-negotiation), 502 upstream-failure, 503 unavailable, 504 gateway-timeout, 505 version-not-supported (the envelope's `v` field is not understood by this peer — e.g. a future `v=2` envelope reaching a `v=1`-only server), 510 vcon-store-unavailable |
| 600–699 | global / terminal | 603 decline, 604 does-not-exist-anywhere |

Codes are intentionally aligned with SIP/HTTP for ease of mental mapping; UCTP servers may map SIP responses straight to UCTP codes when bridging.

**`501 not-implemented` vs `503 unavailable`:** use `501` when the operation is well-defined by the spec but the *receiving implementation* lacks the wiring (capability gap; another server build might handle it). Use `503` when the operation is supported but the server is transiently overloaded or unable to service it right now (resource gap; same server may handle it later). Pre-v0.x servers conflated these as `503`; v0.x and later must distinguish them.

**`505 version-not-supported`:** servers MUST reply with `505` (rather than silently dropping) when an envelope arrives with a `v` value outside the set the server understands. The reply's `payload.details` SHOULD include `{"supported": [1]}` so the peer can downgrade.

### 11.3 `ack` envelope

For envelopes that do not have a structured response (e.g., `message.send`, `connection.update`), the receiver may send a generic `ack`:

```json
{
  "type": "ack",
  "in_reply_to": "<envelope id>",
  "payload": {}
}
```

Acks are advisory — clients should not block on them. Idempotency (via `id`) is the actual reliability mechanism.

---

## 12. SIP and WebRTC interop (gateway boundary)

This section describes how a UCTP server bridges UCTP-speaking participants to SIP / WebRTC participants in the same Session. Implementations MAY support gatewaying; UCTP itself is silent on the implementation.

### 12.1 SIP interop

| UCTP envelope | SIP behavior at gateway |
|---|---|
| `session.invite` toward a `sip:` URI | Gateway sends INVITE to the SIP target |
| `session.accept` from SIP side | Gateway received 200 OK; sends `session.accept` to UCTP peers |
| `connection.offer`/`answer` toward SIP | Gateway translates to SDP offer/answer in INVITE/200 OK |
| `connection.update` (hold) toward SIP | Gateway re-INVITEs with `a=sendonly` |
| `dtmf.send` toward SIP | Gateway sends RFC 2833 or SIP INFO per the SIP peer's preferences |
| `message.send` toward SIP | Gateway sends SIP MESSAGE |
| `session.end` | Gateway sends BYE |
| `session.participant.joined` (UCTP-side new participant) | Not visible on SIP; SIP is two-party at the dialog layer |

Capability translation: the gateway maps UCTP `CapabilityDescriptor` to SDP m-lines and vice versa. Codec set is the intersection of UCTP-side and SIP-side capabilities, optionally extended by transcoders.

### 12.2 WebRTC interop

| UCTP envelope | WebRTC behavior at gateway |
|---|---|
| `session.invite` toward WebRTC | Gateway initiates signaling with the WebRTC peer (via whatever signaling the peer expects — Janus, mediasoup, custom) |
| `connection.offer`/`answer` toward WebRTC | Gateway issues `createOffer`/`setRemoteDescription` and exchanges SDP |
| `connection.update` (track changes) | Gateway adds/removes tracks on the PeerConnection |
| `dtmf.send` toward WebRTC | Gateway sends DTMF on the matching audio sender |
| `message.send` toward WebRTC | Gateway sends DataChannel message |
| `session.end` | Gateway calls `close()` on the PeerConnection |

WebRTC does not have a native protocol-level "registration" — the gateway maintains its own mapping from WebRTC peers to UCTP `Identity` / `Device` records.

### 12.3 Gateway is not a tunnel

The gateway translates **intent** (what the UCTP envelope is trying to accomplish) to **protocol-native operations** (SIP method calls, WebRTC API calls), and translates **outcomes** back. UCTP envelopes are never serialized into SIP message bodies or WebRTC SDP. This is interop by design.

---

## 13. Federation (reserved for v1+)

UCTP is designed to support federation between UCTP-speaking servers (analogous to Matrix homeserver federation or SMTP/email federation), but v0 does not specify the federation envelopes.

Reserved namespace: `federation.*` envelope types and the `f_` prefix on Identity IDs that are sourced from a federated server. The `f_` prefix replaces the local `id_` prefix (it is not appended to it) — an Identity is either locally homed (`id_<ULID>`) or federated (`f_<ULID>`), never both. The trailing ULID is the federated server's local Identity ULID; the `f_` simply marks federation provenance to the receiving server.

The minimum federation surface in v1 will likely include:
- `federation.discover` — announce server capabilities
- `federation.session.invite` — invite a Participant whose Identity is on a remote server
- `federation.message.deliver` — deliver a Message across servers
- Identity verification / signing across the federation boundary

**Federation identity backbone (planned).** [AAuth's 4-party federated mode](https://aauth.dev) — the identity gradient with cross-issuer agent verification — is the planned identity backbone for v1+ federation. A UCTP server discovers a peer server's `/.well-known/aauth-agent`, exchanges signing keys, and then federates `session.invite` envelopes signed via RFC 9421 + Signature-Key headers. This is contingent on AAuth stabilizing; if it does not, the federation backbone will fall back to OAuth 2.1 client-credentials with DPoP. Per the project's PRD §14.2 item 10, AAuth is experimental in v1.

**vCon federation.** The core vCon `group` parameter is reserved and MUST NOT be used for federation. A server MAY index its own Session vCons by local Conversation ID outside the vCon document. A future federation design will define a named vCon extension with its own grouping parameter and semantics, and every document using it will declare that extension in `extensions[]`. Until that extension is specified, independently produced sibling vCons have no portable protocol-defined Conversation grouping. Cross-server retrieval and any explicit signing policy remain part of the future federation design.

Federation requires non-trivial decisions on trust, anti-spam, per-tenant policy, and identity portability. v0 does not address them.

---

## 14. Open questions

These need closure before v1.

1. **Binary encoding choice.** CBOR vs. custom. Decision after profiling.
2. **Federation model.** Mesh, hierarchical, hybrid. Out of scope for v0; major decision for v1.
3. **End-to-end encryption.** Currently UCTP relies on substrate TLS/QUIC TLS for hop-by-hop confidentiality, plus optional E2EE at the application layer (e.g., libsignal-style ratchet on `message.send` payloads). A protocol-level E2EE story is deferred.
4. **Recording / lawful intercept.** Should be UCTP-native `recording.start` / `recording.stop` envelopes, or pushed to a server-side admin API? Lean: UCTP-native, with strong policy controls.
5. **Conversation persistence semantics.** voip-3 says Conversations are durable. Does the server hold them indefinitely? Per-tenant retention? Deletion semantics? Needs settling for compliance.
6. **Presence beyond reachability.** `auth.session` returns reachability hints, but rich presence ("busy", "do-not-disturb", "in-meeting") is application-level today. Should UCTP define a small core (`available` / `busy` / `away` / `dnd`) and let applications extend?
7. **Group Conversations & Sessions at scale.** Default policy for joining a Conversation that already has 1000+ Participants — invite-only, open, ACL? Out of scope for v0. (Note: §7.7 commits to N-Participant Sessions; this open question is about *very large* groups and per-tenant ACL policy, not the multi-party model itself.)
8. **Push notifications.** Specified as the `rvoip.push/1` application profile in §5.9; vendor delivery stays outside the protocol.
9. **Rate limiting and back-pressure.** Per-Connection envelope rate limits and how the substrate signals back-pressure (QUIC stream flow control vs. application-level pacing).

---

## 15. Gaps in voip-3 surfaced by writing this protocol

Per project direction, voip-3 ([`docs/voip-3-conversation-model.md`](voip-3-conversation-model.md)) is **not modified**; gaps are surfaced here. Writing UCTP made these explicit:

1. **No identity/auth flow.** voip-3 §11 lists this as open. UCTP §5 commits to a flow.
2. **No formal envelope/command vocabulary.** voip-3 has lifecycle verbs only. UCTP §6 catalogs envelopes.
3. **No Session boundary rules.** When does a Session end vs. continue across Connection drops? UCTP §7.3 commits to a 30s reconnect grace window default.
4. **No Conversation closure rules.** voip-3 §6.1 says "closes when relationship concludes" — UCTP §7.1 names two reference policies (`ephemeral`, `persistent`) and a default closure rule.
5. **No capability-negotiation schema.** voip-3 §9.3 hand-waves "Session abstracts the differences." UCTP §8 commits to a `CapabilityDescriptor` and an intersection algorithm.
6. **No registration/reachability vocabulary.** UCTP §5.3 introduces `ReachabilityHint`.
7. **No mid-Session join semantics.** UCTP §7.2 commits to the `session.participant.joined`/`left` model and how invites work for already-active Sessions.
8. **No DTMF / signaling-side control.** UCTP §7.5.
9. **No quality reporting on the wire.** UCTP §10.3.
10. **No error model.** UCTP §11.
11. **No interop boundary specification.** voip-3 implies SIP/WebRTC are peer transports; UCTP §12 commits to gateway-not-tunnel.
12. **No multi-tenancy threading.** UCTP carries `tenant_id` in Conversation metadata and authenticated session_token; voip-3 defers multi-tenancy.
13. **No idempotency story.** UCTP §3.2 / §11.3 commits via envelope `id`.
14. **No federation reservation.** UCTP §13 reserves namespace.
15. **No conversation envelope.** voip-3 has no equivalent of [vCon](https://datatracker.ietf.org/doc/draft-ietf-vcon-vcon-core/) — the IETF Virtualized Conversations standard. UCTP §7.6 commits to vCon emission for every Session and adds `recording.vcon-ready` / `recording.vcon-fetch` envelopes. Mapping voip-3 nouns to vCon: Participant → Party, a Session → one or more Dialog Objects, and Message → Dialog with `type=text`. The local store index links sibling Session vCons to a Conversation; portable federation linkage is deferred to the named extension described in §13, and the reserved core `group` parameter is not used. A `recording-set` Dialog can describe several recordings that compose one call.
16. **No identity-assurance gradient.** voip-3 §11 lists identity as open. UCTP §5.6 commits to the gradient (Anonymous → Pseudonymous → Identified → TaskScoped → UserAuthorized) and routes assurance through `auth.session`, `CapabilityDescriptor`, and `403 forbidden-for-assurance-level` errors.
17. **No per-request signing model.** voip-3 has no protocol-level message authentication. UCTP §5.5 commits to [RFC 9421 HTTP Message Signatures](https://datatracker.ietf.org/doc/rfc9421/) plus Hardt's `Signature-Key` / `Signature-Agent` headers for substrates that carry HTTP-shaped requests.
18. **No agent-identity model.** UCTP §5 lists `aauth` as a supported (experimental) auth method. AAuth (`draft-hardt-oauth-aauth-protocol`) is the candidate agent-to-agent identity protocol — accommodated, not yet committed to.
19. **No multi-party Session wire model.** voip-3 §6.3 / §9.8 made multi-Participant Sessions first-class but the original UCTP draft said nothing about wire expression. UCTP §7.7 now commits to the N-Participant lifecycle, `stream.subscribe` / `stream.unsubscribe` / `stream.active-speaker` envelopes, and the server-side datagram fan-out model. SFU/MCU machinery remains server-internal and is not exposed at the UCTP wire.

These items are **decisions made by UCTP** for the purpose of being a real protocol. A future voip-3 revision may fold any of them into the conceptual model or explicitly defer them.

---

## 16. Versioning

UCTP uses a single integer version field (`v` on every envelope). The current revision is **v0 (working draft)** in this document, which on the wire is `v: 1`. The wire integer is monotonically incremented per breaking revision; the document label ("v0", "v1", ...) names the revision for human reference and may stay one version "behind" the wire field while a draft stabilizes. Once v0 is finalized, the document label and wire field move in lockstep (`v1` doc ↔ `v: 1` wire). Protocol changes:

- **Additive** (new envelope type, new optional field): no version bump. Old endpoints ignore unknown.
- **Breaking** (changed semantics of an existing field, removed envelope type): version bump. Servers MAY support multiple versions concurrently during transition windows.

The version negotiation happens implicitly: each envelope declares its version. A receiver that cannot speak the offered version replies with `error` code `505` (`version-not-supported`) and the sender retries at a lower version.

## 17. Application command profiles

An application command profile lets a server host carry its own typed commands
over the ordinary UCTP envelope (§3) without a new envelope type or wire
version. This section specifies only the generic mechanism: advertisement,
opt-in, the gates a profile command passes, how replies and errors are formed,
and replay. It defines no profile payloads: each profile owns its command
schema. Mobile push, `rvoip.push/1` (§5.9), is one such profile, and §18
defines the standard profile `conversation-control/1`. The rvoip
reference implementation is
`rvoip_uctp::application::ApplicationHandler`, installed on the coordinator.

Shared wire vectors for everything in this section live in
`crates/uctp/rvoip-uctp/tests/vectors/application_profile/`. The Rust
coordinator tests and the `sdk/uctp-js` client tests both run them.

### 17.1 Profile names and advertisement

A profile is named by an opaque string chosen by the host, for example
`example/control-v1`. The server does not check the name; use a nonempty one,
because the reference JavaScript client refuses an empty profile name. Put a
version in the name: a changed command schema is a new profile name. A server
serves at most one profile per connection in this revision.

A server that serves a profile lists it in the `auth.challenge` it sends in
reply to `auth.hello` (§5.2):

```json
{
  "type": "auth.challenge",
  "in_reply_to": "<auth.hello.id>",
  "payload": {
    "nonce": "...",
    "accepted_methods": ["bearer"],
    "server_capabilities": {
      "...": "...",
      "application_profiles": ["example/control-v1"]
    }
  }
}
```

A server that serves no profile omits `application_profiles` entirely.

A client that needs a profile MAY list it in `auth.hello.payload.capabilities.application_profiles`;
servers do not act on that list in this revision. The client MUST check the
advertisement before it sends `auth.response`, and MUST NOT send its credential
to a server that does not advertise the profile it needs. Clients that use no
profile ignore the field.

### 17.2 Opting in: `payload.profile`

A client opts a single envelope into a profile by putting the profile name in
a top-level **string** field `payload.profile`. The profile, not the type,
decides what the command means. Everything else
in the envelope (`id`, `cid`, `sid`, `connid`, the rest of `payload`) is passed
to the profile unchanged.

```json
{
  "v": 1, "type": "message.send", "id": "env_...", "ts": "...",
  "cid": "conv_...", "sid": "sess_...", "connid": "conn_...",
  "payload": { "profile": "example/control-v1", "...": "profile-defined" }
}
```

**Eligible types.** Every envelope `type` is eligible except these, whose
`payload.profile` is always plain data:

- the handshake and session-auth types: `auth.hello`, `auth.challenge`,
  `auth.response`, `auth.session`, `auth.keepalive`, `auth.bye`,
  `auth.refresh`, and any other type beginning with `auth.`;
- the non-command types `ack` and `error`.

Types this server does not recognise are eligible. Without a served profile, an
unknown type is ignored as §3.2 says, profile field or not. With a served
profile, an unknown type carrying `payload.profile` is a profile command, so a
profile can define its own operation types (for example
`conversation.subscribe` in §18). A profile command passes the authentication
gate (§17.3), so in practice only an authenticated peer's commands reach the
profile.

How a server routes an eligible envelope:

| Server state | `payload.profile` | Result |
|---|---|---|
| Serves no profile | anything, or absent | Ordinary dispatch. The field is plain data: the envelope gets exactly the reply it would get without it. |
| Serves a profile | absent, or not a JSON string | Ordinary dispatch. |
| Serves a profile | the served name | Profile dispatch (§17.3). |
| Serves a profile | any other string | `error 501` `capability` / `unsupported-application-profile`. |

A correlated reply to a request the server itself is waiting on (`in_reply_to`
matching a pending server request) is delivered to that waiter and never
reaches profile dispatch.

### 17.3 Gates, in order

A profile command passes these checks in this order. The first that fails
answers the command and stops it; the handler never runs.

1. Protocol version (§16): `505`.
2. RFC 9421 signature, when the server verifies signatures (§5.5): `401`.
3. Authentication: the peer has a live authenticated session, else `401` `auth` / `unauthenticated`.
4. Stateful authority over a Session already bound on this connection, when
   `sid` names one: the server's own `auth` error (for example `403`).
5. Profile name (§17.2): `501`.
6. Scope: the principal holds the profile's required scope, else `403` `auth` /
   `insufficient-scope`. The default required scope is
   **`uctp:conversation-control`**; a profile may name a different one. The
   per-type scope policy for ordinary dispatch does not apply to profile
   commands.
7. Handler capacity, only when concurrent dispatch is on (§17.5): `429`.
8. Replay check (§17.6), which picks `handle` or `replay`.

After the gates the profile handler owns everything else: Conversation
membership, authorization of every recipient or resource the command names,
schema validation of its payload, and durable idempotency. Passing the gates
proves who the peer is and that it may use the profile, not that it may act on
the objects it names.

### 17.4 Replies

Every profile command that reaches dispatch gets exactly one correlated reply,
with these exceptions:

- An envelope whose `id` or `in_reply_to` is not a valid envelope identifier
  (§3.1) is dropped before any gate, with no reply.
- A signed resend whose `id` the signature replay store has already seen gets
  `401 replay-detected` from the signature gate (§17.6).
- In the default inline mode a handler that panics stops the peer's signaling
  driver, and the connection is torn down without a reply. Only concurrent mode
  (§17.5) answers a panic with `500`.
- When the connection closes first, there is no reply.

The reply takes one of three forms:

- **Success.** The reply is whatever envelope the profile returns (for example
  `ack`, or a profile event type). The server sets `in_reply_to` to the
  command's `id`, and copies the command's `cid`, `sid` and `connid` into the
  reply wherever the profile left them unset.
- **Profile error.** The reply is an `error` envelope (§11.1) with
  `category: "application"` and the profile's own `code` and `reason`, with
  the same `in_reply_to` and copied ids. Profiles SHOULD use §11.2 codes (for
  example `409` for a conflict, `422` for an invalid command).
- **Server-generated rejection** (§17.3, §17.5). An `error` envelope with
  `in_reply_to` set. It may omit `cid`, `sid` and `connid`; clients correlate
  on `in_reply_to` only.

The profile may also send further, uncorrelated envelopes to the peer (events,
progress) at any time while the connection is open.

### 17.5 Time and concurrency limits

Each handler call has an upper bound (rvoip default: 5 s,
`UctpCoordinatorCaps::application_handler_timeout`). When it expires the
server abandons the call and replies `error 504` `transient` /
`application-handler-timeout`. The command's effect may or may not have
happened; the client treats the outcome as unknown. Long work belongs on a
background task that reports through uncorrelated envelopes, with the command
answered early.

By default a connection runs one handler call at a time, inline with its other
signaling: a slow call delays every later envelope of the connection. A server
may enable concurrent dispatch with a per-connection limit N
(`application_handler_concurrency`). Then each call runs on its own, later
envelopes (for example a cancel) are dispatched while it is pending, and its
reply is sent when it completes, so replies may arrive out of order. A command
that arrives while N calls are in flight is refused at once with `error 429`
`transient` / `application-handler-busy` rather than queued. In concurrent mode
a handler that panics is answered with `error 500` `transient` /
`application-handler-panic` and the connection stays up. In inline mode a panic
tears the connection down (§17.4). The `504` timeout applies in both modes.

When the connection closes, in-flight calls are cancelled and their replies are
dropped.

### 17.6 Replay

The server keeps a bounded, per-connection cache of envelope `id`s (rvoip
default window: 5 minutes, `UctpCoordinatorCaps::replay_protection`). It is
transport replay protection, not an idempotency store: it does not survive a
reconnect.

- An `id` is recorded only when the command passes every gate in §17.3. For
  unsigned envelopes, a command refused with `401`, `403`, `429` or `501`
  leaves no record, so the client may send the same `id` again.
- With RFC 9421 signature checking on (§5.5), the signature gate (step 2)
  consumes the `id` in its own replay store as soon as the signature verifies,
  before the later gates run. A signed command refused at a later gate cannot
  be resent with the same `id`: that gets `401` `auth` / `replay-detected`. A
  signed resend needs a new `id` and a new signature. The same applies to a
  signed duplicate of an accepted command: the signature gate refuses it, so
  `replay` (below) is reached only by unsigned envelopes.
- The first accepted delivery of an `id` runs the profile's **handle**.
- A later delivery of the same `id` inside the window runs the profile's
  **replay** instead. Replay MUST NOT repeat any effect. It MAY return the
  stored outcome of the first delivery, and only if the new envelope's content
  (`payload`, `cid`, `sid`, `connid`) equals the stored command; otherwise it
  answers `409`, for example `request-content-changed`. A profile that keeps no
  outcomes answers every replay with `409` `application` / `duplicate-request`
  (the rvoip default).
- With replay protection disabled (a development configuration) there is no
  cache and every delivery runs handle.

Because the cache is per connection and bounded, a profile whose commands have
effects MUST persist its own idempotency keyed on the command `id` (or a
profile-defined key) before it acts, so a client may resend a command whose
outcome it does not know after a timeout or a reconnect. Clients MUST NOT
resend a command automatically. When an application resends one whose outcome
is unknown, it MUST resend the exact envelope it first sent, with the same `id`
and content. With signed traffic the resend carries a new `id` and signature
(above), so a profile serving signed clients keys its idempotency on a
profile-defined key in the payload rather than on the envelope `id`.

### 17.7 Compatibility

This mechanism is additive (§16): no new envelope type and no version change.
A server that serves no profile behaves exactly as before, and a client that
sends no `payload.profile` sees ordinary dispatch on every server.

## 18. Standard profile: `conversation-control/1`

`conversation-control/1` is a standard application profile (§17) for
applications that coordinate messaging and voice in one durable Conversation:
provisioning, a replayable event journal, addressed messages, a voice Session
and a browser joining it. It freezes the experimental `conversation-control`
payloads that predate this section (see §18.8).

The profile is additive and **off by default**. A server advertises
`conversation-control/1` in `auth.challenge.server_capabilities.application_profiles`
only when its host installs an application handler for it; stock servers do
not. Typed payloads and the request rules below are in
`rvoip_uctp::payloads::conversation_control` (`PROFILE`, `parse_request`).
Shared vectors are in `crates/uctp/rvoip-uctp/tests/vectors/conversation_control/`.

### 18.1 Scope and the rest of the world

Only the operations in §18.3 belong to `conversation-control/1`. Under this
profile, an envelope `type` outside that table is refused with `501`
`unsupported-command`, and a `session.update` `kind` outside it with `400`
`unknown-session-update-kind`. A host that needs more operations defines them
under **its own profile name** (§17.1). They are not part of this standard,
and clients MUST NOT assume another server offers them.

### 18.2 Identity, roles and addressing

- `cid` names the durable Conversation, `sid` a voice Session and `connid` a
  Connection. None of them grants access. Every request is authorized against
  the authenticated principal, which needs the `uctp:conversation-control`
  scope (§17.3). The principal is bound to one Participant. A payload can never
  name a different sender.
- Roles: `owner` and `assistant` observe everything in the Conversation. Other
  roles see their own messages and the deliveries addressed to them. Endpoint
  addresses (`sms`, `sip`) of other Participants are omitted for them.
- Clients address **Participants**, never phone numbers, URIs or provider
  accounts. Each Participant's SMS address and SIP route are provisioned by the
  host at `conversation.create`.
- Every reply carries `payload.profile: "conversation-control/1"` and the
  request's `cid`.

### 18.3 Operations

| Request `type` | Envelope ids | Request payload (besides `profile`) | Reply |
|---|---|---|---|
| `conversation.create` | no `cid` | `participants`: nonempty list of `{alias, name, role, sms?, sip?}` | `conversation.opened` with the new `cid`: `{participants: [Member], policy: "persistent"}` |
| `conversation.subscribe` | `cid` | `after?` (cursor, default 0), `live?` (bool) | `conversation.snapshot`: `{state: "open"\|"closed", participants, events: [JournalEvent] (≤500), cursor, capabilities, subscription?}` |
| `conversation.close` | `cid`, no `sid`/`connid` | `verification_note` (must contain a non-whitespace character) | `conversation.closed`: `{state: "closed"}` |
| `message.send` | `cid` | `msg_id` (1–128 bytes, each `A`–`Z`, `a`–`z`, `0`–`9`, `_` or `-`), `to` (1–32 distinct, nonempty Participant IDs), `body` (1–16000 bytes), `content_type?` (default `text/plain`), `delivery?` (`chat` default, or `sms`), `in_reply_to_msg?` | `ack`: `{message: {msg_id, from, to, body, content_type, delivery, in_reply_to_msg?, state: "accepted", deliveries: [{id, participant_id, state}]}}` |
| `message.history` | `cid` | `after?` | `message.history`: `{messages: [{id, conversation_id, from_participant?, medium, body, state, created_at}] (≤500), cursor, has_more}` |
| `session.invite` | `cid`, no `sid` | `medium: "voice"`, `to` (one Participant ID), `purpose` | `ack`: `{session: {sid, connid, participant_id, state: "accepted"}}` |
| `session.end` | `cid`, `sid` | — | `ack`: `{session: {sid, state: "ended"}}` |
| `session.update` `kind: "join_browser"` | `cid`, `sid` | `kind` | `connection.offer` (with the new `connid`): `{sid, connid, substrate: "webrtc", substrate_setup: {sdp_type: "offer", sdp}, ice_servers}` |
| `connection.answer` | `cid`, `sid`, `connid` | `substrate_setup: {sdp_type: "answer", sdp}` | `ack`: `{connection: {sid, connid, state: "answered"}}` |
| `session.update` `kind: "handoff_to_browser"` | `cid`, `sid`, `connid` (the answered browser) | `kind` | `ack`: `{session: {sid, connid, retained_connid, state: "speaking"}}` |
| `connection.end` | `cid`, `sid`, `connid` | — | `ack`: `{connid, state: "ended"}` |

`Member` is `{participant_id, subject?, alias, name, role, sms?, sip?}`.
`JournalEvent` is `{seq, cid, event_type, request_id?, payload, created_at}`.
`capabilities.operations` lists the operations this server supports, which
may be a subset (for example, no voice). Other `capabilities` keys are
host-defined. Hosts may add fields to any reply; clients ignore fields they do
not know.

Notes on specific operations:

- **`conversation.create`** is restricted to an administrator principal. Under
  this profile it replaces the core `conversation.create` payload (§7.1), whose
  envelopes carry no `payload.profile`.
- **`message.send`** with `delivery: "sms"` requires `content_type: text/plain`
  and an SMS address for every recipient, and only `owner` or `assistant` may
  use it. `in_reply_to_msg` must name a message visible to the sender.
  Accepting a message is not delivery: each delivery's `state` moves through
  `queued`, `sent`, `delivered`, `failed` or `unknown`, and final states never
  regress.
- **`session.invite`** places a voice call to the Participant's provisioned
  route. A client never supplies a destination.
- **Browser join.** The browser answers a `join_browser` offer with
  `connection.answer`. The server accepts ICE/DTLS on that Connection before it
  allows `handoff_to_browser`, and the existing speaking route is kept until
  the handoff. `session.end` ends the whole Session; `connection.end` ends only
  the browser Connection.
- **`conversation.close`** is `owner`-only. It succeeds only when no Session is
  active and no message submission is unsettled. History stays readable, and
  later effects are refused with `409`.

### 18.4 Journal, snapshots and live leases

The journal is an ordered list of facts per Conversation, filtered for each
Participant's visibility. `seq` values increase but may skip numbers. A client
drains pages by repeating `conversation.subscribe` with `after` set to the last
`cursor` it actually saw, until a page returns fewer than 500 events.

`live: true` also requests a lease, `subscription: {id, expires_at}`. It lasts
at most 30 seconds and ends no later than the principal's token. While it
lasts, the server pushes each new fact as

```json
{"type": "conversation.event", "cid": "conv_...",
 "payload": {"profile": "conversation-control/1", "subscription_id": "sub_...", "event": { /* JournalEvent */ }}}
```

and, best effort, `conversation.subscription_ended` with
`{subscription_id, reason, cursor}`. Clients MUST honour `expires_at` even if
the notice never arrives, and recover with a fresh subscribe from their last
cursor. Each peer may hold one live lease per Conversation (a second is `409`),
and the server bounds the total (`429`). Polling without `live` always works.

### 18.5 Replay and idempotency

§17.6 applies. In addition, a `conversation-control/1` host persists every
mutating command's outcome keyed on the principal and envelope `id`, together
with a fingerprint of `type`, `cid`, `sid`, `connid` and `payload`, before it
acts:

- The same `id` and content returns the stored reply, even after a reconnect,
  and with membership checked again.
- The same `id` with different content is `409`.
- An `id` whose first delivery has no recorded outcome yet is `409`
  `outcome-pending`. The client reconciles through the journal before it
  issues a new command.

Read requests (`conversation.subscribe`, `message.history`) should use a fresh
`id` each time; replaying an old one returns its cached page. The server never
blindly resubmits a provider effect (an SMS, a call) whose outcome is unknown.

### 18.6 Errors

Errors are §17.4 profile errors (`category: "application"`).

| Code | Meaning | `reason` values defined here |
|---|---|---|
| 400 | Invalid command (rules in §18.3) | `cid-required`, `cid-not-allowed`, `sid-required`, `sid-not-allowed`, `connid-required`, `binding-required`, `binding-not-allowed`, `participants-required`, `invalid-recipients`, `invalid-msg-id`, `invalid-body`, `invalid-delivery`, `sms-requires-text-plain`, `verification-note-required`, `medium-must-be-voice`, `to-required`, `purpose-required`, `unknown-session-update-kind`, `answer-sdp-required`, `invalid-payload`, `profile-mismatch` |
| 401 | Authentication | (§17.3) |
| 403 | Membership or role | for example `not-a-member` |
| 409 | Conflict: closed Conversation, second live lease, changed replay, pending outcome | for example `conversation-closed`, `subscription-active`, `outcome-pending` |
| 429 | Live observer capacity | for example `observer-capacity` |
| 501 | Operation outside this profile | `unsupported-command` |
| 503 | A connector (SMS, voice) is not available | for example `connector-unavailable` |

Unsupported commands never fall back to another API.

### 18.7 Application content in messages

Structured application content travels as an ordinary `message.send` with
`content_type: application/json` and a `body` that carries its own `type` and
`version`. Such bodies are application data, not protocol operations. Hosts
and clients validate them themselves, and the sender attribution comes from
the authenticated principal, never from the body.

### 18.8 Migration from the experimental payloads

The experimental payloads used the same profile string and operation names. For
the operations in §18.3, the wire is unchanged, apart from these clarifications:

| Experimental | `conversation-control/1` |
|---|---|
| `conversation.subscribe`, `conversation.snapshot`, `conversation.event`, `conversation.subscription_ended` (marked experimental) | Same names and payloads, now standard. |
| `conversation.snapshot.subscription: null` when no lease | The field is omitted; receivers MUST accept `null` too. |
| `message.send` ack `in_reply_to_msg: null` | The field is omitted when unset; receivers MUST accept `null` too. |
| Host and deployment fields in `capabilities` and snapshots (implementation identity, provider modes, eligibility lists) | Host-defined; not part of the standard. Only `capabilities.operations` is defined. |
| `message.history` rows with storage fields (tenant, provider ids) | Host-defined; only the fields in §18.3 are defined. |
| `session.update` kinds and operation types beyond §18.3 | Not part of `conversation-control/1`; move them to a host-specific profile name (§18.1). |


---

**Reviewers:** §3 (envelope format), §5 (auth), §7 (lifecycle), §8 (capabilities), and §10 (media transport) are the load-bearing sections — those settle the wire shape. §12 (interop) pins down the gateway boundary, which is the unique architectural commitment of UCTP relative to SIP and WebRTC.

This is a v0 working draft; expect breaking changes until v1.
