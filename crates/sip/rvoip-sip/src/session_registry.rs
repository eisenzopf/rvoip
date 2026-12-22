//! Generation-qualified SIP session mappings.
//!
//! Admission, identifier reuse, and lifetime fencing belong exclusively to
//! `SessionLeaseAuthority`. This registry stores mappings for admitted
//! `SessionKey` values; it deliberately has no tombstone, timeout, capacity,
//! or generation policy of its own.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex, MutexGuard as StdMutexGuard};

use rvoip_core_traits::identity::AuthenticatedPrincipal;
use thiserror::Error;

use crate::auth::SipTransportSecurityContext;
use crate::session_lifecycle::{
    OperationGuard, SessionKey, SessionLeaseAuthority, SessionOperationError, SessionOperationKind,
};
use crate::types::{DialogId, IncomingCallInfo, MediaSessionId, SessionId};

/// Monotonic identity for one registry slot.
///
/// The revision is intentionally separate from the authority generation. A
/// generation may be removed and accidentally targeted by delayed cleanup;
/// requiring both values makes that cleanup conditional on the exact slot it
/// observed.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct RegistrySlotRevision(u64);

/// Retained exact identity for one generation-qualified registry slot.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct SessionRegistryHandle {
    key: SessionKey,
    slot_revision: RegistrySlotRevision,
}

impl SessionRegistryHandle {
    pub(crate) fn key(&self) -> &SessionKey {
        &self.key
    }

    pub(crate) fn session_id(&self) -> &SessionId {
        &self.key.session_id
    }

    pub(crate) fn slot_revision(&self) -> RegistrySlotRevision {
        self.slot_revision
    }

    /// Test-only construction of a later registry incarnation for the same
    /// authority generation. Production revisions remain registry-owned.
    #[cfg(test)]
    pub(crate) fn with_next_slot_revision_for_test(&self) -> Self {
        Self {
            key: self.key.clone(),
            slot_revision: RegistrySlotRevision(self.slot_revision.0.wrapping_add(1)),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct IndexOwner {
    key: SessionKey,
    slot_revision: RegistrySlotRevision,
}

#[derive(Default)]
struct MutationGate {
    occupied: StdMutex<bool>,
    available: Condvar,
}

impl MutationGate {
    fn acquire(self: &Arc<Self>) -> Result<MutationPermit, SessionRegistryError> {
        let mut occupied = self
            .occupied
            .lock()
            .map_err(|_| SessionRegistryError::Poisoned)?;
        while *occupied {
            occupied = self
                .available
                .wait(occupied)
                .map_err(|_| SessionRegistryError::Poisoned)?;
        }
        *occupied = true;
        Ok(MutationPermit {
            gate: Arc::clone(self),
        })
    }
}

/// Owned serialization permit for one exact session slot.
///
/// Authority operations may overlap, but their registry publications must
/// finalize or compensate in installation order. Otherwise a later failed
/// mutation could restore an earlier speculative value after that earlier
/// operation had already skipped its conditional rollback.
struct MutationPermit {
    gate: Arc<MutationGate>,
}

impl Drop for MutationPermit {
    fn drop(&mut self) {
        let mut occupied = match self.gate.occupied.lock() {
            Ok(occupied) => occupied,
            Err(poisoned) => poisoned.into_inner(),
        };
        *occupied = false;
        self.gate.available.notify_one();
    }
}

/// All inbound INVITE material is updated and observed as one session-bound
/// value. Fields remain optional for compatibility with event paths that do
/// not retain every item.
#[derive(Clone, Default)]
pub(crate) struct PendingInboundBundle {
    pub(crate) info: Option<IncomingCallInfo>,
    pub(crate) request: Option<Arc<rvoip_sip_core::Request>>,
    pub(crate) transport: Option<Arc<SipTransportSecurityContext>>,
    pub(crate) principal: Option<AuthenticatedPrincipal>,
}

#[derive(Clone)]
struct RegistryEntry {
    slot_revision: RegistrySlotRevision,
    mutation_gate: Arc<MutationGate>,
    dialog_id: Option<DialogId>,
    /// SIP wire Call-ID bound to `dialog_id` for optional observational
    /// correlation. Signaling routes by Dialog-ID; the `by_sip_call_id`
    /// trace index keeps every exact owner and fails closed when a wire
    /// Call-ID is ambiguous.
    sip_call_id: Option<String>,
    dialog_mutation_revision: u64,
    media_id: Option<MediaSessionId>,
    media_mutation_revision: u64,
    /// Generation fence of the current `media_id` association (media
    /// executor v2): true from the association's publication until it is
    /// cleared, replaced, rolled back or its slot removed, and never true
    /// again. See [`MediaIndexFence`].
    media_live: Option<Arc<AtomicBool>>,
    pending: PendingInboundBundle,
    pending_mutation_revision: u64,
}

/// Point `entry` at `media_id`, closing the previous association's fence
/// and opening a fresh one for the new association.
fn set_media_association(entry: &mut RegistryEntry, media_id: Option<MediaSessionId>) {
    close_media_fence(entry);
    entry.media_live = media_id.is_some().then(|| Arc::new(AtomicBool::new(true)));
    entry.media_id = media_id;
}

fn close_media_fence(entry: &mut RegistryEntry) {
    if let Some(live) = entry.media_live.take() {
        live.store(false, Ordering::Release);
    }
}

/// The generation fence of one exact media association, resolved by
/// [`SessionRegistry::media_index_fence_exact`] (media executor v2).
#[derive(Clone)]
pub(crate) struct MediaIndexFence {
    live: Arc<AtomicBool>,
    state: Arc<StdMutex<RegistryState>>,
}

impl MediaIndexFence {
    /// The association still stands and the registry is not poisoned: the
    /// conditions `get_media_handle_exact` adds to the authority check.
    #[inline]
    pub(crate) fn is_live(&self) -> bool {
        self.live.load(Ordering::Acquire) && !self.state.is_poisoned()
    }
}

#[derive(Default)]
struct RegistryState {
    entries: HashMap<SessionKey, RegistryEntry>,
    by_dialog: HashMap<DialogId, IndexOwner>,
    by_media: HashMap<MediaSessionId, IndexOwner>,
    /// Every exact slot currently bound to a wire Call-ID. A set rather than
    /// one owner: forked dialogs and delayed traces can share a Call-ID.
    by_sip_call_id: HashMap<String, HashSet<SessionRegistryHandle>>,
    next_slot_revision: u64,
    next_mutation_revision: u64,
}

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub(crate) enum SessionRegistryError {
    #[error("session registry mutex is poisoned")]
    Poisoned,
    #[error("session generation is no longer current")]
    StaleSession,
    #[error("session registry slot is missing")]
    SlotMissing,
    #[error("session registry slot revision does not match")]
    RevisionMismatch,
    #[error("session registry slot revision sequence is exhausted")]
    RevisionExhausted,
    #[error("dialog identifier is already owned by another registry slot")]
    DialogCollision,
    #[error("session registry slot already owns a dialog identifier")]
    DialogAlreadyMapped,
    #[error("media identifier is already owned by another registry slot")]
    MediaCollision,
    #[error("session registry slot already owns a media identifier")]
    MediaAlreadyMapped,
    #[error("session registry authority operation failed: {0}")]
    AuthorityOperation(SessionOperationError),
}

/// Exact, concurrent mappings for admitted SIP sessions.
///
/// A single synchronous mutex provides the commit boundary between an entry
/// bundle and both secondary indexes. Methods retain their historical async
/// signatures where compatibility requires it, but never hold this mutex
/// across an await.
#[cfg(test)]
type ExactMutationHook = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
pub struct SessionRegistry {
    authority: Arc<SessionLeaseAuthority>,
    state: Arc<StdMutex<RegistryState>>,
    /// Read-side copy of each slot's canonical media association, keyed by
    /// the exact slot (lifetime generation and slot revision). Published
    /// under the state mutex only once the forward slot and reverse index
    /// agree, and withdrawn before either changes, so per-frame lookups need
    /// not take the registry mutex.
    media_by_handle: Arc<dashmap::DashMap<SessionRegistryHandle, MediaSessionId>>,
    dialog_mapped_total: Arc<AtomicU64>,
    media_mapped_total: Arc<AtomicU64>,
    removed_total: Arc<AtomicU64>,
    remove_missing_total: Arc<AtomicU64>,
    #[cfg(test)]
    after_exact_mutation: Arc<StdMutex<Option<ExactMutationHook>>>,
}

/// Compensating receipt for a registry-side inbound-dialog commit.
///
/// External compatibility maps are intentionally updated only after the
/// registry mutex is released. The caller must finalize the receipt after
/// those updates succeed; dropping it restores the exact prior registry value
/// when no newer exact mutation superseded it.
#[must_use = "finalize the external commit or allow the receipt to compensate it"]
pub(crate) struct InboundDialogCommitReceipt {
    registry: SessionRegistry,
    key: SessionKey,
    revision: RegistrySlotRevision,
    installed_dialog: DialogId,
    installed_mutation_revision: u64,
    previous_dialog: Option<DialogId>,
    previous_sip_call_id: Option<String>,
    previous_dialog_mutation_revision: u64,
    previous_info: Option<IncomingCallInfo>,
    previous_pending_mutation_revision: u64,
    guard: Option<OperationGuard>,
    _mutation_permit: Option<MutationPermit>,
    armed: bool,
}

impl InboundDialogCommitReceipt {
    pub(crate) fn finalize(mut self) -> Result<(), SessionRegistryError> {
        let guard = self.guard.take().expect("armed receipt authority guard");
        match guard.finish() {
            Ok(()) => {
                self.armed = false;
                Ok(())
            }
            Err(failure) => {
                let error = failure.error();
                let rollback = self.registry.rollback_inbound_commit(
                    &self.key,
                    self.revision,
                    self.installed_dialog,
                    self.installed_mutation_revision,
                    self.previous_dialog,
                    self.previous_sip_call_id.take(),
                    self.previous_dialog_mutation_revision,
                    self.previous_info.take(),
                    self.previous_pending_mutation_revision,
                );
                failure.into_guard().finish_rollback();
                self.armed = false;
                rollback?;
                Err(SessionRegistryError::AuthorityOperation(error))
            }
        }
    }
}

impl Drop for InboundDialogCommitReceipt {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.registry.rollback_inbound_commit(
                &self.key,
                self.revision,
                self.installed_dialog,
                self.installed_mutation_revision,
                self.previous_dialog,
                self.previous_sip_call_id.take(),
                self.previous_dialog_mutation_revision,
                self.previous_info.take(),
                self.previous_pending_mutation_revision,
            );
            if let Some(guard) = self.guard.take() {
                guard.finish_rollback();
            }
            self.armed = false;
        }
    }
}

impl SessionRegistry {
    /// Compatibility constructor.
    ///
    /// Production coordinators must use [`Self::with_authority`] so admission
    /// and registry resolution share the same authority. A registry created by
    /// this constructor remains empty until its private authority admits a
    /// session, so legacy write calls fail closed rather than inventing a
    /// second lifetime.
    pub fn new() -> Self {
        Self::with_authority(SessionLeaseAuthority::new())
    }

    pub(crate) fn with_authority(authority: Arc<SessionLeaseAuthority>) -> Self {
        Self {
            authority,
            state: Arc::new(StdMutex::new(RegistryState::default())),
            media_by_handle: Arc::new(dashmap::DashMap::new()),
            dialog_mapped_total: Arc::new(AtomicU64::new(0)),
            media_mapped_total: Arc::new(AtomicU64::new(0)),
            removed_total: Arc::new(AtomicU64::new(0)),
            remove_missing_total: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            after_exact_mutation: Arc::new(StdMutex::new(None)),
        }
    }

    pub(crate) fn authority(&self) -> &Arc<SessionLeaseAuthority> {
        &self.authority
    }

    fn lock_state(&self) -> Result<StdMutexGuard<'_, RegistryState>, SessionRegistryError> {
        self.state
            .lock()
            .map_err(|_| SessionRegistryError::Poisoned)
    }

    fn allocate_revision_locked(
        state: &mut RegistryState,
    ) -> Result<RegistrySlotRevision, SessionRegistryError> {
        state.next_slot_revision = state
            .next_slot_revision
            .checked_add(1)
            .ok_or(SessionRegistryError::RevisionExhausted)?;
        Ok(RegistrySlotRevision(state.next_slot_revision))
    }

