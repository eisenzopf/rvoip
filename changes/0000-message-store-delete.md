---
section: Added
breaking: false
---
`MessageStore::delete_conversation` and
`Orchestrator::delete_conversation_messages` delete a Conversation's messages
after it has been released. A message that is still being stored at that moment
cannot bring them back. Existing stores keep compiling and keep their history;
implement the method to let it be deleted.
