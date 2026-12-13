use super::run_tag;
use bytes::Bytes;
use rvoip_core::ids::{ConversationId, SessionId, TenantId};
use rvoip_core::store::{VconHandle, VconStore};
use std::collections::BTreeSet;

fn urls(handles: &[VconHandle]) -> BTreeSet<String> {
    handles.iter().map(|handle| handle.url.clone()).collect()
}

/// The [`VconStore`] contract.
///
/// Checks that `put` returns a handle with a non-empty URL and content hash
/// whose `get` returns the stored bytes unchanged; that each `put`, even of
/// identical bytes for the same Session, gets its own handle; that the
/// content hash depends only on the bytes; that `list_for_session` and
/// `list_for_conversation` return exactly the handles stored for that Session
/// or Conversation; and that an unknown handle reads back as `None` and an
/// unknown Session lists nothing.
///
/// The suite never deletes: [`VconStore`] has no removal.
///
/// # Panics
///
/// When the store breaks one of these rules.
pub async fn vcon_store<S: VconStore + ?Sized>(store: &S) {
    let tag = run_tag("vcon-store");
    let tenant = TenantId::from_string(format!("{tag}-tenant"));
    let conversation = ConversationId::from_string(format!("{tag}-conversation"));
    let other_conversation = ConversationId::from_string(format!("{tag}-other-conversation"));
    let session = SessionId::from_string(format!("{tag}-session"));
    let second_session = SessionId::from_string(format!("{tag}-second-session"));
    let foreign_session = SessionId::from_string(format!("{tag}-foreign-session"));
    let body = Bytes::from(format!(r#"{{"vcon":"0.3.0","uuid":"{tag}-a"}}"#));
    let other_body = Bytes::from(format!(r#"{{"vcon":"0.3.0","uuid":"{tag}-b"}}"#));

    assert!(
        store
            .list_for_session(&session)
            .await
            .expect("list of an unknown Session succeeds")
            .is_empty(),
        "an unknown Session lists no vCons"
    );

    let first = store
        .put(&tenant, &conversation, &session, body.clone())
        .await
        .expect("put first vCon");
    assert!(!first.url.is_empty(), "a handle has a URL");
    assert!(
        !first.content_hash.is_empty(),
        "a handle has a content hash"
    );
    assert_eq!(
        store.get(&first).await.expect("get first"),
        Some(body.clone()),
        "get returns the stored bytes unchanged"
    );

    let repeat = store
        .put(&tenant, &conversation, &session, body.clone())
        .await
        .expect("put the same bytes again");
    assert_ne!(
        repeat.url, first.url,
        "each put gets its own handle, even for identical bytes"
    );
    assert_eq!(
        repeat.content_hash, first.content_hash,
        "identical bytes have the same content hash"
    );

    let second = store
        .put(&tenant, &conversation, &second_session, other_body.clone())
        .await
        .expect("put second-Session vCon");
    assert_ne!(
        second.content_hash, first.content_hash,
        "different bytes have different content hashes"
    );
    assert_eq!(
        store.get(&second).await.expect("get second"),
        Some(other_body)
    );

    let foreign = store
        .put(&tenant, &other_conversation, &foreign_session, body)
        .await
        .expect("put other-Conversation vCon");

    assert_eq!(
        urls(
            &store
                .list_for_session(&session)
                .await
                .expect("list session")
        ),
        urls(&[first.clone(), repeat.clone()]),
        "list_for_session returns exactly that Session's vCons"
    );
    let listed = store
        .list_for_session(&session)
        .await
        .expect("list session again");
    for handle in &listed {
        assert_eq!(
            handle.content_hash, first.content_hash,
            "a listed handle carries the stored content hash"
        );
    }
    assert_eq!(
        urls(
            &store
                .list_for_conversation(&conversation)
                .await
                .expect("list conversation")
        ),
        urls(&[first.clone(), repeat, second]),
        "list_for_conversation returns every Session's vCons in that Conversation, and no others"
    );
    assert_eq!(
        urls(
            &store
                .list_for_conversation(&other_conversation)
                .await
                .expect("list other conversation")
        ),
        urls(&[foreign]),
        "Conversations do not share vCons"
    );

    let missing = VconHandle {
        url: format!("{}-missing", first.url),
        content_hash: first.content_hash,
    };
    assert!(
        store
            .get(&missing)
            .await
            .expect("get of an unknown handle succeeds")
            .is_none(),
        "an unknown handle reads back as None"
    );
}