    fn allocate_mutation_revision_locked(
        state: &mut RegistryState,
    ) -> Result<u64, SessionRegistryError> {
        state.next_mutation_revision = state
            .next_mutation_revision
            .checked_add(1)
            .ok_or(SessionRegistryError::RevisionExhausted)?;
        Ok(state.next_mutation_revision)
    }

    #[cfg(test)]
    fn set_after_exact_mutation_hook(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        *self
            .after_exact_mutation
            .lock()
            .expect("exact mutation hook") = Some(hook);
    }

    #[cfg(test)]
    fn fire_after_exact_mutation_hook(&self) {
        let hook = self
            .after_exact_mutation
            .lock()
            .expect("exact mutation hook")
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(not(test))]
    fn fire_after_exact_mutation_hook(&self) {}

    fn finish_unmutated_operation<T>(
        guard: OperationGuard,
        value: T,
    ) -> Result<T, SessionRegistryError> {
        match guard.finish() {
            Ok(()) => Ok(value),
            Err(failure) => {
                let error = failure.error();
                failure.into_guard().finish_rollback();
                Err(SessionRegistryError::AuthorityOperation(error))
            }
        }
    }

    fn finish_exact_mutation<T>(
        &self,
        guard: OperationGuard,
        value: T,
        rollback: impl FnOnce(&mut RegistryState) -> Result<(), SessionRegistryError>,
    ) -> Result<T, SessionRegistryError> {
        self.fire_after_exact_mutation_hook();
        match guard.finish() {
            Ok(()) => Ok(value),
            Err(failure) => {
                let error = failure.error();
                let rollback_result = self.lock_state().and_then(|mut state| rollback(&mut state));
                failure.into_guard().finish_rollback();
                rollback_result?;
                Err(SessionRegistryError::AuthorityOperation(error))
            }
        }
    }

