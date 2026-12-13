# UCTP application profile vectors

Shared wire vectors for the generic application-profile mechanism specified in
[`docs/CONVERSATION_PROTOCOL.md` §17](../../../../../../docs/CONVERSATION_PROTOCOL.md#17-application-command-profiles).
They describe only the mechanism (advertisement, opt-in, gates, errors,
replay). They do not define a standard payload profile: `example/control-v1`
and its `message.send` body are placeholders.

Two suites read every `*.json` file here:

- Rust: `crates/uctp/rvoip-uctp/tests/application_profile_vectors.rs` drives a
  real `UctpCoordinator` with a scripted handler and checks each reply.
- JavaScript: `sdk/uctp-js/test/vectors.test.mjs` plays the server side of the
  same transcript to `@rvoip/uctp-websocket` and checks how the client
  negotiates, stamps `payload.profile` and surfaces each reply.

## Format

| Field | Meaning |
|---|---|
| `server.handler` | `null` for no handler, or `{profile, on_handle, replay}`. `on_handle` is `{"reply": {type, payload}}`, `{"error": {code, reason}}`, `"never-complete"` or `"panic-once"` (panics on the first call, then acks). `replay` is `"compare-content"` (returns the stored reply when the payload and ids match, else 409 `request-content-changed`) or `"default"` (the trait default, 409 `duplicate-request`). |
| `server.principal_scopes` | Scopes of the authenticated principal. Absent: a development principal with every scope. |
| `server.caps` | Optional `replay_protection` (bool), `application_handler_timeout_ms`, `application_handler_concurrency`. |
| `advertisement` | Expected `auth.challenge.server_capabilities` subset, or `null` when `application_profiles` must be absent. |
| `steps[].phase` | `"before_auth"` or, by default, after a successful handshake. |
| `steps[].send` | The exact envelope the client sends. |
| `steps[].expect` | The exact reply envelope, or `null` for no reply yet. The Rust suite compares the coordinator's reply with it field for field, apart from the reply's own `id` and `ts`, which the server mints. The JavaScript suite feeds this literal JSON to the client. |
| `steps[].compare_with_profile_removed` | Server-only check: the reply equals the one for the same envelope without `payload.profile` (sent under a fresh id). |
| `handler_calls` | How many times the handler's `handle` and `replay` ran. |
