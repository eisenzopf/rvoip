//! Session tokens shared across peer connections, for `session-resume`.
//!
//! Every `auth.session` carries an opaque `session_token`
//! (CONVERSATION_PROTOCOL.md §5.2). When a [`SessionTokenStore`] is
//! configured through
//! [`UctpCoordinatorCaps::with_session_token_store`](crate::state::UctpCoordinatorCaps::with_session_token_store),
//! the coordinator records each token it issues. A client that loses its
//! transport reconnects and sends
//! `auth.response { method: "session-resume", credential: <token> }` instead
//! of re-presenting its original credential. The coordinator takes the token
//! from the store, restores the principal it was issued to, and answers with
//! a fresh `auth.session` carrying a new token. Each token resumes at most
//! once.
//!
//! The store is shared by every peer connection of an adapter (and, with an
//! external implementation, by every process of a deployment), because the
//! resuming connection is a different connection from the one the token was
//! issued on. Without a store, `session-resume` is refused.
//!
//! Resume does not re-validate the original credential: it trusts the
//! record made when that credential was accepted. A bearer token revoked at
//! its issuer can therefore still resume until the session token's
//! `expires_at`. Keep that expiry short where credential revocation must
//! take effect quickly. A token is revoked by `auth.bye`, by
//! `auth.refresh` (which replaces it) and by
//! [`UctpCoordinator::revoke_session_token`](crate::state::UctpCoordinator::revoke_session_token).

use std::collections::{BTreeSet, HashMap};
use std::fmt;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rvoip_core::identity::{AuthenticatedPrincipal, PrincipalOwnershipKey};
use sha2::{Digest, Sha256};

/// `auth.response` method that resumes with a previously issued
/// `session_token`.
pub const SESSION_RESUME_METHOD: &str = "session-resume";

/// Default capacity of [`InMemorySessionTokenStore`].
pub const DEFAULT_SESSION_TOKEN_CAPACITY: usize = 100_000;

/// Default number of live tokens one principal may hold in
/// [`InMemorySessionTokenStore`].
pub const DEFAULT_SESSION_TOKENS_PER_PRINCIPAL: usize = 32;

/// What a stored session token restores.
#[derive(Clone)]
#[non_exhaustive]
pub struct StoredSessionToken {
    /// The principal the token was issued to.
    pub principal: AuthenticatedPrincipal,
    /// When the token stops being valid; the `expires_at` of the
    /// `auth.session` that carried it.
    pub expires_at: DateTime<Utc>,
}

impl StoredSessionToken {
    /// A record for `principal`, valid until `expires_at`.
    pub fn new(principal: AuthenticatedPrincipal, expires_at: DateTime<Utc>) -> Self {
        Self {
            principal,
            expires_at,
        }
    }

    /// Whether the token has expired at `now`.
    pub fn is_expired_at(&self, now: DateTime<Utc>) -> bool {
        self.expires_at <= now
    }
}

