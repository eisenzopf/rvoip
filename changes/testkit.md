---
section: Added
breaking: false
---
New workspace crate `rvoip-testkit` (not published yet): `FakeConnectionAdapter`
and `FakeMediaStream` for driving an `Orchestrator` in tests, an
`accepted_inbound_call` helper, and conformance suites for `MessageStore`,
`ConversationStore` and `VconStore` implementations. rvoip-core's integration
tests now use it, and its in-memory stores pass all three suites.