    fn validate_entry<'a>(
        state: &'a RegistryState,
        key: &SessionKey,
        revision: RegistrySlotRevision,
    ) -> Result<&'a RegistryEntry, SessionRegistryError> {
        let entry = state
            .entries
            .get(key)
            .ok_or(SessionRegistryError::SlotMissing)?;
        if entry.slot_revision != revision {
            return Err(SessionRegistryError::RevisionMismatch);
        }
        Ok(entry)
    }

    fn validate_entry_mut<'a>(
        state: &'a mut RegistryState,
        key: &SessionKey,
        revision: RegistrySlotRevision,
    ) -> Result<&'a mut RegistryEntry, SessionRegistryError> {
        let entry = state
            .entries
            .get_mut(key)
            .ok_or(SessionRegistryError::SlotMissing)?;
        if entry.slot_revision != revision {
            return Err(SessionRegistryError::RevisionMismatch);
        }
        Ok(entry)
    }

    fn acquire_mutation_permit(
        &self,
        key: &SessionKey,
        revision: RegistrySlotRevision,
    ) -> Result<MutationPermit, SessionRegistryError> {
        let gate = {
            let state = self.lock_state()?;
            Arc::clone(&Self::validate_entry(&state, key, revision)?.mutation_gate)
        };
        gate.acquire()
    }

    fn owner_matches(owner: &IndexOwner, key: &SessionKey, revision: RegistrySlotRevision) -> bool {
        owner.key == *key && owner.slot_revision == revision
    }

    fn unique_retained_sip_call_id_handle(
        state: &RegistryState,
        sip_call_id: &str,
    ) -> Option<SessionRegistryHandle> {
        let owners = state.by_sip_call_id.get(sip_call_id)?;
        if owners.len() != 1 {
            return None;
        }
        let owner = owners.iter().next()?;
        let entry = Self::validate_entry(state, &owner.key, owner.slot_revision).ok()?;
        (entry.sip_call_id.as_deref() == Some(sip_call_id)).then(|| owner.clone())
    }

    /// Set an exact slot's wire Call-ID and its trace index entry under the
    /// same mutex. Quiesced owners stay indexed until their slot is removed,
    /// so a late trace never sees a falsely unambiguous Call-ID.
    fn set_sip_call_id_locked(
        state: &mut RegistryState,
        key: &SessionKey,
        revision: RegistrySlotRevision,
        value: Option<String>,
    ) -> Result<(), SessionRegistryError> {
        let previous = Self::validate_entry_mut(state, key, revision)?
            .sip_call_id
            .take();
        let owner = SessionRegistryHandle {
            key: key.clone(),
            slot_revision: revision,
        };
        if let Some(previous) = previous {
            if let Some(owners) = state.by_sip_call_id.get_mut(&previous) {
                owners.remove(&owner);
                if owners.is_empty() {
                    state.by_sip_call_id.remove(&previous);
                }
            }
        }
        if let Some(value) = &value {
            state
                .by_sip_call_id
                .entry(value.clone())
                .or_default()
                .insert(owner);
        }
        Self::validate_entry_mut(state, key, revision)?.sip_call_id = value;
        Ok(())
    }

    fn authority_start_error(error: SessionOperationError) -> SessionRegistryError {
        match error {
            SessionOperationError::StaleGeneration => SessionRegistryError::StaleSession,
            other => SessionRegistryError::AuthorityOperation(other),
        }
    }

    /// Ensure one exact admitted generation has a registry slot.
    pub(crate) fn register_exact(
        &self,
        key: &SessionKey,
    ) -> Result<RegistrySlotRevision, SessionRegistryError> {
        let guard = self
            .authority
            .try_operation_exact(key, SessionOperationKind::StateTransition)
            .map_err(Self::authority_start_error)?;
        let mut state = match self.lock_state() {
            Ok(state) => state,
            Err(error) => {
                guard.finish_rollback();
                return Err(error);
            }
        };
        if let Some(entry) = state.entries.get(key) {
            let slot_revision = entry.slot_revision;
            drop(state);
            return Self::finish_unmutated_operation(guard, slot_revision);
        }
        let slot_revision = match Self::allocate_revision_locked(&mut state) {
            Ok(revision) => revision,
            Err(error) => {
                drop(state);
                guard.finish_rollback();
                return Err(error);
            }
        };
        state.entries.insert(
            key.clone(),
            RegistryEntry {
                slot_revision,
                mutation_gate: Arc::new(MutationGate::default()),
                dialog_id: None,
                sip_call_id: None,
                dialog_mutation_revision: 0,
                media_id: None,
                media_mutation_revision: 0,
                media_live: None,
                pending: PendingInboundBundle::default(),
                pending_mutation_revision: 0,
            },
        );

        // Keep the state mutex across authority finalization. A concurrent
        // registration must never observe an inserted slot before this exact
        // admission operation has either committed or removed it.
        self.fire_after_exact_mutation_hook();
        match guard.finish() {
            Ok(()) => Ok(slot_revision),
            Err(failure) => {
                let error = failure.error();
                if state
                    .entries
                    .get(key)
                    .is_some_and(|entry| entry.slot_revision == slot_revision)
                {
                    state.entries.remove(key);
                }
                drop(state);
                failure.into_guard().finish_rollback();
                Err(SessionRegistryError::AuthorityOperation(error))
            }
        }
    }

    pub(crate) fn register_handle_exact(
        &self,
        key: &SessionKey,
    ) -> Result<SessionRegistryHandle, SessionRegistryError> {
        self.register_exact(key)
            .map(|slot_revision| SessionRegistryHandle {
                key: key.clone(),
                slot_revision,
            })
    }

    #[cfg(test)]
    pub(crate) fn map_dialog_handle(
        &self,
        handle: &SessionRegistryHandle,
        dialog_id: DialogId,
    ) -> Result<(), SessionRegistryError> {
        self.map_dialog_exact(&handle.key, handle.slot_revision, dialog_id)
    }

    /// Atomically bind one exact outbound dialog and its SIP wire Call-ID.
    ///
    /// The Call-ID is observational metadata, not a routing key. Keeping it
    /// in the same registry revision as the Dialog-ID prevents trace
    /// correlation from observing a partially installed session identity.
    #[cfg(test)]
    pub(crate) fn map_dialog_identity_handle(
        &self,
        handle: &SessionRegistryHandle,
        dialog_id: DialogId,
        sip_call_id: String,
    ) -> Result<(), SessionRegistryError> {
        self.map_dialog_identity_exact(
            &handle.key,
            handle.slot_revision,
            dialog_id,
            Some(sip_call_id),
            true,
        )
    }

    /// Install the first outbound dialog identity for one exact session slot.
    ///
    /// Initial-INVITE ownership is insert-only: replacing an existing dialog
    /// in the same slot would orphan the prior lower-layer owner. Redirects
    /// must first retire the old exact mapping, after which a fresh resource
    /// may install its replacement.
    pub(crate) fn install_dialog_identity_handle(
        &self,
        handle: &SessionRegistryHandle,
        dialog_id: DialogId,
        sip_call_id: String,
    ) -> Result<(), SessionRegistryError> {
        self.map_dialog_identity_exact(
            &handle.key,
            handle.slot_revision,
            dialog_id,
            Some(sip_call_id),
            false,
        )
    }

    /// Clear only the exact dialog mapping installed for a retained slot.
    ///
    /// Managed-resource rollback may run after authority quiesce, so this
    /// deliberately validates the registry slot revision instead of requiring
    /// the generation to remain Active. The expected Dialog-ID makes delayed
    /// rollback conditional and unable to erase a later replacement mapping.
    pub(crate) fn clear_dialog_handle_retained(
        &self,
        handle: &SessionRegistryHandle,
        expected_dialog_id: DialogId,
    ) -> Result<bool, SessionRegistryError> {
        let _mutation_permit = self.acquire_mutation_permit(&handle.key, handle.slot_revision)?;
        let mut state = self.lock_state()?;
        let current = Self::validate_entry(&state, &handle.key, handle.slot_revision)?;
        if current.dialog_id != Some(expected_dialog_id) {
            return Ok(false);
        }

        let mutation_revision = Self::allocate_mutation_revision_locked(&mut state)?;
        if state
            .by_dialog
            .get(&expected_dialog_id)
            .is_some_and(|owner| Self::owner_matches(owner, &handle.key, handle.slot_revision))
        {
            state.by_dialog.remove(&expected_dialog_id);
        }
        Self::set_sip_call_id_locked(&mut state, &handle.key, handle.slot_revision, None)?;
        let entry = Self::validate_entry_mut(&mut state, &handle.key, handle.slot_revision)?;
        entry.dialog_id = None;
        entry.dialog_mutation_revision = mutation_revision;
        Ok(true)
    }

    /// Install the first media resource identity for one exact session slot.
    ///
    /// A second allocation must retire the old exact resource and registry
    /// association before publishing its replacement. Silently overwriting a
    /// live media identifier would detach cleanup from the lower allocation.
    pub(crate) fn install_media_handle(
        &self,
        handle: &SessionRegistryHandle,
        media_id: MediaSessionId,
    ) -> Result<(), SessionRegistryError> {
        self.map_media_identity_exact(&handle.key, handle.slot_revision, media_id, false)
    }

    /// Clear only the exact media association installed for a retained slot.
    ///
    /// Managed media release runs after quiesce as well as during an active
    /// cleanup transition, so this validates the retained slot revision and
    /// expected lower identifier without reopening lifecycle admission.
    pub(crate) fn clear_media_handle_retained(
        &self,
        handle: &SessionRegistryHandle,
        expected_media_id: &MediaSessionId,
    ) -> Result<bool, SessionRegistryError> {
        let _mutation_permit = self.acquire_mutation_permit(&handle.key, handle.slot_revision)?;
        let mut state = self.lock_state()?;
        let current = Self::validate_entry(&state, &handle.key, handle.slot_revision)?;
        if current.media_id.as_ref() != Some(expected_media_id) {
            return Ok(false);
        }

        let mutation_revision = Self::allocate_mutation_revision_locked(&mut state)?;
        self.media_by_handle.remove(handle);
        if state
            .by_media
            .get(expected_media_id)
            .is_some_and(|owner| Self::owner_matches(owner, &handle.key, handle.slot_revision))
        {
            state.by_media.remove(expected_media_id);
        }
        let entry = Self::validate_entry_mut(&mut state, &handle.key, handle.slot_revision)?;
        set_media_association(entry, None);
        entry.media_mutation_revision = mutation_revision;
        Ok(true)
    }

    pub(crate) fn remove_handle(
        &self,
        handle: &SessionRegistryHandle,
    ) -> Result<bool, SessionRegistryError> {
        self.remove_if(&handle.key, handle.slot_revision)
    }

    fn current_handle(
        &self,
        session_id: &SessionId,
    ) -> Result<(SessionKey, RegistrySlotRevision), SessionRegistryError> {
        let key = self
            .authority
            .current_key(session_id)
            .ok_or(SessionRegistryError::StaleSession)?;
        let revision = self.register_exact(&key)?;
        Ok((key, revision))
    }

    fn existing_current_handle(
        &self,
        session_id: &SessionId,
    ) -> Result<(SessionKey, RegistrySlotRevision), SessionRegistryError> {
        let key = self
            .authority
            .current_key(session_id)
            .ok_or(SessionRegistryError::StaleSession)?;
        let state = self.lock_state()?;
        let revision = state
            .entries
            .get(&key)
            .map(|entry| entry.slot_revision)
            .ok_or(SessionRegistryError::SlotMissing)?;
        Ok((key, revision))
    }

    pub(crate) fn map_dialog_exact(
        &self,
        key: &SessionKey,
        revision: RegistrySlotRevision,
        dialog_id: DialogId,
    ) -> Result<(), SessionRegistryError> {
        self.map_dialog_identity_exact(key, revision, dialog_id, None, true)
    }

    fn map_dialog_identity_exact(
        &self,
        key: &SessionKey,
        revision: RegistrySlotRevision,
        dialog_id: DialogId,
        sip_call_id: Option<String>,
        replace_existing: bool,
    ) -> Result<(), SessionRegistryError> {
        let guard = self
            .authority
            .try_operation_exact(key, SessionOperationKind::Signaling)
            .map_err(Self::authority_start_error)?;
        let mutation_permit = match self.acquire_mutation_permit(key, revision) {
            Ok(permit) => permit,
            Err(error) => {
                guard.finish_rollback();
                return Err(error);
            }
        };
        if let Err(error) = guard.ensure_current() {
            guard.finish_rollback();
            return Err(SessionRegistryError::AuthorityOperation(error));
        }
        let mutation = (|| {
            let mut state = self.lock_state()?;
            Self::validate_entry(&state, key, revision)?;
            if !replace_existing
                && state
                    .entries
                    .get(key)
                    .is_some_and(|entry| entry.dialog_id.is_some())
            {
                return Err(SessionRegistryError::DialogAlreadyMapped);
            }
            if let Some(owner) = state.by_dialog.get(&dialog_id) {
                if !Self::owner_matches(owner, key, revision) {
                    return Err(SessionRegistryError::DialogCollision);
                }
            }
            let (previous, previous_sip_call_id, previous_mutation_revision) = state
                .entries
                .get(key)
                .map(|entry| {
                    (
                        entry.dialog_id,
                        entry.sip_call_id.clone(),
                        entry.dialog_mutation_revision,
                    )
                })
                .expect("entry was validated under the same mutex");
            let installed_revision = Self::allocate_mutation_revision_locked(&mut state)?;
            if let Some(previous) = previous.filter(|previous| *previous != dialog_id) {
                if state
                    .by_dialog
                    .get(&previous)
                    .is_some_and(|owner| Self::owner_matches(owner, key, revision))
                {
                    state.by_dialog.remove(&previous);
                }
            }
            state.by_dialog.insert(
                dialog_id,
                IndexOwner {
                    key: key.clone(),
                    slot_revision: revision,
                },
            );
            Self::set_sip_call_id_locked(&mut state, key, revision, sip_call_id)?;
            let entry = Self::validate_entry_mut(&mut state, key, revision)?;
            entry.dialog_id = Some(dialog_id);
            entry.dialog_mutation_revision = installed_revision;
            Ok((
                previous,
                previous_sip_call_id,
                previous_mutation_revision,
                installed_revision,
            ))
        })();
        let (previous, previous_sip_call_id, previous_mutation_revision, installed_revision) =
            match mutation {
                Ok(result) => result,
                Err(error) => {
                    guard.finish_rollback();
                    return Err(error);
                }
            };
        self.dialog_mapped_total.fetch_add(1, Ordering::Relaxed);
        let rollback_key = key.clone();
        let result = self.finish_exact_mutation(guard, (), move |state| {
            let current = Self::validate_entry(state, &rollback_key, revision)?;
            if current.dialog_mutation_revision != installed_revision {
                return Ok(());
            }
            if state
                .by_dialog
                .get(&dialog_id)
                .is_some_and(|owner| Self::owner_matches(owner, &rollback_key, revision))
            {
                state.by_dialog.remove(&dialog_id);
            }
            let restored = previous.filter(|previous_dialog| {
                state
                    .by_dialog
                    .get(previous_dialog)
                    .is_none_or(|owner| Self::owner_matches(owner, &rollback_key, revision))
            });
            if let Some(previous_dialog) = restored {
                state.by_dialog.insert(
                    previous_dialog,
                    IndexOwner {
                        key: rollback_key.clone(),
                        slot_revision: revision,
                    },
                );
            }
            Self::set_sip_call_id_locked(state, &rollback_key, revision, previous_sip_call_id)?;
            let entry = Self::validate_entry_mut(state, &rollback_key, revision)?;
            entry.dialog_id = restored;
            entry.dialog_mutation_revision = previous_mutation_revision;
            Ok(())
        });
        drop(mutation_permit);
        result
    }

    pub(crate) fn map_media_exact(
        &self,
        key: &SessionKey,
        revision: RegistrySlotRevision,
        media_id: MediaSessionId,
    ) -> Result<(), SessionRegistryError> {
        self.map_media_identity_exact(key, revision, media_id, true)
    }

    fn map_media_identity_exact(
        &self,
        key: &SessionKey,
        revision: RegistrySlotRevision,
        media_id: MediaSessionId,
        replace_existing: bool,
    ) -> Result<(), SessionRegistryError> {
        let guard = self
            .authority
            .try_operation_exact(key, SessionOperationKind::Media)
            .map_err(Self::authority_start_error)?;
        let mutation_permit = match self.acquire_mutation_permit(key, revision) {
            Ok(permit) => permit,
            Err(error) => {
                guard.finish_rollback();
                return Err(error);
            }
        };
        if let Err(error) = guard.ensure_current() {
            guard.finish_rollback();
            return Err(SessionRegistryError::AuthorityOperation(error));
        }
        let mutation = (|| {
            let mut state = self.lock_state()?;
            Self::validate_entry(&state, key, revision)?;
            if !replace_existing
                && state
                    .entries
                    .get(key)
                    .is_some_and(|entry| entry.media_id.is_some())
            {
                return Err(SessionRegistryError::MediaAlreadyMapped);
            }
            if let Some(owner) = state.by_media.get(&media_id) {
                if !Self::owner_matches(owner, key, revision) {
                    return Err(SessionRegistryError::MediaCollision);
                }
            }
            let (previous, previous_mutation_revision) = state
                .entries
                .get(key)
                .map(|entry| (entry.media_id.clone(), entry.media_mutation_revision))
                .expect("entry was validated under the same mutex");
            let installed_revision = Self::allocate_mutation_revision_locked(&mut state)?;
            let handle = SessionRegistryHandle {
                key: key.clone(),
                slot_revision: revision,
            };
            self.media_by_handle.remove(&handle);
            if let Some(previous) = previous.as_ref().filter(|previous| *previous != &media_id) {
                if state
                    .by_media
                    .get(previous)
                    .is_some_and(|owner| Self::owner_matches(owner, key, revision))
                {
                    state.by_media.remove(previous);
                }
            }
            state.by_media.insert(
                media_id.clone(),
                IndexOwner {
                    key: key.clone(),
                    slot_revision: revision,
                },
            );
            let entry = Self::validate_entry_mut(&mut state, key, revision)?;
            set_media_association(entry, Some(media_id.clone()));
            entry.media_mutation_revision = installed_revision;
            self.media_by_handle.insert(handle, media_id.clone());
            Ok((previous, previous_mutation_revision, installed_revision))
        })();
        let (previous, previous_mutation_revision, installed_revision) = match mutation {
            Ok(result) => result,
            Err(error) => {
                guard.finish_rollback();
                return Err(error);
            }
        };
        self.media_mapped_total.fetch_add(1, Ordering::Relaxed);
        let rollback_key = key.clone();
        let media_by_handle = Arc::clone(&self.media_by_handle);
        let result = self.finish_exact_mutation(guard, (), move |state| {
            let current = Self::validate_entry(state, &rollback_key, revision)?;
            if current.media_mutation_revision != installed_revision {
                return Ok(());
            }
            let handle = SessionRegistryHandle {
                key: rollback_key.clone(),
                slot_revision: revision,
            };
            media_by_handle.remove(&handle);
            if state
                .by_media
                .get(&media_id)
                .is_some_and(|owner| Self::owner_matches(owner, &rollback_key, revision))
            {
                state.by_media.remove(&media_id);
            }
            let restored = previous.filter(|previous_media| {
                state
                    .by_media
                    .get(previous_media)
                    .is_none_or(|owner| Self::owner_matches(owner, &rollback_key, revision))
            });
            if let Some(previous_media) = restored.as_ref() {
                state.by_media.insert(
                    previous_media.clone(),
                    IndexOwner {
                        key: rollback_key.clone(),
                        slot_revision: revision,
                    },
                );
            }
            let entry = Self::validate_entry_mut(state, &rollback_key, revision)?;
            set_media_association(entry, restored.clone());
            entry.media_mutation_revision = previous_mutation_revision;
            if let Some(media_id) = restored {
                media_by_handle.insert(handle, media_id);
            }
            Ok(())
        });
        drop(mutation_permit);
        result
    }

    pub(crate) fn commit_inbound_dialog_exact(
        &self,
        key: &SessionKey,
        revision: RegistrySlotRevision,
        dialog_id: DialogId,
        info: IncomingCallInfo,
    ) -> Result<InboundDialogCommitReceipt, SessionRegistryError> {
        let guard = self
            .authority
            .try_operation_exact(key, SessionOperationKind::StateTransition)
            .map_err(Self::authority_start_error)?;
        let mutation_permit = match self.acquire_mutation_permit(key, revision) {
            Ok(permit) => permit,
            Err(error) => {
                guard.finish_rollback();
                return Err(error);
            }
        };
        let mutation = (|| {
            guard
                .ensure_current()
                .map_err(SessionRegistryError::AuthorityOperation)?;
            let mut state = self.lock_state()?;
            Self::validate_entry(&state, key, revision)?;
            if let Some(owner) = state.by_dialog.get(&dialog_id) {
                if !Self::owner_matches(owner, key, revision) {
                    return Err(SessionRegistryError::DialogCollision);
                }
            }
            let (
                previous_dialog,
                previous_sip_call_id,
                previous_dialog_mutation_revision,
                previous_info,
                previous_pending_mutation_revision,
            ) = state
                .entries
                .get(key)
                .map(|entry| {
                    (
                        entry.dialog_id,
                        entry.sip_call_id.clone(),
                        entry.dialog_mutation_revision,
                        entry.pending.info.clone(),
                        entry.pending_mutation_revision,
                    )
                })
                .expect("entry was validated under the same mutex");
            let installed_mutation_revision = Self::allocate_mutation_revision_locked(&mut state)?;
            if let Some(previous) = previous_dialog.filter(|previous| *previous != dialog_id) {
                if state
                    .by_dialog
                    .get(&previous)
                    .is_some_and(|owner| Self::owner_matches(owner, key, revision))
                {
                    state.by_dialog.remove(&previous);
                }
            }
            state.by_dialog.insert(
                dialog_id,
                IndexOwner {
                    key: key.clone(),
                    slot_revision: revision,
                },
            );
            Self::set_sip_call_id_locked(&mut state, key, revision, Some(info.call_id.clone()))?;
            let entry = Self::validate_entry_mut(&mut state, key, revision)?;
            entry.dialog_id = Some(dialog_id);
            entry.dialog_mutation_revision = installed_mutation_revision;
            entry.pending.info = Some(info);
            entry.pending_mutation_revision = installed_mutation_revision;
            self.dialog_mapped_total.fetch_add(1, Ordering::Relaxed);
            Ok((
                previous_dialog,
                previous_sip_call_id,
                previous_dialog_mutation_revision,
                previous_info,
                previous_pending_mutation_revision,
                installed_mutation_revision,
            ))
        })();
        let (
            previous_dialog,
            previous_sip_call_id,
            previous_dialog_mutation_revision,
            previous_info,
            previous_pending_mutation_revision,
            installed_mutation_revision,
        ) = match mutation {
            Ok(previous) => previous,
            Err(error) => {
                guard.finish_rollback();
                return Err(error);
            }
        };
        Ok(InboundDialogCommitReceipt {
            registry: self.clone(),
            key: key.clone(),
            revision,
            installed_dialog: dialog_id,
            installed_mutation_revision,
            previous_dialog,
            previous_sip_call_id,
            previous_dialog_mutation_revision,
            previous_info,
            previous_pending_mutation_revision,
            guard: Some(guard),
            _mutation_permit: Some(mutation_permit),
            armed: true,
        })
    }

    // The flat argument list is the exact immutable rollback snapshot captured
    // before the transactional registry mutation.
    #[allow(clippy::too_many_arguments)]
    fn rollback_inbound_commit(
        &self,
        key: &SessionKey,
        revision: RegistrySlotRevision,
        installed_dialog: DialogId,
        installed_mutation_revision: u64,
        previous_dialog: Option<DialogId>,
        previous_sip_call_id: Option<String>,
        previous_dialog_mutation_revision: u64,
        previous_info: Option<IncomingCallInfo>,
        previous_pending_mutation_revision: u64,
    ) -> Result<bool, SessionRegistryError> {
        let mut state = self.lock_state()?;
        let entry = Self::validate_entry(&state, key, revision)?;
        let rollback_dialog = entry.dialog_mutation_revision == installed_mutation_revision;
        let rollback_pending = entry.pending_mutation_revision == installed_mutation_revision;
        if !rollback_dialog && !rollback_pending {
            return Ok(false);
        }
        let restored_dialog = if rollback_dialog {
            if state
                .by_dialog
                .get(&installed_dialog)
                .is_some_and(|owner| Self::owner_matches(owner, key, revision))
            {
                state.by_dialog.remove(&installed_dialog);
            }
            let restored =
                previous_dialog.filter(|dialog_id| match state.by_dialog.get(dialog_id) {
                    Some(owner) => Self::owner_matches(owner, key, revision),
                    None => true,
                });
            if let Some(dialog_id) = restored {
                state.by_dialog.insert(
                    dialog_id,
                    IndexOwner {
                        key: key.clone(),
                        slot_revision: revision,
                    },
                );
            }
            restored
        } else {
            None
        };
        if rollback_dialog {
            Self::set_sip_call_id_locked(&mut state, key, revision, previous_sip_call_id)?;
        }
        let entry = Self::validate_entry_mut(&mut state, key, revision)?;
        if rollback_dialog {
            entry.dialog_id = restored_dialog;
            entry.dialog_mutation_revision = previous_dialog_mutation_revision;
        }
        if rollback_pending {
            entry.pending.info = previous_info;
            entry.pending_mutation_revision = previous_pending_mutation_revision;
        }
        Ok(true)
    }

    pub(crate) fn store_pending_bundle_exact(
        &self,
        key: &SessionKey,
        revision: RegistrySlotRevision,
        pending: PendingInboundBundle,
    ) -> Result<(), SessionRegistryError> {
        self.mutate_pending_exact(key, revision, move |current| *current = pending)
    }

    fn mutate_pending_exact<R>(
        &self,
        key: &SessionKey,
        revision: RegistrySlotRevision,
        mutate: impl FnOnce(&mut PendingInboundBundle) -> R,
    ) -> Result<R, SessionRegistryError> {
        let guard = self
            .authority
            .try_operation_exact(key, SessionOperationKind::EventDispatch)
            .map_err(Self::authority_start_error)?;
        let mutation_permit = match self.acquire_mutation_permit(key, revision) {
            Ok(permit) => permit,
            Err(error) => {
                guard.finish_rollback();
                return Err(error);
            }
        };
        if let Err(error) = guard.ensure_current() {
            guard.finish_rollback();
            return Err(SessionRegistryError::AuthorityOperation(error));
        }
        let mutation = (|| {
            let mut state = self.lock_state()?;
            let entry = Self::validate_entry(&state, key, revision)?;
            let previous = entry.pending.clone();
            let previous_mutation_revision = entry.pending_mutation_revision;
            let installed_revision = Self::allocate_mutation_revision_locked(&mut state)?;
            let entry = Self::validate_entry_mut(&mut state, key, revision)?;
            let value = mutate(&mut entry.pending);
            entry.pending_mutation_revision = installed_revision;
            Ok((
                value,
                previous,
                previous_mutation_revision,
                installed_revision,
            ))
        })();
        let (value, previous, previous_mutation_revision, installed_revision) = match mutation {
            Ok(result) => result,
            Err(error) => {
                guard.finish_rollback();
                return Err(error);
            }
        };
        let rollback_key = key.clone();
        let result = self.finish_exact_mutation(guard, value, move |state| {
            let current = Self::validate_entry(state, &rollback_key, revision)?;
            if current.pending_mutation_revision != installed_revision {
                return Ok(());
            }
            let entry = Self::validate_entry_mut(state, &rollback_key, revision)?;
            entry.pending = previous;
            entry.pending_mutation_revision = previous_mutation_revision;
            Ok(())
        });
        drop(mutation_permit);
        result
    }

    pub(crate) fn pending_bundle_exact(
        &self,
        key: &SessionKey,
        revision: RegistrySlotRevision,
    ) -> Result<PendingInboundBundle, SessionRegistryError> {
        if !self.authority.is_current(key) {
            return Err(SessionRegistryError::StaleSession);
        }
        let state = self.lock_state()?;
        Ok(Self::validate_entry(&state, key, revision)?.pending.clone())
    }

    /// Resolve the complete generation- and slot-qualified owner of a live
    /// dialog mapping. Callers that cross an await must retain this handle and
    /// revalidate the same dialog afterward; returning only a raw session ID
    /// would allow a replacement lifetime to be selected accidentally.
    pub(crate) fn get_handle_by_dialog_exact(
        &self,
        dialog_id: &DialogId,
    ) -> Option<SessionRegistryHandle> {
        let owner = self.lock_state().ok()?.by_dialog.get(dialog_id).cloned()?;
        if !self.authority.is_current(&owner.key) {
            return None;
        }
        let state = self.lock_state().ok()?;
        let entry = state.entries.get(&owner.key)?;
        (entry.slot_revision == owner.slot_revision && entry.dialog_id.as_ref() == Some(dialog_id))
            .then_some(SessionRegistryHandle {
                key: owner.key,
                slot_revision: owner.slot_revision,
            })
    }

    /// Resolve observational SIP wire correlation to one exact live session.
    ///
    /// Call-ID alone is not a signaling route: forked dialogs and delayed
    /// traces can legitimately make it ambiguous. The optional trace path
    /// therefore indexes every retained exact slot by Call-ID, returns no
    /// owner unless exactly one slot matches, and
    /// then requires that same generation to remain current.
    pub(crate) fn get_handle_by_sip_call_id_exact(
        &self,
        sip_call_id: &str,
    ) -> Option<SessionRegistryHandle> {
        let candidate = {
            let state = self.lock_state().ok()?;
            Self::unique_retained_sip_call_id_handle(&state, sip_call_id)?
        };
        if !self.authority.is_current(candidate.key()) {
            return None;
        }
        let state = self.lock_state().ok()?;
        (Self::unique_retained_sip_call_id_handle(&state, sip_call_id)? == candidate)
            .then_some(candidate)
    }

    pub(crate) fn get_key_by_dialog_exact(&self, dialog_id: &DialogId) -> Option<SessionKey> {
        self.get_handle_by_dialog_exact(dialog_id)
            .map(|handle| handle.key)
    }

    pub(crate) fn get_key_by_media_exact(&self, media_id: &MediaSessionId) -> Option<SessionKey> {
        let owner = self.lock_state().ok()?.by_media.get(media_id).cloned()?;
        if !self.authority.is_current(&owner.key) {
            return None;
        }
        let state = self.lock_state().ok()?;
        let entry = state.entries.get(&owner.key)?;
        (entry.slot_revision == owner.slot_revision && entry.media_id.as_ref() == Some(media_id))
            .then_some(owner.key)
    }

    pub(crate) fn get_dialog_exact(
        &self,
        key: &SessionKey,
        revision: RegistrySlotRevision,
    ) -> Option<DialogId> {
        self.get_dialog_handle_exact(&SessionRegistryHandle {
            key: key.clone(),
            slot_revision: revision,
        })
    }

    /// Resolve the canonical forward dialog mapping for one exact live slot.
    ///
    /// Both the slot entry and reverse index must identify the same owner. A
    /// caller retains `handle` across any later await and re-resolves afterward
    /// when it needs to prove that cleanup or raw-ID reuse did not intervene.
    pub(crate) fn get_dialog_handle_exact(
        &self,
        handle: &SessionRegistryHandle,
    ) -> Option<DialogId> {
        if !self.authority.is_current(handle.key()) {
            return None;
        }
        let state = self.lock_state().ok()?;
        let entry = Self::validate_entry(&state, handle.key(), handle.slot_revision()).ok()?;
        let dialog_id = entry.dialog_id?;
        state
            .by_dialog
            .get(&dialog_id)
            .is_some_and(|owner| Self::owner_matches(owner, handle.key(), handle.slot_revision()))
            .then_some(dialog_id)
    }

    /// Read the dialog mapping retained by one exact registry slot during
    /// lifecycle cleanup.
    ///
    /// Unlike [`Self::get_dialog_exact`], this lookup deliberately does not
    /// require the authority generation to remain active: cleanup begins only
    /// after quiesce. The retained handle still fences both generation and
    /// slot revision, and the reverse index must name that same exact owner,
    /// so a removed slot or raw-ID replacement fails closed.
    pub(crate) fn get_dialog_retained_exact(
        &self,
        handle: &SessionRegistryHandle,
    ) -> Option<DialogId> {
        let state = self.lock_state().ok()?;
        let entry = Self::validate_entry(&state, handle.key(), handle.slot_revision()).ok()?;
        let dialog_id = entry.dialog_id?;
        state
            .by_dialog
            .get(&dialog_id)
            .is_some_and(|owner| Self::owner_matches(owner, handle.key(), handle.slot_revision()))
            .then_some(dialog_id)
    }

    pub(crate) fn get_media_exact(
        &self,
        key: &SessionKey,
        revision: RegistrySlotRevision,
    ) -> Option<MediaSessionId> {
        self.get_media_handle_exact(&SessionRegistryHandle {
            key: key.clone(),
            slot_revision: revision,
        })
    }

    /// Resolve the canonical forward media association for one exact live
    /// slot, requiring the forward slot and reverse index to agree.
    ///
    /// Reads the association published at the commit boundary instead of
    /// taking the registry mutex on every audio frame. Every mutation
    /// withdraws it before changing canonical state and republishes it only
    /// once the forward slot and reverse index agree. The authority check
    /// and the fail-closed poison check remain.
    pub(crate) fn get_media_handle_exact(
        &self,
        handle: &SessionRegistryHandle,
    ) -> Option<MediaSessionId> {
        if self.state.is_poisoned() || !self.authority.is_current(handle.key()) {
            return None;
        }
        let media_id = self.media_by_handle.get(handle)?.value().clone();
        (!self.state.is_poisoned()).then_some(media_id)
    }

    /// [`Self::get_media_handle_exact`] plus the association's generation
    /// fence and the lifetime's authority liveness, resolved once so a
    /// per-frame caller (a cached TX path) can re-check them with atomic
    /// loads. `None` exactly where `get_media_handle_exact` returns `None`.
    pub(crate) fn media_index_fence_exact(
        &self,
        handle: &SessionRegistryHandle,
    ) -> Option<(
        MediaSessionId,
        MediaIndexFence,
        crate::session_lifecycle::AuthorityLiveness,
    )> {
        // The authority fence first: it only ever closes, so if it is still
        // open after the exact read below, that read is current.
        let liveness = self.authority.liveness(handle.key())?;
        let (media_id, live) = {
            let state = self.lock_state().ok()?;
            let entry = Self::validate_entry(&state, handle.key(), handle.slot_revision()).ok()?;
            let media_id = entry.media_id.clone()?;
            let live = Arc::clone(entry.media_live.as_ref()?);
            let owned = state.by_media.get(&media_id).is_some_and(|owner| {
                Self::owner_matches(owner, handle.key(), handle.slot_revision())
            });
            if !owned {
                return None;
            }
            (media_id, live)
        };
        let fence = MediaIndexFence {
            live,
            state: Arc::clone(&self.state),
        };
        (fence.is_live() && liveness.is_current()).then_some((media_id, fence, liveness))
    }

    /// Read the media association retained by one exact registry slot during
    /// lifecycle cleanup, after ordinary current-generation reads are closed.
    pub(crate) fn get_media_retained_exact(
        &self,
        handle: &SessionRegistryHandle,
    ) -> Option<MediaSessionId> {
        let state = self.lock_state().ok()?;
        let entry = Self::validate_entry(&state, handle.key(), handle.slot_revision()).ok()?;
        let media_id = entry.media_id.clone()?;
        state
            .by_media
            .get(&media_id)
            .is_some_and(|owner| Self::owner_matches(owner, handle.key(), handle.slot_revision()))
            .then_some(media_id)
    }

    /// Remove only the exact slot observed by its caller. This is valid after
    /// authority quiesce, so it intentionally does not require `is_current`.
    pub(crate) fn remove_if(
        &self,
        key: &SessionKey,
        revision: RegistrySlotRevision,
    ) -> Result<bool, SessionRegistryError> {
        let mutation_gate = {
            let state = self.lock_state()?;
            let Some(entry) = state.entries.get(key) else {
                self.remove_missing_total.fetch_add(1, Ordering::Relaxed);
                return Ok(false);
            };
            if entry.slot_revision != revision {
                self.remove_missing_total.fetch_add(1, Ordering::Relaxed);
                return Ok(false);
            }
            Arc::clone(&entry.mutation_gate)
        };
        let _mutation_permit = mutation_gate.acquire()?;
        let mut state = self.lock_state()?;
        let Some(entry) = state.entries.get(key) else {
            self.remove_missing_total.fetch_add(1, Ordering::Relaxed);
            return Ok(false);
        };
        if entry.slot_revision != revision {
            self.remove_missing_total.fetch_add(1, Ordering::Relaxed);
            return Ok(false);
        }
        self.media_by_handle.remove(&SessionRegistryHandle {
            key: key.clone(),
            slot_revision: revision,
        });
        Self::set_sip_call_id_locked(&mut state, key, revision, None)?;
        let mut entry = state
            .entries
            .remove(key)
            .expect("entry was checked under the same mutex");
        close_media_fence(&mut entry);
        if let Some(dialog_id) = entry.dialog_id {
            if state
                .by_dialog
                .get(&dialog_id)
                .is_some_and(|owner| Self::owner_matches(owner, key, revision))
            {
                state.by_dialog.remove(&dialog_id);
            }
        }
        if let Some(media_id) = entry.media_id {
            if state
                .by_media
                .get(&media_id)
                .is_some_and(|owner| Self::owner_matches(owner, key, revision))
            {
                state.by_media.remove(&media_id);
            }
        }
        self.removed_total.fetch_add(1, Ordering::Relaxed);
        Ok(true)
    }

    fn unique_active_handle(&self) -> Option<(SessionKey, RegistrySlotRevision)> {
        let candidates: Vec<_> = self
            .lock_state()
            .ok()?
            .entries
            .iter()
            .map(|(key, entry)| (key.clone(), entry.slot_revision))
            .collect();
        let mut active = candidates
            .into_iter()
            .filter(|(key, _)| self.authority.is_current(key));
        let only = active.next()?;
        active.next().is_none().then_some(only)
    }

    // --- Compatibility surface. Raw identifiers resolve through the shared
    // authority and therefore fail closed after quiesce or generation reuse.

    pub async fn map_dialog(&self, session_id: SessionId, dialog_id: DialogId) {
        if !self.map_dialog_checked(session_id, dialog_id).await {
            tracing::warn!("session registry rejected non-current dialog mapping");
        }
    }

    pub(crate) async fn map_dialog_checked(
        &self,
        session_id: SessionId,
        dialog_id: DialogId,
    ) -> bool {
        let Ok((key, revision)) = self.current_handle(&session_id) else {
            return false;
        };
        self.map_dialog_exact(&key, revision, dialog_id).is_ok()
    }

    pub async fn map_media(&self, session_id: SessionId, media_id: MediaSessionId) {
        if !self.map_media_checked(session_id, media_id).await {
            tracing::warn!("session registry rejected non-current media mapping");
        }
    }

    pub(crate) async fn map_media_checked(
        &self,
        session_id: SessionId,
        media_id: MediaSessionId,
    ) -> bool {
        let Ok((key, revision)) = self.current_handle(&session_id) else {
            return false;
        };
        self.map_media_exact(&key, revision, media_id).is_ok()
    }

    pub async fn get_session_by_dialog(&self, dialog_id: &DialogId) -> Option<SessionId> {
        self.get_key_by_dialog_exact(dialog_id)
            .map(|key| key.session_id)
    }

    pub async fn get_session_by_media(&self, media_id: &MediaSessionId) -> Option<SessionId> {
        self.get_key_by_media_exact(media_id)
            .map(|key| key.session_id)
    }

    pub async fn get_dialog_by_session(&self, session_id: &SessionId) -> Option<DialogId> {
        let (key, revision) = self.existing_current_handle(session_id).ok()?;
        self.get_dialog_exact(&key, revision)
    }

    pub async fn get_media_by_session(&self, session_id: &SessionId) -> Option<MediaSessionId> {
        let (key, revision) = self.existing_current_handle(session_id).ok()?;
        self.get_media_exact(&key, revision)
    }

    pub async fn remove_session(&self, session_id: &SessionId) {
        let Ok((key, revision)) = self.existing_current_handle(session_id) else {
            self.remove_missing_total.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let _ = self.remove_if(&key, revision);
    }

    #[cfg(feature = "perf-tests")]
    pub(crate) fn perf_lifecycle_counts(&self) -> serde_json::Value {
        serde_json::json!({
            "dialog_mapped_total": self.dialog_mapped_total.load(Ordering::Relaxed),
            "media_mapped_total": self.media_mapped_total.load(Ordering::Relaxed),
            "removed_total": self.removed_total.load(Ordering::Relaxed),
            "remove_missing_total": self.remove_missing_total.load(Ordering::Relaxed),
        })
    }

    /// Live canonical media associations, exposed only to the release-gate
    /// diagnostic snapshot. This is a registry count, not another projection.
    #[cfg(feature = "perf-tests")]
    pub(crate) fn media_mapping_count(&self) -> usize {
        self.lock_state()
            .map(|state| state.by_media.len())
            .unwrap_or_default()
    }

    /// Live registry-owned slots and exact protocol associations. The values
    /// are private release-gate diagnostics, not a second routing index.
    #[cfg(feature = "perf-tests")]
    pub(crate) fn perf_retention_counts(&self) -> serde_json::Value {
        match self.lock_state() {
            Ok(state) => serde_json::json!({
                "entries": state.entries.len(),
                "dialog_mappings": state.by_dialog.len(),
                "media_mappings": state.by_media.len(),
                "sip_call_id_mappings": state.by_sip_call_id.len(),
                "lock_poisoned": false,
            }),
            Err(_) => serde_json::json!({
                "entries": null,
                "dialog_mappings": null,
                "media_mappings": null,
                "sip_call_id_mappings": null,
                "lock_poisoned": true,
            }),
        }
    }

    pub async fn contains_session(&self, session_id: &SessionId) -> bool {
        self.existing_current_handle(session_id).is_ok()
    }

    pub async fn session_count(&self) -> usize {
        let Ok(state) = self.lock_state() else {
            return 0;
        };
        let keys: Vec<_> = state.entries.keys().cloned().collect();
        drop(state);
        keys.iter()
            .filter(|key| self.authority.is_current(key))
            .count()
    }

    pub async fn clear(&self) {
        let Ok(mut state) = self.lock_state() else {
            return;
        };
        let removed = state.entries.len() as u64;
        self.media_by_handle.clear();
        // Every published association's fence closes with it.
        for entry in state.entries.values_mut() {
            close_media_fence(entry);
        }
        state.entries.clear();
        state.by_dialog.clear();
        state.by_media.clear();
        state.by_sip_call_id.clear();
        self.removed_total.fetch_add(removed, Ordering::Relaxed);
    }

    pub async fn store_pending_incoming_call(
        &self,
        session_id: SessionId,
        info: IncomingCallInfo,
    ) -> bool {
        let Ok((key, revision)) = self.existing_current_handle(&session_id) else {
            return false;
        };
        self.mutate_pending_exact(&key, revision, move |pending| pending.info = Some(info))
            .is_ok()
    }

    pub async fn take_pending_incoming_call(
        &self,
        session_id: &SessionId,
    ) -> Option<IncomingCallInfo> {
        let (key, revision) = self.existing_current_handle(session_id).ok()?;
        self.mutate_pending_exact(&key, revision, |pending| pending.info.take())
            .ok()
            .flatten()
    }

    pub async fn store_pending_incoming_request(
        &self,
        session_id: &SessionId,
        request: Arc<rvoip_sip_core::Request>,
    ) -> bool {
        let Ok((key, revision)) = self.existing_current_handle(session_id) else {
            return false;
        };
        self.mutate_pending_exact(&key, revision, move |pending| {
            pending.request = Some(request)
        })
        .is_ok()
    }

    pub async fn store_pending_incoming_transport(
        &self,
        session_id: &SessionId,
        transport: SipTransportSecurityContext,
    ) -> bool {
        let Ok((key, revision)) = self.existing_current_handle(session_id) else {
            return false;
        };
        self.mutate_pending_exact(&key, revision, move |pending| {
            pending.transport = Some(Arc::new(transport))
        })
        .is_ok()
    }

    pub async fn peek_pending_incoming_request(&self) -> Option<Arc<rvoip_sip_core::Request>> {
        let (key, revision) = self.unique_active_handle()?;
        self.pending_bundle_exact(&key, revision).ok()?.request
    }

    pub async fn peek_pending_incoming_transport(
        &self,
    ) -> Option<Arc<SipTransportSecurityContext>> {
        let (key, revision) = self.unique_active_handle()?;
        self.pending_bundle_exact(&key, revision).ok()?.transport
    }

    pub async fn take_pending_incoming_request(&self) -> Option<Arc<rvoip_sip_core::Request>> {
        let (key, revision) = self.unique_active_handle()?;
        self.mutate_pending_exact(&key, revision, |pending| pending.request.take())
            .ok()
            .flatten()
    }

    pub async fn take_pending_incoming_transport(
        &self,
    ) -> Option<Arc<SipTransportSecurityContext>> {
        let (key, revision) = self.unique_active_handle()?;
        self.mutate_pending_exact(&key, revision, |pending| pending.transport.take())
            .ok()
            .flatten()
    }
}

