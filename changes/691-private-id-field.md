---
section: Breaking changes
breaking: true
---
The identifier types in `rvoip_core::ids` that had a public field
(`SessionId`, `TenantId`, `ParticipantId`, `MessageId` and the rest) now keep
it private, like `ConnectionId` and `ConversationId` already did. Their text,
`Display`, the redacted `Debug`, equality, ordering, hashing and the serde form
are unchanged.

How to migrate: read an ID's text with `as_str()` instead of `.0`, and build
one with `from_string(text)` instead of `SessionId(text)`.
