use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Instant;

use arc_swap::ArcSwap;
use rvoip_sip_core::Message;

use crate::pack::CompiledPack;
use crate::{
    AuthorizationContext, Clock, Decision, IngressContext, Mode, PackError, PolicyPack, RouteFacts,
    TransactionContext,
};

/// Maximum distinct compiled revisions retained by one engine.
///
/// The bound includes the active pack, one rollback pack, and packs held by
/// request snapshots. Multiple modes or handles for one revision share a pack.
/// A newly compiled candidate counts after publication. A reload past the
/// bound returns [`ReloadError::RevisionCapacity`]; see
/// [`PolicyEngine::reload`] for when that happens and how to retry.
pub const MAX_LIVE_REVISIONS: usize = 4;

struct Publication {
    mode: Mode,
    pack: Option<Arc<CompiledPack>>,
}

struct Revisions {
    highest: Option<u64>,
    previous: Option<Arc<CompiledPack>>,
    live: Vec<Weak<CompiledPack>>,
}

impl Revisions {
    fn make_room(&mut self) -> Result<(), ReloadError> {
        self.live.retain(|weak| weak.strong_count() != 0);
        if self.live.len() < MAX_LIVE_REVISIONS {
            return Ok(());
        }

        // A history-only pack is unreachable to new requests. If this is its
        // sole strong reference, replacing history frees a slot. The active
        // pack can be acquired at any time and is never counted as evictable.
        if self
            .previous
            .as_ref()
            .is_some_and(|pack| Arc::strong_count(pack) == 1)
        {
            self.previous = None;
            self.live.retain(|weak| weak.strong_count() != 0);
            return Ok(());
        }

        Err(ReloadError::RevisionCapacity {
            limit: MAX_LIVE_REVISIONS,
        })
    }
}

/// A pinned policy revision and mode for all evaluations of one request.
///
/// Pin once at ingress and keep the handle through transaction and route
/// authorization. Dropping the handle releases the request's pack reference.
#[derive(Clone)]
#[must_use]
pub struct PolicySnapshot {
    pub(crate) mode: Mode,
    pub(crate) pack: Option<Arc<CompiledPack>>,
    pub(crate) clock: Arc<dyn Clock>,
}

impl PolicySnapshot {
    /// Mode captured when the request acquired this snapshot.
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Pack revision captured for this request, if a pack was installed.
    pub fn revision(&self) -> Option<u64> {
        self.pack.as_ref().map(|pack| pack.revision)
    }
}

impl fmt::Debug for PolicySnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PolicySnapshot")
            .field("mode", &self.mode())
            .field("revision", &self.revision())
            .finish_non_exhaustive()
    }
}

/// Evaluates SIP messages and application facts using atomically published policy.
pub struct PolicyEngine {
    active: ArcSwap<Publication>,
    revisions: Mutex<Revisions>,
    clock: Arc<dyn Clock>,
}

impl fmt::Debug for PolicyEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let active = self.active.load();
        f.debug_struct("PolicyEngine")
            .field("mode", &active.mode)
            .field("revision", &active.pack.as_ref().map(|pack| pack.revision))
            .finish_non_exhaustive()
    }
}

impl Default for PolicyEngine {
    fn default() -> Self {
        Self::with_clock(Instant::now)
    }
}

impl PolicyEngine {
    fn new(clock: impl Clock + 'static, pack: Option<CompiledPack>) -> Self {
        let pack = pack.map(Arc::new);
        let mode = if pack.is_some() {
            Mode::Enforce
        } else {
            Mode::Disabled
        };
        let highest = pack.as_ref().map(|pack| pack.revision);
        let live = pack.iter().map(Arc::downgrade).collect();
        Self {
            active: ArcSwap::from_pointee(Publication { mode, pack }),
            revisions: Mutex::new(Revisions {
                highest,
                previous: None,
                live,
            }),
            clock: Arc::new(clock),
        }
    }

    /// Create a disabled engine using a caller-provided monotonic clock.
    pub fn with_clock(clock: impl Clock + 'static) -> Self {
        Self::new(clock, None)
    }

    /// Compile an initial enforcing pack using the system monotonic clock.
    pub fn compile(pack: PolicyPack) -> Result<Self, PackError> {
        Self::compile_with_clock(pack, Instant::now)
    }

    /// Compile an initial enforcing pack using a caller-provided clock.
    pub fn compile_with_clock(
        pack: PolicyPack,
        clock: impl Clock + 'static,
    ) -> Result<Self, PackError> {
        Ok(Self::new(clock, Some(pack.compile()?)))
    }

    /// Pin the current pack and mode for one request without taking the writer lock.
    pub fn begin_request(&self) -> PolicySnapshot {
        let active = self.active.load();
        PolicySnapshot {
            mode: active.mode,
            pack: active.pack.clone(),
            clock: Arc::clone(&self.clock),
        }
    }

