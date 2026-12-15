//! Conformance suites for the store traits in [`rvoip_core::store`].
//!
//! Each suite takes a store, exercises the behaviour every implementation
//! must show, and panics with a message naming the broken rule. A backend
//! crate calls them from its own `#[tokio::test]`s:
//!
//! ```no_run
//! # async fn example() {
//! let store = rvoip_core::store::MemoryConversationStore::new();
//! rvoip_testkit::conformance::conversation_store(&store).await;
//! # }
//! ```
//!
//! Every suite writes under identifiers unique to the run, so it can run
//! against a shared durable store that already holds data, and it never
//! deletes anything it did not write.
//!
//! A later release may check more of the trait's documented contract, so a
//! store that breaks a rule no suite checked before can start failing after an
//! upgrade.

mod conversation_store;
mod message_store;
mod vcon_store;

pub use conversation_store::conversation_store;
pub use message_store::message_store;
pub use vcon_store::vcon_store;

/// A tag unique to one suite run, prefixed to every identifier it writes.
fn run_tag(suite: &str) -> String {
    format!("conformance-{suite}-{}", uuid::Uuid::new_v4().simple())
}
