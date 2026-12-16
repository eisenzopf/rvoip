---
section: Added
breaking: false
---
`MessageStore::delete_conversation` and
`Orchestrator::delete_conversation_messages` delete a Conversation's messages
after it has been released. A message that is still being stored at that moment
cannot bring them back: core takes back that one message through the new
`MessageStore::delete_message`, and the send fails with `ConversationNotFound`.

Releasing a Conversation never deletes its earlier messages; only calling
`delete_conversation_messages` does. Existing stores keep compiling and keep
everything until they implement the two methods.
