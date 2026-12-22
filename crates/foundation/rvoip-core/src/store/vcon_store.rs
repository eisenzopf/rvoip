use crate::error::Result;
use crate::ids::{ConversationId, SessionId, TenantId};
use bytes::Bytes;
use dashmap::DashMap;
use std::fmt;
use std::sync::Arc;
use uuid::Uuid;

/// Reference to a stored vCon.
#[derive(Clone)]
pub struct VconHandle {
    pub url: String,
    pub content_hash: String,
}

impl fmt::Debug for VconHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VconHandle")
            .field("url_present", &!self.url.is_empty())
            .field("url_bytes", &self.url.len())
            .field("content_hash_present", &!self.content_hash.is_empty())
            .field("content_hash_bytes", &self.content_hash.len())
            .finish()
    }
}

/// Plug-in persistence for finalized vCons. Core's automatic pathway
/// writes unsigned canonical JSON; callers may also persist explicitly
/// signed bytes produced by `rvoip-vcon`.
#[async_trait::async_trait]
pub trait VconStore: Send + Sync {
    async fn put(
        &self,
        tenant_id: &TenantId,
        conversation_id: &ConversationId,
        session_id: &SessionId,
        vcon_body: Bytes,
    ) -> Result<VconHandle>;

    async fn get(&self, handle: &VconHandle) -> Result<Option<Bytes>>;

    async fn list_for_session(&self, session_id: &SessionId) -> Result<Vec<VconHandle>>;

    /// List vCons for every Session belonging to one Conversation.
    ///
    /// This store/index relationship replaces the reserved vCon `group`
    /// parameter; it is deliberately not serialized into the vCon itself.
    async fn list_for_conversation(
        &self,
        conversation_id: &ConversationId,
    ) -> Result<Vec<VconHandle>>;

    /// Find a stored vCon by its document uuid, the one a recording's
    /// `RecordingComplete.vcon_ref` carries as `VconRef::Local { uuid }`.
    ///
    /// `Ok(None)` when no vCon with that uuid is stored. That includes a vCon
    /// that is not written yet (it is written when its Session ends) and one
    /// that never will be, because the write failed or the process stopped.
    ///
    /// Optional: the default answers `Ok(None)` for every uuid, for a store
    /// that does not index by uuid.
    async fn get_by_uuid(&self, uuid: &Uuid) -> Result<Option<VconHandle>> {
        let _ = uuid;
        Ok(None)
    }
}

#[derive(Clone)]
struct VconIndexEntry {
    conversation_id: ConversationId,
    session_id: SessionId,
}

/// In-memory store keyed by `memory:vcon/<session_id>/<seq>`. P3
/// promotes this from a mock (returning `len=N` for content_hash) to a
/// vCon `sha512-<base64url>` content hash so callers can verify the stored
/// bytes match the returned handle.
///
/// [`VconStore::get_by_uuid`] finds a vCon stored as JSON with a `uuid`
/// member, which is what core writes; other bytes, such as a signed JWS, are
/// stored but not indexed by uuid.
#[derive(Clone, Default)]
pub struct MemoryVconStore {
    inner: Arc<DashMap<String, Bytes>>,
    index: Arc<DashMap<String, VconIndexEntry>>,
    by_uuid: Arc<DashMap<Uuid, String>>,
    /// Per-session counter so multiple `put`s for the same Session
    /// generate distinct handles (vs the old design that overwrote).
    seq: Arc<DashMap<String, u64>>,
}

impl fmt::Debug for MemoryVconStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MemoryVconStore")
            .field("object_count", &self.inner.len())
            .field("index_count", &self.index.len())
            .field("uuid_count", &self.by_uuid.len())
            .field("session_count", &self.seq.len())
            .finish()
    }
}

impl MemoryVconStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait::async_trait]
impl VconStore for MemoryVconStore {
    async fn put(
        &self,
        _tenant_id: &TenantId,
        conversation_id: &ConversationId,
        session_id: &SessionId,
        vcon_body: Bytes,
    ) -> Result<VconHandle> {
        let sid = session_id.to_string();
        let n = {
            let mut entry = self.seq.entry(sid.clone()).or_insert(0);
            *entry += 1;
            *entry
        };
        let url = format!("memory:vcon/{}/{}", sid, n);
        let content_hash = stored_content_hash(&vcon_body);
        if let Some(uuid) = document_uuid(&vcon_body) {
            self.by_uuid.insert(uuid, url.clone());
        }
        self.inner.insert(url.clone(), vcon_body);
        self.index.insert(
            url.clone(),
            VconIndexEntry {
                conversation_id: conversation_id.clone(),
                session_id: session_id.clone(),
            },
        );
        Ok(VconHandle { url, content_hash })
    }

    async fn get(&self, handle: &VconHandle) -> Result<Option<Bytes>> {
        Ok(self.inner.get(&handle.url).map(|e| e.value().clone()))
    }

    async fn list_for_session(&self, session_id: &SessionId) -> Result<Vec<VconHandle>> {
        self.list_matching(|entry| &entry.session_id == session_id)
    }

    async fn list_for_conversation(
        &self,
        conversation_id: &ConversationId,
    ) -> Result<Vec<VconHandle>> {
        self.list_matching(|entry| &entry.conversation_id == conversation_id)
    }

