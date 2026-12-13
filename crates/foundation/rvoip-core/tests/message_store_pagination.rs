use rvoip_core::store::MemoryMessageStore;

#[tokio::test]
async fn memory_message_store_satisfies_pagination_contract() {
    let store = MemoryMessageStore::new();
    rvoip_testkit::conformance::message_store(&store).await;
}
