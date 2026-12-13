# `conversation-control/1` vectors

Wire vectors for the standard application profile specified in
`docs/CONVERSATION_PROTOCOL.md` §18. Participant names, addresses and IDs are
placeholders.

Each file is one of:

- **request + reply**: `request` is the exact envelope the client sends,
  `outcome.reply` the server's correlated reply, and `outcome.reply_type` the
  `rvoip_uctp::payloads::conversation_control` type its payload decodes to.
- **request + error**: `outcome.error` holds `code` and `reason`. With
  `source: "profile"`, `parse_request` itself refuses the command. With
  `source: "host"`, the command is valid and the host refuses it from its own
  state (membership, closed Conversation, lease, capacity, connector,
  pending outcome).
- **push**: an uncorrelated server envelope (`push`) and its payload type
  (`push_type`).

Two suites run every file:

- Rust: `crates/uctp/rvoip-uctp/tests/conversation_control_vectors.rs` runs
  `parse_request` and round-trips every payload through the typed structs.
- JavaScript: `sdk/uctp-js/test/conversation-control.test.mjs` sends each
  request through `@rvoip/uctp-websocket` against a scripted server.