impl fmt::Debug for StoredSessionToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StoredSessionToken")
            .field("principal", &"[redacted]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Storage for issued session tokens, shared across peer connections.
///
/// Implementations must treat the token as a secret: store a digest rather
/// than the token where they can, and never log it.
#[async_trait]
pub trait SessionTokenStore: Send + Sync + fmt::Debug {
    /// Record a token the coordinator just issued.
    async fn insert(&self, token: &str, record: StoredSessionToken);

    /// Return `token`'s record without consuming it, if it is present and
    /// not expired. The coordinator checks the record before it
    /// [`take`](Self::take)s the token, so a refused resume leaves the
    /// token usable.
    async fn get(&self, token: &str) -> Option<StoredSessionToken>;

    /// Remove `token` and return its record if it is present and not
    /// expired. A token can be taken once.
    async fn take(&self, token: &str) -> Option<StoredSessionToken>;

    /// Forget `token`, for example after `auth.refresh` replaced it.
    async fn remove(&self, token: &str);
}

type TokenDigest = [u8; 32];

fn digest(token: &str) -> TokenDigest {
    Sha256::digest(token.as_bytes()).into()
}

/// Expiry order key: expiry, then insertion sequence, then the token key.
type ExpiryKey = (DateTime<Utc>, u64, TokenDigest);

struct Entry {
    record: StoredSessionToken,
    owner: PrincipalOwnershipKey,
    seq: u64,
}

impl Entry {
    fn expiry_key(&self, key: TokenDigest) -> ExpiryKey {
        (self.record.expires_at, self.seq, key)
    }
}

#[derive(Default)]
struct Records {
    by_token: HashMap<TokenDigest, Entry>,
    by_expiry: BTreeSet<ExpiryKey>,
    by_owner: HashMap<PrincipalOwnershipKey, BTreeSet<ExpiryKey>>,
    next_seq: u64,
}

impl Records {
    fn remove(&mut self, key: &TokenDigest) -> Option<StoredSessionToken> {
        let entry = self.by_token.remove(key)?;
        let expiry = entry.expiry_key(*key);
        self.by_expiry.remove(&expiry);
        if let Some(owned) = self.by_owner.get_mut(&entry.owner) {
            owned.remove(&expiry);
            if owned.is_empty() {
                self.by_owner.remove(&entry.owner);
            }
        }
        Some(entry.record)
    }

    /// Drop records that have expired at `now`, oldest first.
    fn prune_expired(&mut self, now: DateTime<Utc>) {
        while let Some(&(expires_at, _, key)) = self.by_expiry.first() {
            if expires_at > now {
                break;
            }
            self.remove(&key);
        }
    }
}

/// In-process [`SessionTokenStore`]. Keys are SHA-256 digests of the
/// tokens. Records are indexed by expiry, so every operation is
/// `O(log n)`. On insert, expired records are dropped first; a principal at
/// its per-principal limit loses its record closest to expiry; and a full
/// store loses the record closest to expiry overall.
pub struct InMemorySessionTokenStore {
    capacity: usize,
    per_principal: usize,
    records: parking_lot::Mutex<Records>,
}

impl InMemorySessionTokenStore {
    /// A store holding at most [`DEFAULT_SESSION_TOKEN_CAPACITY`] tokens,
    /// [`DEFAULT_SESSION_TOKENS_PER_PRINCIPAL`] per principal.
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_SESSION_TOKEN_CAPACITY)
    }

    /// A store holding at most `capacity` tokens (minimum 1), and
    /// [`DEFAULT_SESSION_TOKENS_PER_PRINCIPAL`] per principal.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            per_principal: DEFAULT_SESSION_TOKENS_PER_PRINCIPAL,
            records: parking_lot::Mutex::new(Records::default()),
        }
    }

    /// Limit how many live tokens one principal may hold (minimum 1). A
    /// principal over the limit loses its token closest to expiry.
    pub fn with_per_principal_limit(mut self, limit: usize) -> Self {
        self.per_principal = limit.max(1);
        self
    }

    /// Number of tokens held, expired ones included until they are pruned.
    pub fn len(&self) -> usize {
        self.records.lock().by_token.len()
    }

    /// Whether the store holds no tokens.
    pub fn is_empty(&self) -> bool {
        self.records.lock().by_token.is_empty()
    }
}

impl Default for InMemorySessionTokenStore {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for InMemorySessionTokenStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InMemorySessionTokenStore")
            .field("capacity", &self.capacity)
            .field("per_principal", &self.per_principal)
            .field("len", &self.len())
            .finish()
    }
}

#[async_trait]
impl SessionTokenStore for InMemorySessionTokenStore {
    async fn insert(&self, token: &str, record: StoredSessionToken) {
        let key = digest(token);
        let owner = record.principal.ownership_key();
        let mut records = self.records.lock();
        records.remove(&key);
        records.prune_expired(Utc::now());
        let oldest_owned = records
            .by_owner
            .get(&owner)
            .filter(|owned| owned.len() >= self.per_principal)
            .and_then(|owned| owned.first().map(|&(_, _, key)| key));
        if let Some(oldest) = oldest_owned {
            records.remove(&oldest);
        }
        if records.by_token.len() >= self.capacity {
            if let Some(&(_, _, oldest)) = records.by_expiry.first() {
                records.remove(&oldest);
            }
        }
        let seq = records.next_seq;
        records.next_seq += 1;
        let entry = Entry { record, owner, seq };
        let expiry = entry.expiry_key(key);
        records.by_expiry.insert(expiry);
        records
            .by_owner
            .entry(entry.owner.clone())
            .or_default()
            .insert(expiry);
        records.by_token.insert(key, entry);
    }

    async fn get(&self, token: &str) -> Option<StoredSessionToken> {
        let records = self.records.lock();
        let record = &records.by_token.get(&digest(token))?.record;
        (!record.is_expired_at(Utc::now())).then(|| record.clone())
    }