    /// Compile and publish a new pack with the supplied mode.
    ///
    /// A successful reload advances the highest installed revision and keeps
    /// the replaced pack for rollback. Invalid, stale or capacity-limited input
    /// leaves the publication, revision high-water and rollback pack in place.
    ///
    /// # Revision capacity
    ///
    /// An engine retains at most [`MAX_LIVE_REVISIONS`] distinct compiled
    /// revisions: the active pack, the rollback pack, and every older pack
    /// still pinned by a [`PolicySnapshot`]. Callers that keep snapshots for
    /// the life of a transaction hold old revisions for that long. For
    /// example, `rvoip-sip-proxy` keeps a request's snapshot with its response
    /// context for up to 64 seconds. Reloading more than about twice inside
    /// that window, while traffic pinned each intermediate revision, fills
    /// the bound.
    ///
    /// At the bound, the reload first drops a rollback pack that no snapshot
    /// holds. If every retained revision is still pinned it returns
    /// [`ReloadError::RevisionCapacity`] and changes nothing: the active pack
    /// keeps serving and the candidate is not installed. Retry the same
    /// reload after in-flight requests finish (on the proxy, after the
    /// retention window); the error is transient and never needs a restart.
    /// Batch rapid configuration changes into one revision where possible.
    pub fn reload(&self, pack: PolicyPack, mode: Mode) -> Result<(), ReloadError> {
        let pack = pack.compile().map_err(ReloadError::InvalidPack)?;
        let mut revisions = self.lock_revisions();
        if let Some(highest) = revisions.highest {
            if pack.revision <= highest {
                return Err(ReloadError::NonIncreasingRevision {
                    proposed: pack.revision,
                    highest,
                });
            }
        }
        revisions.make_room()?;

        let pack = Arc::new(pack);
        revisions.highest = Some(pack.revision);
        revisions.live.push(Arc::downgrade(&pack));
        let previous = self.active.swap(Arc::new(Publication {
            mode,
            pack: Some(pack),
        }));
        revisions.previous.clone_from(&previous.pack);
        Ok(())
    }

    /// Publish a mode for subsequent requests while keeping the installed pack.
    ///
    /// Setting the current mode again is idempotent. Observe and Enforce
    /// require an installed pack. Existing request handles keep their mode.
    pub fn set_mode(&self, mode: Mode) -> Result<(), ReloadError> {
        let _revisions = self.lock_revisions();
        let active = self.active.load();
        if active.mode == mode {
            return Ok(());
        }
        if active.pack.is_none() && mode != Mode::Disabled {
            return Err(ReloadError::MissingPack);
        }
        self.active.store(Arc::new(Publication {
            mode,
            pack: active.pack.clone(),
        }));
        Ok(())
    }

    /// Restore the previous installed revision while preserving the current mode.
    ///
    /// The replaced revision becomes the next rollback target. The revision
    /// high-water used for new reloads remains in effect.
    pub fn rollback(&self) -> Result<(), ReloadError> {
        let mut revisions = self.lock_revisions();
        let Some(previous) = revisions.previous.take() else {
            return Err(ReloadError::NoRollback);
        };
        let mode = self.active.load().mode;
        let replaced = self.active.swap(Arc::new(Publication {
            mode,
            pack: Some(previous),
        }));
        revisions.previous.clone_from(&replaced.pack);
        Ok(())
    }

    /// Report how many distinct compiled revisions remain live.
    ///
    /// This diagnostic takes the writer lock. Request handles can be dropped
    /// concurrently, so the result may decrease immediately after it returns.
    pub fn live_revisions(&self) -> usize {
        self.lock_revisions()
            .live
            .iter()
            .filter(|weak| weak.strong_count() != 0)
            .count()
    }

    /// Screen one message with the current policy. Pin explicitly for multiple stages.
    pub fn screen_message(&self, message: &Message, ingress: &IngressContext<'_>) -> Decision {
        self.begin_request().screen_message(message, ingress)
    }

    /// Evaluate one transaction with the current policy.
    pub fn admit_transaction(&self, context: &TransactionContext<'_>) -> Decision {
        self.begin_request().admit_transaction(context)
    }

    /// Evaluate one route authorization with the current policy.
    pub fn authorize(
        &self,
        verified: &AuthorizationContext<'_>,
        facts: &RouteFacts<'_>,
    ) -> Decision {
        self.begin_request().authorize(verified, facts)
    }

    fn lock_revisions(&self) -> MutexGuard<'_, Revisions> {
        // Compilation and caller clock code happen outside the lock.
        self.revisions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// A control-plane update that could not be applied.
#[derive(Debug)]
#[non_exhaustive]
pub enum ReloadError {
    /// Candidate validation failed.
    InvalidPack(PackError),
    /// The candidate's revision must exceed all previously installed revisions.
    NonIncreasingRevision {
        /// Revision proposed by the caller.
        proposed: u64,
        /// Highest successfully installed revision.
        highest: u64,
    },
    /// The engine already retains [`MAX_LIVE_REVISIONS`] compiled revisions
    /// and every one is still in use by the active pack, the rollback pack or
    /// an in-flight request snapshot.
    ///
    /// Nothing changed. Retry once older requests release their snapshots;
    /// see [`PolicyEngine::reload`].
    RevisionCapacity {
        /// Per-engine live revision bound.
        limit: usize,
    },
    /// The engine has no previous installed pack to restore.
    NoRollback,
    /// The requested mode requires an installed pack.
    MissingPack,
}

impl fmt::Display for ReloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPack(error) => write!(f, "invalid policy pack ({error})"),
            Self::NonIncreasingRevision { proposed, highest } => {
                write!(
                    f,
                    "policy revision {proposed} must exceed installed high-water {highest}"
                )
            }
            Self::RevisionCapacity { limit } => {
                write!(f, "policy reload deferred at {limit} live revisions")
            }
            Self::NoRollback => f.write_str("no previous policy revision is retained"),
            Self::MissingPack => f.write_str("the requested mode requires a policy pack"),
        }
    }
}

impl std::error::Error for ReloadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidPack(error) => Some(error),
            _ => None,
        }
    }
}
