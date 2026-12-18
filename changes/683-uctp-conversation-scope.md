---
section: Breaking changes
breaking: true
---
UCTP conversation operations are scoped to the peer that created them. A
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
  Add a wildcard arm to exhaustive matches.