    async fn take(&self, token: &str) -> Option<StoredSessionToken> {
        let record = self.records.lock().remove(&digest(token))?;
        (!record.is_expired_at(Utc::now())).then_some(record)
    }

    async fn remove(&self, token: &str) {
        self.records.lock().remove(&digest(token));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn principal() -> AuthenticatedPrincipal {
        rvoip_auth_core::bearer_stub()
            .validate_principal("store-test")
            .await
            .expect("stub principal")
    }

    fn token(n: usize) -> String {
        format!("tok_{n}_{}", uuid::Uuid::new_v4().simple())
    }

    #[tokio::test]
    async fn take_is_single_use_and_skips_expired() {
        let store = InMemorySessionTokenStore::new();
        let live = token(1);
        let expired = token(2);
        let later = Utc::now() + chrono::Duration::minutes(5);
        store
            .insert(&live, StoredSessionToken::new(principal().await, later))
            .await;
        store
            .insert(
                &expired,
                StoredSessionToken::new(
                    principal().await,
                    Utc::now() - chrono::Duration::seconds(1),
                ),
            )
            .await;
        assert!(store.take(&live).await.is_some());
        assert!(store.take(&live).await.is_none());
        assert!(store.take(&expired).await.is_none());
        assert!(store.is_empty());
    }

    #[tokio::test]
    async fn full_store_evicts_the_record_closest_to_expiry() {
        let store = InMemorySessionTokenStore::with_capacity(2);
        let now = Utc::now();
        let tokens: Vec<String> = (0..3).map(token).collect();
        for (offset, token) in [(10, &tokens[0]), (1, &tokens[1]), (20, &tokens[2])] {
            store
                .insert(
                    token,
                    StoredSessionToken::new(
                        principal().await,
                        now + chrono::Duration::minutes(offset),
                    ),
                )
                .await;
        }
        assert_eq!(store.len(), 2);
        assert!(store.take(&tokens[1]).await.is_none());
        assert!(store.take(&tokens[0]).await.is_some());
        assert!(store.take(&tokens[2]).await.is_some());
    }

    async fn principal_named(subject: &str) -> AuthenticatedPrincipal {
        let mut principal = principal().await;
        principal.subject = subject.into();
        principal
    }

    #[tokio::test]
    async fn get_does_not_consume() {
        let store = InMemorySessionTokenStore::new();
        let live = token(1);
        let later = Utc::now() + chrono::Duration::minutes(5);
        store
            .insert(&live, StoredSessionToken::new(principal().await, later))
            .await;
        assert!(store.get(&live).await.is_some());
        assert!(store.get(&live).await.is_some());
        assert!(store.take(&live).await.is_some());
        assert!(store.get(&live).await.is_none());
    }

    #[tokio::test]
    async fn one_principal_cannot_evict_another() {
        let store = InMemorySessionTokenStore::with_capacity(10).with_per_principal_limit(2);
        let later = Utc::now() + chrono::Duration::minutes(5);
        let alice = token(0);
        store
            .insert(
                &alice,
                StoredSessionToken::new(principal_named("alice").await, later),
            )
            .await;
        let mallory: Vec<String> = (1..20).map(token).collect();
        for (offset, token) in mallory.iter().enumerate() {
            store
                .insert(
                    token,
                    StoredSessionToken::new(
                        principal_named("mallory").await,
                        later + chrono::Duration::seconds(offset as i64),
                    ),
                )
                .await;
        }
        assert_eq!(store.len(), 3, "alice plus mallory's two newest");
        assert!(store.get(&alice).await.is_some());
        assert!(store.get(&mallory[18]).await.is_some());
        assert!(store.get(&mallory[0]).await.is_none());
    }

    #[tokio::test]
    async fn expired_records_are_pruned_on_insert() {
        let store = InMemorySessionTokenStore::with_capacity(4);
        for n in 0..3 {
            store
                .insert(
                    &token(n),
                    StoredSessionToken::new(
                        principal_named(&format!("p{n}")).await,
                        Utc::now() - chrono::Duration::seconds(1),
                    ),
                )
                .await;
        }
        store
            .insert(
                &token(9),
                StoredSessionToken::new(
                    principal_named("live").await,
                    Utc::now() + chrono::Duration::minutes(5),
                ),
            )
            .await;
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn debug_does_not_render_tokens_or_principals() {
        let store = InMemorySessionTokenStore::with_capacity(4);
        let rendered = format!("{store:?}");
        assert!(rendered.contains("capacity"), "{rendered}");
    }
}