impl Default for SessionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use rvoip_core_traits::identity::{AuthenticationMethod, IdentityAssurance};
    use rvoip_sip_core::{Method, Request, Uri};

    use super::*;

    struct Admitted {
        authority: Arc<SessionLeaseAuthority>,
        registry: SessionRegistry,
        _leases: Vec<crate::session_lifecycle::SessionLease>,
    }

    impl Admitted {
        fn sessions(ids: &[&str]) -> (Self, Vec<SessionKey>) {
            let authority = SessionLeaseAuthority::new();
            let registry = SessionRegistry::with_authority(Arc::clone(&authority));
            let leases: Vec<_> = ids
                .iter()
                .map(|id| authority.admit(SessionId::from(*id)).expect("admission"))
                .collect();
            let keys = leases.iter().map(|lease| lease.key().clone()).collect();
            (
                Self {
                    authority,
                    registry,
                    _leases: leases,
                },
                keys,
            )
        }
    }

    fn incoming(session_id: SessionId, dialog_id: DialogId, marker: &str) -> IncomingCallInfo {
        IncomingCallInfo {
            session_id,
            dialog_id,
            from: format!("sip:{marker}@example.test"),
            to: "sip:bridge@example.test".to_string(),
            call_id: format!("{marker}@example.test"),
            p_asserted_identity: None,
        }
    }

    fn request(marker: &str) -> Arc<Request> {
        let uri = Uri::from_str(&format!("sip:{marker}@example.test")).expect("URI");
        Arc::new(Request::new(Method::Invite, uri))
    }

    fn principal(marker: &str) -> AuthenticatedPrincipal {
        AuthenticatedPrincipal {
            subject: marker.to_string(),
            tenant: Some(format!("tenant-{marker}")),
            scopes: vec!["call:attach".to_string()],
            issuer: Some("registry-test".to_string()),
            expires_at: None,
            method: AuthenticationMethod::Bearer,
            assurance: IdentityAssurance::Anonymous,
            trusted_network: None,
        }
    }

    #[tokio::test]
    async fn two_interleaved_calls_remain_isolated() {
        let (fixture, keys) = Admitted::sessions(&["call-a", "call-b"]);
        let registry = &fixture.registry;
        let revision_a = registry.register_exact(&keys[0]).expect("slot A");
        let revision_b = registry.register_exact(&keys[1]).expect("slot B");
        let dialog_a = DialogId::new();
        let dialog_b = DialogId::new();
        let media_a = MediaSessionId::new_v4();
        let media_b = MediaSessionId::new_v4();

        registry
            .map_dialog_exact(&keys[0], revision_a, dialog_a)
            .expect("dialog A");
        registry
            .map_media_exact(&keys[1], revision_b, media_b.clone())
            .expect("media B");
        registry
            .map_dialog_exact(&keys[1], revision_b, dialog_b)
            .expect("dialog B");
        registry
            .map_media_exact(&keys[0], revision_a, media_a.clone())
            .expect("media A");

        assert_eq!(
            registry.get_key_by_dialog_exact(&dialog_a),
            Some(keys[0].clone())
        );
        assert_eq!(
            registry.get_key_by_dialog_exact(&dialog_b),
            Some(keys[1].clone())
        );
        assert_eq!(
            registry.get_key_by_media_exact(&media_a),
            Some(keys[0].clone())
        );
        assert_eq!(
            registry.get_key_by_media_exact(&media_b),
            Some(keys[1].clone())
        );
    }

    #[test]
    fn retained_dialog_clear_is_exact_and_preserves_a_replacement() {
        let (fixture, keys) = Admitted::sessions(&["clear-exact"]);
        let registry = &fixture.registry;
        let revision = registry.register_exact(&keys[0]).expect("slot");
        let handle = SessionRegistryHandle {
            key: keys[0].clone(),
            slot_revision: revision,
        };
        let first = DialogId::new();
        let replacement = DialogId::new();

        registry
            .map_dialog_handle(&handle, first)
            .expect("first dialog");
        assert!(registry
            .clear_dialog_handle_retained(&handle, first)
            .expect("exact clear"));
        assert_eq!(registry.get_dialog_exact(&keys[0], revision), None);
        assert!(!registry
            .clear_dialog_handle_retained(&handle, first)
            .expect("idempotent clear"));

        registry
            .map_dialog_handle(&handle, replacement)
            .expect("replacement dialog");
        assert!(!registry
            .clear_dialog_handle_retained(&handle, first)
            .expect("stale clear"));
        assert_eq!(
            registry.get_dialog_exact(&keys[0], revision),
            Some(replacement)
        );
    }

    #[test]
    fn exact_sip_call_id_correlation_clears_with_its_dialog() {
        let (fixture, keys) = Admitted::sessions(&["sip-call-id-clear"]);
        let registry = &fixture.registry;
        let revision = registry.register_exact(&keys[0]).expect("slot");
        let handle = SessionRegistryHandle {
            key: keys[0].clone(),
            slot_revision: revision,
        };
        let dialog_id = DialogId::new();
        registry
            .map_dialog_identity_handle(&handle, dialog_id, "wire-call".into())
            .expect("bind dialog identity");

        assert_eq!(
            registry.get_handle_by_sip_call_id_exact("wire-call"),
            Some(handle.clone())
        );
        assert!(registry
            .clear_dialog_handle_retained(&handle, dialog_id)
            .expect("clear exact dialog identity"));
        assert_eq!(registry.get_handle_by_sip_call_id_exact("wire-call"), None);
    }

    /// The Call-ID index answers like the full scan it replaced (one owner,
    /// or none when ambiguous) across rebinds, clears and slot removal, and
    /// keeps no entry once its owners are gone.
    #[test]
    fn sip_call_id_index_tracks_owners_and_never_leaks() {
        let (fixture, keys) = Admitted::sessions(&["index-a", "index-b", "index-c"]);
        let registry = &fixture.registry;
        let handles: Vec<_> = keys
            .iter()
            .map(|key| SessionRegistryHandle {
                key: key.clone(),
                slot_revision: registry.register_exact(key).expect("slot"),
            })
            .collect();
        let dialogs: Vec<_> = (0..3).map(|_| DialogId::new()).collect();
        for (index, call_id) in ["shared", "shared", "solo"].into_iter().enumerate() {
            registry
                .map_dialog_identity_handle(&handles[index], dialogs[index], call_id.into())
                .expect("bind dialog identity");
        }
        let scan = |call_id: &str| {
            let state = registry.state.lock().unwrap();
            let mut owners = state
                .entries
                .iter()
                .filter(|(_, entry)| entry.sip_call_id.as_deref() == Some(call_id))
                .map(|(key, entry)| SessionRegistryHandle {
                    key: key.clone(),
                    slot_revision: entry.slot_revision,
                });
            let only = owners.next();
            if owners.next().is_some() {
                None
            } else {
                only
            }
        };
        for call_id in ["shared", "solo", "absent"] {
            assert_eq!(
                registry.get_handle_by_sip_call_id_exact(call_id),
                scan(call_id)
            );
        }
        assert_eq!(registry.get_handle_by_sip_call_id_exact("shared"), None);
        assert_eq!(
            registry.get_handle_by_sip_call_id_exact("solo"),
            Some(handles[2].clone())
        );

        // Clearing one shared owner makes the other unambiguous.
        assert!(registry
            .clear_dialog_handle_retained(&handles[0], dialogs[0])
            .expect("clear dialog identity"));
        assert_eq!(
            registry.get_handle_by_sip_call_id_exact("shared"),
            Some(handles[1].clone())
        );
        assert_eq!(scan("shared"), Some(handles[1].clone()));

        // Removing slots drops their index entries.
        for handle in &handles {
            registry
                .remove_if(handle.key(), handle.slot_revision())
                .expect("remove exact slot");
        }
        for call_id in ["shared", "solo"] {
            assert_eq!(registry.get_handle_by_sip_call_id_exact(call_id), None);
        }
        assert!(registry.state.lock().unwrap().by_sip_call_id.is_empty());
    }

    #[test]
    fn outbound_dialog_identity_install_is_insert_only_for_one_exact_slot() {
        let (fixture, keys) = Admitted::sessions(&["dialog-install-only"]);
        let registry = &fixture.registry;
        let revision = registry.register_exact(&keys[0]).expect("slot");
        let handle = SessionRegistryHandle {
            key: keys[0].clone(),
            slot_revision: revision,
        };
        let first = DialogId::new();
        let replacement = DialogId::new();

        registry
            .install_dialog_identity_handle(&handle, first, "first-wire-call".into())
            .expect("install first outbound dialog identity");
        assert_eq!(registry.get_dialog_handle_exact(&handle), Some(first));
        assert_eq!(
            registry.install_dialog_identity_handle(
                &handle,
                replacement,
                "replacement-wire-call".into(),
            ),
            Err(SessionRegistryError::DialogAlreadyMapped)
        );
        assert_eq!(registry.get_dialog_handle_exact(&handle), Some(first));
        assert_eq!(
            registry.get_handle_by_sip_call_id_exact("first-wire-call"),
            Some(handle.clone())
        );
        assert_eq!(
            registry.get_handle_by_sip_call_id_exact("replacement-wire-call"),
            None
        );
        assert_eq!(registry.get_key_by_dialog_exact(&replacement), None);

        assert!(registry
            .clear_dialog_handle_retained(&handle, first)
            .expect("retire first outbound dialog identity"));
        registry
            .install_dialog_identity_handle(&handle, replacement, "replacement-wire-call".into())
            .expect("install redirect replacement after exact retirement");
        assert_eq!(registry.get_dialog_handle_exact(&handle), Some(replacement));
    }

    #[tokio::test]
    async fn retained_call_id_ambiguity_fails_closed_until_old_slot_is_removed() {
        let (mut fixture, keys) = Admitted::sessions(&["wire-old", "wire-current"]);
        let revision_old = fixture.registry.register_exact(&keys[0]).expect("old slot");
        let revision_current = fixture
            .registry
            .register_exact(&keys[1])
            .expect("current slot");
        let old_handle = SessionRegistryHandle {
            key: keys[0].clone(),
            slot_revision: revision_old,
        };
        let current_handle = SessionRegistryHandle {
            key: keys[1].clone(),
            slot_revision: revision_current,
        };
        fixture
            .registry
            .map_dialog_identity_handle(&old_handle, DialogId::new(), "shared-wire-call".into())
            .expect("old dialog identity");
        let teardown = fixture
            .authority
            .teardown(&keys[0], std::time::Duration::from_secs(1))
            .expect("quiesce old exact generation");
        fixture
            .registry
            .map_dialog_identity_handle(&current_handle, DialogId::new(), "shared-wire-call".into())
            .expect("current dialog identity");

        assert_eq!(
            fixture
                .registry
                .get_handle_by_sip_call_id_exact("shared-wire-call"),
            None,
            "a retained old owner must make late trace attribution ambiguous"
        );
        assert!(fixture
            .registry
            .remove_if(&keys[0], revision_old)
            .expect("remove old retained slot"));
        assert_eq!(
            fixture
                .registry
                .get_handle_by_sip_call_id_exact("shared-wire-call"),
            Some(current_handle)
        );

        fixture._leases.clear();
        teardown.wait().await.expect("finish old teardown");
    }

    #[tokio::test]
    async fn taking_incoming_info_does_not_remove_canonical_sip_call_id() {
        let (fixture, keys) = Admitted::sessions(&["incoming-call-id"]);
        let registry = &fixture.registry;
        let revision = registry.register_exact(&keys[0]).expect("slot");
        let handle = SessionRegistryHandle {
            key: keys[0].clone(),
            slot_revision: revision,
        };
        let dialog_id = DialogId::new();
        registry
            .commit_inbound_dialog_exact(
                &keys[0],
                revision,
                dialog_id,
                incoming(keys[0].session_id.clone(), dialog_id, "incoming-wire"),
            )
            .expect("commit inbound identity")
            .finalize()
            .expect("finalize inbound identity");

        assert!(registry
            .take_pending_incoming_call(handle.session_id())
            .await
            .is_some());
        assert_eq!(
            registry.get_handle_by_sip_call_id_exact("incoming-wire@example.test"),
            Some(handle)
        );
    }

    #[tokio::test]
    async fn retained_dialog_lookup_survives_quiesce_and_rejects_removed_slot() {
        let (mut fixture, keys) = Admitted::sessions(&["retained-dialog-lookup"]);
        let key = &keys[0];
        let revision = fixture.registry.register_exact(key).expect("slot");
        let handle = SessionRegistryHandle {
            key: key.clone(),
            slot_revision: revision,
        };
        let dialog_id = DialogId::new();
        fixture
            .registry
            .map_dialog_handle(&handle, dialog_id)
            .expect("map retained dialog");

        let teardown = fixture
            .authority
            .teardown(key, std::time::Duration::from_secs(1))
            .expect("quiesce exact generation");
        assert_eq!(
            fixture.registry.get_dialog_exact(key, revision),
            None,
            "active-only lookup must close when quiesce starts"
        );
        assert_eq!(
            fixture.registry.get_dialog_retained_exact(&handle),
            Some(dialog_id),
            "retained cleanup must still resolve its exact dialog"
        );

        assert!(fixture
            .registry
            .remove_if(key, revision)
            .expect("remove exact retained slot"));
        assert_eq!(fixture.registry.get_dialog_retained_exact(&handle), None);

        fixture._leases.clear();
        teardown.wait().await.expect("finish exact teardown");
    }

    #[test]
    fn retained_dialog_lookup_rejects_raw_id_replacement() {
        let raw_id = SessionId::from("retained-dialog-reused-id");
        let old_authority = SessionLeaseAuthority::new();
        let old_lease = old_authority.admit(raw_id.clone()).expect("old admission");
        let old_key = old_lease.key().clone();
        let old_registry = SessionRegistry::with_authority(Arc::clone(&old_authority));
        let old_revision = old_registry.register_exact(&old_key).expect("old slot");
        let old_handle = SessionRegistryHandle {
            key: old_key.clone(),
            slot_revision: old_revision,
        };
        let old_dialog = DialogId::new();
        old_registry
            .map_dialog_handle(&old_handle, old_dialog)
            .expect("old dialog mapping");
        assert!(old_registry
            .remove_if(&old_key, old_revision)
            .expect("remove old exact slot"));

        // Model a process authority restart while retaining the registry
        // storage. The raw ID repeats, but the generation key and slot
        // revision identify only the replacement lifetime.
        let new_authority = SessionLeaseAuthority::new();
        let new_lease = new_authority.admit(raw_id).expect("new admission");
        let new_key = new_lease.key().clone();
        let new_registry = SessionRegistry {
            authority: Arc::clone(&new_authority),
            state: Arc::clone(&old_registry.state),
            media_by_handle: Arc::clone(&old_registry.media_by_handle),
            dialog_mapped_total: Arc::clone(&old_registry.dialog_mapped_total),
            media_mapped_total: Arc::clone(&old_registry.media_mapped_total),
            removed_total: Arc::clone(&old_registry.removed_total),
            remove_missing_total: Arc::clone(&old_registry.remove_missing_total),
            after_exact_mutation: Arc::clone(&old_registry.after_exact_mutation),
        };
        let new_revision = new_registry.register_exact(&new_key).expect("new slot");
        let new_handle = SessionRegistryHandle {
            key: new_key,
            slot_revision: new_revision,
        };
        let new_dialog = DialogId::new();
        new_registry
            .map_dialog_handle(&new_handle, new_dialog)
            .expect("new dialog mapping");

        assert_eq!(new_registry.get_dialog_retained_exact(&old_handle), None);
        assert_eq!(
            new_registry.get_dialog_retained_exact(&new_handle),
            Some(new_dialog)
        );
    }

    #[tokio::test]
    async fn removing_a_leaves_b_intact() {
        let (fixture, keys) = Admitted::sessions(&["remove-a", "remove-b"]);
        let registry = &fixture.registry;
        let revision_a = registry.register_exact(&keys[0]).expect("slot A");
        let revision_b = registry.register_exact(&keys[1]).expect("slot B");
        let dialog_a = DialogId::new();
        let dialog_b = DialogId::new();
        registry
            .map_dialog_exact(&keys[0], revision_a, dialog_a)
            .expect("dialog A");
        registry
            .map_dialog_exact(&keys[1], revision_b, dialog_b)
            .expect("dialog B");

        assert!(registry.remove_if(&keys[0], revision_a).expect("remove A"));
        assert_eq!(registry.get_key_by_dialog_exact(&dialog_a), None);
        assert_eq!(
            registry.get_key_by_dialog_exact(&dialog_b),
            Some(keys[1].clone())
        );
        assert_eq!(registry.session_count().await, 1);
    }

    #[tokio::test]
    async fn no_arg_pending_wrappers_fail_closed_with_two_active_entries() {
        let (fixture, keys) = Admitted::sessions(&["pending-a", "pending-b"]);
        let registry = &fixture.registry;
        for (index, key) in keys.iter().enumerate() {
            let revision = registry.register_exact(key).expect("slot");
            registry
                .store_pending_bundle_exact(
                    key,
                    revision,
                    PendingInboundBundle {
                        request: Some(request(&format!("pending-{index}"))),
                        ..PendingInboundBundle::default()
                    },
                )
                .expect("pending bundle");
        }

        assert!(registry.peek_pending_incoming_request().await.is_none());
        assert!(registry.take_pending_incoming_request().await.is_none());
    }

    #[tokio::test]
    async fn no_arg_pending_wrappers_fail_closed_once_authority_quiesces() {
        let (fixture, keys) = Admitted::sessions(&["pending-quiesce"]);
        let registry = &fixture.registry;
        let revision = registry.register_exact(&keys[0]).expect("slot");
        registry
            .store_pending_bundle_exact(
                &keys[0],
                revision,
                PendingInboundBundle {
                    request: Some(request("pending-quiesce")),
                    ..PendingInboundBundle::default()
                },
            )
            .expect("pending bundle");
        let teardown = fixture
            .authority
            .teardown(&keys[0], std::time::Duration::from_secs(1))
            .expect("begin quiesce");

        assert!(!fixture.authority.is_current(&keys[0]));
        assert!(registry.peek_pending_incoming_request().await.is_none());
        assert!(registry.take_pending_incoming_request().await.is_none());
        teardown.wait().await.expect("finish teardown");
    }

    #[tokio::test]
    async fn exact_inbound_commit_receipt_restores_superseded_identity_when_dropped() {
        let (fixture, keys) = Admitted::sessions(&["commit-receipt"]);
        let registry = &fixture.registry;
        let key = &keys[0];
        let revision = registry.register_exact(key).expect("slot");
        let first_dialog = DialogId::new();
        registry
            .commit_inbound_dialog_exact(
                key,
                revision,
                first_dialog,
                incoming(key.session_id.clone(), first_dialog, "first"),
            )
            .expect("first exact commit")
            .finalize()
            .expect("first exact finalize");
        let exact_handle = SessionRegistryHandle {
            key: key.clone(),
            slot_revision: revision,
        };
        assert_eq!(
            registry.get_handle_by_sip_call_id_exact("first@example.test"),
            Some(exact_handle)
        );

        let superseded_dialog = DialogId::new();
        let receipt = registry
            .commit_inbound_dialog_exact(
                key,
                revision,
                superseded_dialog,
                incoming(key.session_id.clone(), superseded_dialog, "superseded"),
            )
            .expect("superseding exact commit");
        drop(receipt);

        assert_eq!(registry.get_dialog_exact(key, revision), Some(first_dialog));
        assert!(registry
            .get_handle_by_sip_call_id_exact("first@example.test")
            .is_some());
        assert_eq!(
            registry.get_handle_by_sip_call_id_exact("superseded@example.test"),
            None,
            "dropping an unfinalized exact receipt restores prior Call-ID correlation"
        );
        assert_eq!(
            registry.get_key_by_dialog_exact(&superseded_dialog),
            None,
            "dropping an unfinalized exact receipt restores the prior dialog index"
        );
    }

    #[tokio::test]
    async fn quiesce_before_exact_inbound_finalize_rolls_back_registry_identity() {
        let (fixture, keys) = Admitted::sessions(&["commit-quiesce"]);
        let registry = &fixture.registry;
        let key = &keys[0];
        let revision = registry.register_exact(key).expect("slot");
        let dialog_id = DialogId::new();
        let info = incoming(key.session_id.clone(), dialog_id, "quiesce");
        let receipt = registry
            .commit_inbound_dialog_exact(key, revision, dialog_id, info)
            .expect("exact inbound commit");
        let teardown = fixture
            .authority
            .teardown(key, std::time::Duration::from_secs(1))
            .expect("quiesce before exact finalize");
        assert!(receipt.finalize().is_err());
        {
            let state = registry.lock_state().expect("registry state");
            assert_eq!(
                state.entries.get(key).and_then(|entry| entry.dialog_id),
                None,
                "registry mutation must be rolled back when exact finalize loses to quiesce"
            );
            assert_eq!(
                state
                    .entries
                    .get(key)
                    .and_then(|entry| entry.sip_call_id.as_deref()),
                None,
                "Call-ID correlation must roll back with the dialog identity"
            );
        }
        teardown.wait().await.expect("finish teardown");
        assert!(registry
            .remove_if(key, revision)
            .expect("exact cleanup remains possible"));
    }

    #[tokio::test]
    async fn registration_rolls_back_when_quiesce_wins_after_the_exact_mutation() {
        let (fixture, keys) = Admitted::sessions(&["register-quiesce"]);
        let registry = &fixture.registry;
        let key = &keys[0];
        let authority = Arc::clone(&fixture.authority);
        let teardown_key = key.clone();
        let teardown_slot = Arc::new(StdMutex::new(None));
        let teardown_slot_for_hook = Arc::clone(&teardown_slot);
        registry.set_after_exact_mutation_hook(Arc::new(move || {
            let waiter = authority
                .teardown(&teardown_key, std::time::Duration::from_secs(1))
                .expect("quiesce after slot insertion");
            *teardown_slot_for_hook.lock().expect("teardown slot") = Some(waiter);
        }));

        assert!(matches!(
            registry.register_exact(key),
            Err(SessionRegistryError::AuthorityOperation(_))
        ));
        assert!(
            !registry
                .lock_state()
                .expect("registry state")
                .entries
                .contains_key(key),
            "a slot inserted after the last authority check must be removed when quiesce wins"
        );
        let teardown = teardown_slot
            .lock()
            .expect("teardown slot")
            .take()
            .expect("teardown waiter");
        teardown.wait().await.expect("finish teardown");
    }

    #[tokio::test]
    async fn dialog_mapping_rolls_back_when_quiesce_wins_after_the_exact_mutation() {
        let (fixture, keys) = Admitted::sessions(&["dialog-quiesce"]);
        let registry = &fixture.registry;
        let key = &keys[0];
        let revision = registry.register_exact(key).expect("slot");
        let dialog_id = DialogId::new();
        let authority = Arc::clone(&fixture.authority);
        let teardown_key = key.clone();
        let teardown_slot = Arc::new(StdMutex::new(None));
        let teardown_slot_for_hook = Arc::clone(&teardown_slot);
        registry.set_after_exact_mutation_hook(Arc::new(move || {
            let waiter = authority
                .teardown(&teardown_key, std::time::Duration::from_secs(1))
                .expect("quiesce after dialog mapping");
            *teardown_slot_for_hook.lock().expect("teardown slot") = Some(waiter);
        }));

        assert!(matches!(
            registry.map_dialog_identity_exact(
                key,
                revision,
                dialog_id,
                Some("rollback-wire-call".into()),
                true,
            ),
            Err(SessionRegistryError::AuthorityOperation(_))
        ));
        {
            let state = registry.lock_state().expect("registry state");
            assert_eq!(
                state.entries.get(key).and_then(|entry| entry.dialog_id),
                None,
                "the slot must restore its prior dialog value"
            );
            assert_eq!(
                state
                    .entries
                    .get(key)
                    .and_then(|entry| entry.sip_call_id.as_deref()),
                None,
                "the slot must restore its prior Call-ID value"
            );
            assert!(
                !state.by_dialog.contains_key(&dialog_id),
                "the exact dialog index publication must also be removed"
            );
        }
        let teardown = teardown_slot
            .lock()
            .expect("teardown slot")
            .take()
            .expect("teardown waiter");
        teardown.wait().await.expect("finish teardown");
        assert!(registry
            .remove_if(key, revision)
            .expect("exact cleanup remains possible"));
    }

    #[tokio::test]
    async fn secondary_collisions_reject_and_same_slot_can_reassign() {
        let (fixture, keys) = Admitted::sessions(&["collision-a", "collision-b"]);
        let registry = &fixture.registry;
        let revision_a = registry.register_exact(&keys[0]).expect("slot A");
        let revision_b = registry.register_exact(&keys[1]).expect("slot B");
        let first = DialogId::new();
        let replacement = DialogId::new();
        let first_media = MediaSessionId::new_v4();
        let replacement_media = MediaSessionId::new_v4();
        assert_eq!(
            registry.map_dialog_exact(&keys[0], revision_b, DialogId::new()),
            Err(SessionRegistryError::RevisionMismatch)
        );
        assert!(!registry
            .remove_if(&keys[0], revision_b)
            .expect("wrong-revision removal is harmless"));
        registry
            .map_dialog_exact(&keys[0], revision_a, first)
            .expect("first mapping");
        assert_eq!(
            registry.map_dialog_exact(&keys[1], revision_b, first),
            Err(SessionRegistryError::DialogCollision)
        );
        registry
            .map_dialog_exact(&keys[0], revision_a, replacement)
            .expect("same-slot replacement");
        assert_eq!(registry.get_key_by_dialog_exact(&first), None);
        assert_eq!(
            registry.get_key_by_dialog_exact(&replacement),
            Some(keys[0].clone())
        );
        registry
            .map_media_exact(&keys[0], revision_a, first_media.clone())
            .expect("first media mapping");
        assert_eq!(
            registry.map_media_exact(&keys[1], revision_b, first_media.clone()),
            Err(SessionRegistryError::MediaCollision)
        );
        registry
            .map_media_exact(&keys[0], revision_a, replacement_media.clone())
            .expect("same-slot media replacement");
        assert_eq!(registry.get_key_by_media_exact(&first_media), None);
        assert_eq!(
            registry.get_key_by_media_exact(&replacement_media),
            Some(keys[0].clone())
        );
    }

    /// The media index fence and authority liveness agree with
    /// `get_media_handle_exact` and only ever close.
    #[tokio::test]
    async fn media_index_fences_close_on_withdrawal_replacement_removal_clear_and_retirement() {
        let (fixture, keys) = Admitted::sessions(&["media-fence", "media-fence-removed"]);
        let registry = &fixture.registry;
        let revision = registry.register_exact(&keys[0]).expect("slot");
        let handle = SessionRegistryHandle {
            key: keys[0].clone(),
            slot_revision: revision,
        };
        assert!(
            registry.media_index_fence_exact(&handle).is_none(),
            "nothing published"
        );
        let first = MediaSessionId::new_v4();
        registry
            .install_media_handle(&handle, first.clone())
            .expect("install");
        let (media, fence, liveness) = registry
            .media_index_fence_exact(&handle)
            .expect("published");
        assert_eq!(media, first);
        assert!(fence.is_live() && liveness.is_current());
        assert!(registry
            .clear_media_handle_retained(&handle, &first)
            .expect("clear"));
        assert!(!fence.is_live(), "withdrawal closes the fence");
        assert_eq!(registry.get_media_handle_exact(&handle), None);
        assert!(registry.media_index_fence_exact(&handle).is_none());
        let replacement = MediaSessionId::new_v4();
        registry
            .install_media_handle(&handle, replacement.clone())
            .expect("reinstall");
        assert!(
            !fence.is_live(),
            "a later association never reopens an old fence"
        );
        let (media, fence, liveness) = registry
            .media_index_fence_exact(&handle)
            .expect("replacement");
        assert_eq!(media, replacement);
        assert!(fence.is_live());
        assert_eq!(registry.get_media_handle_exact(&handle), Some(replacement));

        // Removing the slot closes its fence.
        let other_revision = registry.register_exact(&keys[1]).expect("slot");
        let other = SessionRegistryHandle {
            key: keys[1].clone(),
            slot_revision: other_revision,
        };
        registry
            .install_media_handle(&other, MediaSessionId::new_v4())
            .expect("install");
        let (_, other_fence, _) = registry.media_index_fence_exact(&other).expect("published");
        assert!(registry.remove_handle(&other).expect("remove"));
        assert!(!other_fence.is_live(), "removal closes the fence");

        registry.clear().await;
        assert!(!fence.is_live(), "clear closes every fence");
        assert!(liveness.is_current(), "the lifetime itself is still active");
        fixture.authority.retire(&keys[0]).expect("retire");
        assert!(
            !liveness.is_current(),
            "leaving Active closes the authority fence"
        );
    }

    #[test]
    fn media_resource_install_is_insert_only_and_exactly_clearable() {
        let (fixture, keys) = Admitted::sessions(&["media-install-only"]);
        let registry = &fixture.registry;
        let revision = registry.register_exact(&keys[0]).expect("slot");
        let handle = SessionRegistryHandle {
            key: keys[0].clone(),
            slot_revision: revision,
        };
        let first = MediaSessionId::new_v4();
        let replacement = MediaSessionId::new_v4();

        registry
            .install_media_handle(&handle, first.clone())
            .expect("install first exact media identity");
        assert_eq!(
            registry.get_media_handle_exact(&handle),
            Some(first.clone())
        );
        assert_eq!(
            registry.install_media_handle(&handle, replacement.clone()),
            Err(SessionRegistryError::MediaAlreadyMapped)
        );
        assert_eq!(
            registry.get_media_handle_exact(&handle),
            Some(first.clone())
        );
        assert_eq!(registry.get_key_by_media_exact(&replacement), None);

        assert!(registry
            .clear_media_handle_retained(&handle, &first)
            .expect("clear first exact media identity"));
        registry
            .install_media_handle(&handle, replacement.clone())
            .expect("install replacement after exact retirement");
        assert_eq!(registry.get_media_handle_exact(&handle), Some(replacement));
    }

    #[tokio::test]
    async fn late_old_generation_write_and_remove_cannot_touch_reused_id() {
        let raw_id = SessionId::from("reused-id");
        let old_authority = SessionLeaseAuthority::new();
        let old_lease = old_authority.admit(raw_id.clone()).expect("old admission");
        let old_key = old_lease.key().clone();
        let old_registry = SessionRegistry::with_authority(Arc::clone(&old_authority));
        let old_revision = old_registry.register_exact(&old_key).expect("old slot");
        assert!(old_registry
            .remove_if(&old_key, old_revision)
            .expect("old cleanup"));

        // Model an authority restart/re-admission while retaining the mapping
        // store. The new epoch makes the key distinct even if the raw ID is the
        // same.
        let new_authority = SessionLeaseAuthority::new();
        let new_lease = new_authority.admit(raw_id).expect("new admission");
        let new_key = new_lease.key().clone();
        let new_registry = SessionRegistry {
            authority: Arc::clone(&new_authority),
            state: Arc::clone(&old_registry.state),
            media_by_handle: Arc::clone(&old_registry.media_by_handle),
            dialog_mapped_total: Arc::clone(&old_registry.dialog_mapped_total),
            media_mapped_total: Arc::clone(&old_registry.media_mapped_total),
            removed_total: Arc::clone(&old_registry.removed_total),
            remove_missing_total: Arc::clone(&old_registry.remove_missing_total),
            after_exact_mutation: Arc::clone(&old_registry.after_exact_mutation),
        };
        let new_revision = new_registry.register_exact(&new_key).expect("new slot");
        let new_dialog = DialogId::new();
        new_registry
            .map_dialog_exact(&new_key, new_revision, new_dialog)
            .expect("new mapping");

        assert_eq!(
            new_registry.map_dialog_exact(&old_key, old_revision, DialogId::new()),
            Err(SessionRegistryError::StaleSession)
        );
        assert!(!new_registry
            .remove_if(&old_key, old_revision)
            .expect("stale cleanup is harmless"));
        assert_eq!(
            new_registry.get_key_by_dialog_exact(&new_dialog),
            Some(new_key)
        );
    }

    #[tokio::test]
    async fn pending_request_transport_principal_are_one_exact_bundle() {
        let (fixture, keys) = Admitted::sessions(&["bundle"]);
        let registry = &fixture.registry;
        let key = &keys[0];
        let revision = registry.register_exact(key).expect("slot");
        let dialog_id = DialogId::new();
        let info = incoming(key.session_id.clone(), dialog_id, "bundle");
        let parsed = request("bundle");
        let transport = Arc::new(SipTransportSecurityContext::secure("TLS"));
        let principal = principal("bundle");
        registry
            .store_pending_bundle_exact(
                key,
                revision,
                PendingInboundBundle {
                    info: Some(info.clone()),
                    request: Some(Arc::clone(&parsed)),
                    transport: Some(Arc::clone(&transport)),
                    principal: Some(principal.clone()),
                },
            )
            .expect("bundle commit");

        let observed = registry
            .pending_bundle_exact(key, revision)
            .expect("bundle snapshot");
        assert_eq!(observed.info.expect("info").call_id, info.call_id);
        assert!(Arc::ptr_eq(&observed.request.expect("request"), &parsed));
        assert_eq!(
            observed.transport.expect("transport").transport,
            transport.transport
        );
        let observed_principal = observed.principal.expect("principal");
        assert_eq!(observed_principal.subject, principal.subject);
        assert_eq!(observed_principal.tenant, principal.tenant);
        assert_eq!(observed_principal.issuer, principal.issuer);
    }

    #[test]
    fn poisoned_registry_fails_closed() {
        let (fixture, keys) = Admitted::sessions(&["poison"]);
        let revision = fixture.registry.register_exact(&keys[0]).expect("slot");
        let handle = SessionRegistryHandle {
            key: keys[0].clone(),
            slot_revision: revision,
        };
        fixture
            .registry
            .install_media_handle(&handle, MediaSessionId::new_v4())
            .expect("publish media before poison");
        assert!(fixture.registry.get_media_handle_exact(&handle).is_some());
        let state = Arc::clone(&fixture.registry.state);
        let _ = std::thread::spawn(move || {
            let _guard = state.lock().expect("initial lock");
            panic!("poison registry for deterministic test");
        })
        .join();

        assert_eq!(
            fixture.registry.register_exact(&keys[0]),
            Err(SessionRegistryError::Poisoned)
        );
        assert!(fixture
            .registry
            .get_key_by_dialog_exact(&DialogId::new())
            .is_none());
        assert!(fixture
            .registry
            .get_handle_by_sip_call_id_exact("poisoned-wire-call")
            .is_none());
        assert!(fixture.registry.get_media_handle_exact(&handle).is_none());
    }

    /// A media publication that loses to an authority quiesce after its
    /// commit is rolled back out of the read index as well as the
    /// canonical maps.
    #[tokio::test]
    async fn media_publication_rolls_back_when_quiesce_wins_after_commit() {
        let (fixture, keys) = Admitted::sessions(&["media-publish-quiesce"]);
        let registry = &fixture.registry;
        let key = &keys[0];
        let revision = registry.register_exact(key).expect("slot");
        let handle = SessionRegistryHandle {
            key: key.clone(),
            slot_revision: revision,
        };
        let media_id = MediaSessionId::new_v4();
        let authority = Arc::clone(&fixture.authority);
        let teardown_key = key.clone();
        let teardown_slot = Arc::new(StdMutex::new(None));
        let hook_slot = Arc::clone(&teardown_slot);
        registry.set_after_exact_mutation_hook(Arc::new(move || {
            let waiter = authority
                .teardown(&teardown_key, std::time::Duration::from_secs(1))
                .expect("quiesce after media publication");
            *hook_slot.lock().expect("teardown slot") = Some(waiter);
        }));
        assert!(matches!(
            registry.install_media_handle(&handle, media_id.clone()),
            Err(SessionRegistryError::AuthorityOperation(_))
        ));
        assert!(registry.get_media_handle_exact(&handle).is_none());
        assert!(registry.get_media_retained_exact(&handle).is_none());
        assert!(registry.get_key_by_media_exact(&media_id).is_none());
        assert!(
            registry.media_by_handle.is_empty(),
            "a rolled-back publication must not stay in the read index"
        );
        let waiter = teardown_slot
            .lock()
            .expect("teardown slot")
            .take()
            .expect("waiter");
        waiter.wait().await.expect("finish quiesce");
    }

    /// The read index agrees with the canonical forward/reverse check it
    /// replaced through install, clear, reinstall and slot removal.
    #[test]
    fn media_read_index_matches_canonical_association() {
        let (fixture, keys) = Admitted::sessions(&["media-index"]);
        let registry = &fixture.registry;
        let revision = registry.register_exact(&keys[0]).expect("slot");
        let handle = SessionRegistryHandle {
            key: keys[0].clone(),
            slot_revision: revision,
        };
        let canonical = |handle: &SessionRegistryHandle| {
            let state = registry.state.lock().unwrap();
            let entry =
                SessionRegistry::validate_entry(&state, handle.key(), handle.slot_revision())
                    .ok()?;
            let media_id = entry.media_id.clone()?;
            state
                .by_media
                .get(&media_id)
                .is_some_and(|owner| {
                    SessionRegistry::owner_matches(owner, handle.key(), handle.slot_revision())
                })
                .then_some(media_id)
        };
        assert_eq!(registry.get_media_handle_exact(&handle), None);
        let first = MediaSessionId::new_v4();
        let second = MediaSessionId::new_v4();
        registry
            .install_media_handle(&handle, first.clone())
            .expect("install media");
        assert_eq!(
            registry.get_media_handle_exact(&handle),
            Some(first.clone())
        );
        assert_eq!(registry.get_media_handle_exact(&handle), canonical(&handle));
        // Installation is insert-only: clear the exact association first.
        assert!(registry
            .clear_media_handle_retained(&handle, &first)
            .expect("clear media"));
        assert_eq!(registry.get_media_handle_exact(&handle), None);
        assert_eq!(canonical(&handle), None);
        registry
            .install_media_handle(&handle, second.clone())
            .expect("install replacement media");
        assert_eq!(
            registry.get_media_handle_exact(&handle),
            Some(second.clone())
        );
        assert_eq!(registry.get_media_handle_exact(&handle), canonical(&handle));
        let stale = SessionRegistryHandle {
            key: keys[0].clone(),
            slot_revision: RegistrySlotRevision(revision.0 + 1),
        };
        assert_eq!(registry.get_media_handle_exact(&stale), None);
        registry
            .remove_if(handle.key(), handle.slot_revision())
            .expect("remove slot");
        assert_eq!(registry.get_media_handle_exact(&handle), None);
        assert!(registry.media_by_handle.is_empty());
    }
}
