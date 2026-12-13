//! rvoip-core's in-memory Conversation and vCon stores pass the testkit's
//! conformance suites. The message store's run lives in
//! `message_store_pagination.rs`.

use rvoip_core::store::{MemoryConversationStore, MemoryVconStore};

#[tokio::test]
async fn memory_conversation_store_conforms() {
    rvoip_testkit::conformance::conversation_store(&MemoryConversationStore::new()).await;
}

#[tokio::test]
async fn memory_vcon_store_conforms() {
    rvoip_testkit::conformance::vcon_store(&MemoryVconStore::new()).await;
}
