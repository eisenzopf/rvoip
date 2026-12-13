//! The conformance suites pass against rvoip-core's in-memory stores, and
//! can run twice against one store.

use rvoip_core::store::{MemoryConversationStore, MemoryMessageStore, MemoryVconStore};
use rvoip_testkit::conformance;

#[tokio::test]
async fn memory_message_store_conforms() {
    let store = MemoryMessageStore::new();
    conformance::message_store(&store).await;
    conformance::message_store(&store).await;
}

#[tokio::test]
async fn memory_conversation_store_conforms() {
    let store = MemoryConversationStore::new();
    conformance::conversation_store(&store).await;
    conformance::conversation_store(&store).await;
}

#[tokio::test]
async fn memory_vcon_store_conforms() {
    let store = MemoryVconStore::new();
    conformance::vcon_store(&store).await;
    conformance::vcon_store(&store).await;
}