    async fn get_by_uuid(&self, uuid: &Uuid) -> Result<Option<VconHandle>> {
        let Some(url) = self.by_uuid.get(uuid).map(|entry| entry.value().clone()) else {
            return Ok(None);
        };
        Ok(self.inner.get(&url).map(|body| VconHandle {
            content_hash: stored_content_hash(body.value()),
            url,
        }))
    }
}

/// The `uuid` member of a vCon stored as JSON, if it has one.
fn document_uuid(body: &[u8]) -> Option<Uuid> {
    #[derive(serde::Deserialize)]
    struct Document {
        uuid: Uuid,
    }
    serde_json::from_slice::<Document>(body)
        .ok()
        .map(|document| document.uuid)
}

impl MemoryVconStore {
    fn list_matching(&self, matches: impl Fn(&VconIndexEntry) -> bool) -> Result<Vec<VconHandle>> {
        let mut out = Vec::new();
        for indexed in self.index.iter() {
            if matches(indexed.value()) {
                let Some(body) = self.inner.get(indexed.key()) else {
                    continue;
                };
                out.push(VconHandle {
                    url: indexed.key().clone(),
                    content_hash: stored_content_hash(body.value()),
                });
            }
        }
        out.sort_by(|left, right| left.url.cmp(&right.url));
        Ok(out)
    }
}

fn stored_content_hash(bytes: impl AsRef<[u8]>) -> String {
    #[cfg(feature = "vcon")]
    {
        rvoip_vcon::content_hash(bytes)
    }

    #[cfg(not(feature = "vcon"))]
    {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;
        use sha2::{Digest, Sha512};

        let digest = Sha512::digest(bytes.as_ref());
        format!("sha512-{}", URL_SAFE_NO_PAD.encode(digest))
    }
}

#[cfg(test)]
mod diagnostic_tests {
    use super::*;

    #[test]
    fn stored_hash_uses_vcon_sha512_base64url_format() {
        assert_eq!(
            stored_content_hash(b"abc"),
            "sha512-3a81oZNherrMQXNJriBBMRLm-k6JqX6iCp7u5ktV05ohkpkqJ0_BqDa6PCOj_uu9RU1EI2Q86A4qmslPpUyknw"
        );
    }

    #[tokio::test]
    async fn memory_store_finds_json_vcons_by_uuid() {
        let store = MemoryVconStore::new();
        let uuid = Uuid::new_v4();
        let body = Bytes::from(
            serde_json::to_vec(&serde_json::json!({ "vcon": "0.4.0", "uuid": uuid }))
                .expect("json"),
        );
        let handle = store
            .put(
                &TenantId::new(),
                &ConversationId::new(),
                &SessionId::new(),
                body,
            )
            .await
            .expect("put");
        let found = store
            .get_by_uuid(&uuid)
            .await
            .expect("lookup")
            .expect("found");
        assert_eq!(found.url, handle.url);
        assert_eq!(found.content_hash, handle.content_hash);
        assert!(store
            .get_by_uuid(&Uuid::new_v4())
            .await
            .expect("lookup")
            .is_none());

        // Bytes without a JSON uuid are stored but not indexed.
        store
            .put(
                &TenantId::new(),
                &ConversationId::new(),
                &SessionId::new(),
                Bytes::from_static(b"eyJhbGciOiJub25lIn0.e30."),
            )
            .await
            .expect("put");
        assert_eq!(store.by_uuid.len(), 1);
    }

    #[tokio::test]
    async fn default_get_by_uuid_finds_nothing() {
        struct Minimal;
        #[async_trait::async_trait]
        impl VconStore for Minimal {
            async fn put(
                &self,
                _: &TenantId,
                _: &ConversationId,
                _: &SessionId,
                _: Bytes,
            ) -> Result<VconHandle> {
                unreachable!()
            }
            async fn get(&self, _: &VconHandle) -> Result<Option<Bytes>> {
                Ok(None)
            }
            async fn list_for_session(&self, _: &SessionId) -> Result<Vec<VconHandle>> {
                Ok(Vec::new())
            }
            async fn list_for_conversation(&self, _: &ConversationId) -> Result<Vec<VconHandle>> {
                Ok(Vec::new())
            }
        }
        assert!(Minimal
            .get_by_uuid(&Uuid::new_v4())
            .await
            .expect("lookup")
            .is_none());
    }

    #[tokio::test]
    async fn vcon_store_debug_never_renders_urls_hashes_keys_or_payloads() {
        const CANARY: &str = "vcon-store-canary\r\nAuthorization: exposed";
        let handle = VconHandle {
            url: CANARY.into(),
            content_hash: CANARY.into(),
        };
        assert!(!format!("{handle:?}").contains(CANARY));

        let store = MemoryVconStore::new();
        store
            .put(
                &TenantId::from_string(CANARY),
                &ConversationId::from_string(CANARY),
                &SessionId::from_string(CANARY),
                Bytes::from_static(b"vcon-store-canary\r\nAuthorization: exposed"),
            )
            .await
            .unwrap();
        let debug = format!("{store:?}");
        assert!(!debug.contains(CANARY));
        assert!(debug.contains("object_count: 1"));
    }
}
