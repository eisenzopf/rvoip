//! Subscription manager for handling SIP event subscriptions
//!
//! This module provides the SubscriptionManager that handles subscription
//! lifecycle, expiry ownership, and NOTIFY processing according to RFC 6665.

use dashmap::DashMap;
use rvoip_sip_core::types::retry_after::RetryAfter;
use rvoip_sip_core::{
    builder::SimpleResponseBuilder, HeaderName, Request, Response, StatusCode, TypedHeader,
};
use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock, Weak};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch, Mutex};
use tokio::task::AbortHandle;
use tracing::{debug, warn};

use super::event_package::EventPackage;
use super::policy::{
    SubscribeAuthorizer, SubscribeDecision, SubscriptionPolicy,
    SUBSCRIPTION_CAPACITY_RETRY_AFTER_SECS,
};
use crate::dialog::dialog_impl::route_set_from_request;
use crate::dialog::{
    Dialog, DialogId, DialogState, SubscriptionState, SubscriptionTerminationReason,
};
use crate::errors::{DialogError, DialogResult};
use crate::events::DialogEvent;
use crate::manager::dialog_operations::remote_target_from_request;

/// Build the shared `dialog_lookup` key for a subscription, including the
/// RFC 6665 §4.5.2 `Event: pkg;id=<sid>` disambiguator. A 4th segment
/// distinguishes subscription keys from the 3-tuple keys used by regular
/// INVITE-driven dialogs, so the two key namespaces never collide.
fn subscription_lookup_key(
    call_id: &str,
    tag_a: &str,
    tag_b: &str,
    event_id: Option<&str>,
) -> String {
    format!("{}:{}:{}:{}", call_id, tag_a, tag_b, event_id.unwrap_or(""))
}

const EXPIRY_TASK_COMPLETION_TIMEOUT: Duration = Duration::from_secs(1);

struct SubscriptionExpiryTask {
    generation: u64,
    claimed: AtomicBool,
    abort: AbortHandle,
    completion: watch::Receiver<bool>,
}

struct SubscriptionExpiryAdmission {
    accepting: bool,
}

struct SubscriptionExpiryRegistry {
    tasks: DashMap<DialogId, Arc<SubscriptionExpiryTask>>,
    operation_gate: Mutex<()>,
    admission: StdMutex<SubscriptionExpiryAdmission>,
    next_generation: AtomicU64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SubscriptionExpiryError {
    RegistryClosed,
    GenerationExhausted,
    CompletionTimeout { incomplete: usize },
    StartBarrierClosed,
}

impl fmt::Display for SubscriptionExpiryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RegistryClosed => formatter.write_str("subscription expiry registry is closed"),
            Self::GenerationExhausted => {
                formatter.write_str("subscription expiry generation space is exhausted")
            }
            Self::CompletionTimeout { incomplete } => write!(
                formatter,
                "{incomplete} subscription expiry task(s) did not complete during drain"
            ),
            Self::StartBarrierClosed => {
                formatter.write_str("subscription expiry task start barrier closed")
            }
        }
    }
}

impl SubscriptionExpiryRegistry {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            tasks: DashMap::new(),
            operation_gate: Mutex::new(()),
            admission: StdMutex::new(SubscriptionExpiryAdmission { accepting: true }),
            next_generation: AtomicU64::new(1),
        })
    }

    fn len(&self) -> usize {
        self.tasks.len()
    }

    fn remove_exact(
        &self,
        dialog_id: &DialogId,
        generation: u64,
    ) -> Option<Arc<SubscriptionExpiryTask>> {
        self.tasks
            .remove_if(dialog_id, |_, current| current.generation == generation)
            .map(|(_, task)| task)
    }

    fn owns_claimed(&self, dialog_id: &DialogId, generation: u64) -> bool {
        self.tasks.get(dialog_id).is_some_and(|current| {
            current.generation == generation && current.claimed.load(Ordering::Acquire)
        })
    }

    async fn claim_exact(&self, dialog_id: &DialogId, generation: u64) -> bool {
        let _operation = self.operation_gate.lock().await;
        self.tasks.get(dialog_id).is_some_and(|current| {
            current.generation == generation
                && current
                    .claimed
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
        })
    }

    async fn wait_for_completion_until(
        task: &SubscriptionExpiryTask,
        deadline: tokio::time::Instant,
    ) -> bool {
        let mut completion = task.completion.clone();
        if *completion.borrow() {
            return true;
        }
        tokio::time::timeout_at(deadline, async {
            loop {
                if *completion.borrow() {
                    return true;
                }
                if completion.changed().await.is_err() {
                    return *completion.borrow();
                }
            }
        })
        .await
        .unwrap_or(false)
    }

    async fn cancel_record(
        &self,
        dialog_id: &DialogId,
        task: &Arc<SubscriptionExpiryTask>,
    ) -> Result<(), SubscriptionExpiryError> {
        // A task which already claimed its exact generation is allowed to
        // finish the one canonical termination. Aborting it could commit the
        // state update but cancel the corresponding event publication.
        if !task.claimed.load(Ordering::Acquire) {
            task.abort.abort();
        }
        let deadline = tokio::time::Instant::now() + EXPIRY_TASK_COMPLETION_TIMEOUT;
        if Self::wait_for_completion_until(task, deadline).await {
            self.remove_exact(dialog_id, task.generation);
            Ok(())
        } else {
            Err(SubscriptionExpiryError::CompletionTimeout { incomplete: 1 })
        }
    }

    async fn schedule(
        self: &Arc<Self>,
        owner: Weak<SubscriptionManagerInner>,
        dialog_id: DialogId,
        duration: Duration,
    ) -> Result<u64, SubscriptionExpiryError> {
        let _operation = self.operation_gate.lock().await;
        if !self
            .admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .accepting
        {
            return Err(SubscriptionExpiryError::RegistryClosed);
        }

        if let Some(current) = self
            .tasks
            .get(&dialog_id)
            .map(|entry| Arc::clone(entry.value()))
        {
            self.cancel_record(&dialog_id, &current).await?;
        }

        let generation = self
            .next_generation
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                current.checked_add(1)
            })
            .map_err(|_| SubscriptionExpiryError::GenerationExhausted)?;

        let (start_tx, start_rx) = oneshot::channel();
        let (completion_tx, completion_rx) = watch::channel(false);
        let completion = SubscriptionExpiryCompletion {
            registry: Arc::downgrade(self),
            dialog_id: dialog_id.clone(),
            generation,
            completion: Some(completion_tx),
        };
        let registry = Arc::downgrade(self);
        let task_dialog_id = dialog_id.clone();
        let handle = tokio::spawn(async move {
            let _completion = completion;
            if start_rx.await.is_err() {
                return;
            }
            tokio::time::sleep(duration).await;

            let Some(registry) = registry.upgrade() else {
                return;
            };
            if !registry.claim_exact(&task_dialog_id, generation).await {
                return;
            }
            let Some(inner) = owner.upgrade() else {
                return;
            };
            let manager = SubscriptionManager { inner };
            if let Err(error) = manager
                .terminate_subscription_owned(
                    &task_dialog_id,
                    Some(SubscriptionTerminationReason::Expired),
                    Some(generation),
                )
                .await
            {
                warn!(
                    dialog_id = %task_dialog_id,
                    generation,
                    error_class = error.diagnostic_class(),
                    "Subscription expiry termination failed"
                );
            }
        });

        let task = Arc::new(SubscriptionExpiryTask {
            generation,
            claimed: AtomicBool::new(false),
            abort: handle.abort_handle(),
            completion: completion_rx,
        });
        self.tasks.insert(dialog_id.clone(), Arc::clone(&task));

        if start_tx.send(()).is_err() {
            task.abort.abort();
            self.remove_exact(&dialog_id, generation);
            return Err(SubscriptionExpiryError::StartBarrierClosed);
        }

        Ok(generation)
    }

    async fn cancel_dialog(&self, dialog_id: &DialogId) -> Result<(), SubscriptionExpiryError> {
        let _operation = self.operation_gate.lock().await;
        if let Some(task) = self
            .tasks
            .get(dialog_id)
            .map(|entry| Arc::clone(entry.value()))
        {
            self.cancel_record(dialog_id, &task).await?;
        }
        Ok(())
    }

    async fn close_all(&self) -> Result<(), SubscriptionExpiryError> {
        let _operation = self.operation_gate.lock().await;
        self.admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .accepting = false;

        let records = self
            .tasks
            .iter()
            .map(|entry| (entry.key().clone(), Arc::clone(entry.value())))
            .collect::<Vec<_>>();
        for (_, task) in &records {
            if !task.claimed.load(Ordering::Acquire) {
                task.abort.abort();
            }
        }

        let deadline = tokio::time::Instant::now() + EXPIRY_TASK_COMPLETION_TIMEOUT;
        let mut incomplete = 0usize;
        for (dialog_id, task) in records {
            if Self::wait_for_completion_until(&task, deadline).await {
                self.remove_exact(&dialog_id, task.generation);
            } else {
                incomplete += 1;
            }
        }
        if incomplete == 0 {
            Ok(())
        } else {
            Err(SubscriptionExpiryError::CompletionTimeout { incomplete })
        }
    }

    fn abort_all_on_drop(&self) {
        self.admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .accepting = false;
        for task in self.tasks.iter() {
            task.abort.abort();
        }
    }
}

struct SubscriptionExpiryCompletion {
    registry: Weak<SubscriptionExpiryRegistry>,
    dialog_id: DialogId,
    generation: u64,
    completion: Option<watch::Sender<bool>>,
}

impl Drop for SubscriptionExpiryCompletion {
    fn drop(&mut self) {
        if let Some(completion) = self.completion.take() {
            let _ = completion.send(true);
        }
        if let Some(registry) = self.registry.upgrade() {
            registry.remove_exact(&self.dialog_id, self.generation);
        }
    }
}

/// One subscription this manager created from an inbound SUBSCRIBE (the
/// notifier role). Only these are counted against the policy's caps and
/// removed from the shared stores when they end.
struct OwnedSubscription {
    lookup_key: String,
    source_ip: IpAddr,
}

/// Capacity accounting for owned subscriptions. One lock covers the check
/// and the reservation so concurrent SUBSCRIBEs cannot overshoot a cap.
#[derive(Default)]
struct OwnedSubscriptions {
    entries: HashMap<DialogId, OwnedSubscription>,
    per_source: HashMap<IpAddr, usize>,
}

enum ReserveError {
    TotalCap,
    SourceCap,
}

impl OwnedSubscriptions {
    fn try_reserve(
        &mut self,
        dialog_id: DialogId,
        entry: OwnedSubscription,
        policy: &SubscriptionPolicy,
    ) -> Result<(), ReserveError> {
        if self.entries.len() >= policy.max_subscriptions {
            return Err(ReserveError::TotalCap);
        }
        let from_source = self.per_source.get(&entry.source_ip).copied().unwrap_or(0);
        if from_source >= policy.max_subscriptions_per_source {
            return Err(ReserveError::SourceCap);
        }
        *self.per_source.entry(entry.source_ip).or_insert(0) += 1;
        self.entries.insert(dialog_id, entry);
        Ok(())
    }

    fn release(&mut self, dialog_id: &DialogId) -> Option<OwnedSubscription> {
        let entry = self.entries.remove(dialog_id)?;
        if let Some(count) = self.per_source.get_mut(&entry.source_ip) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.per_source.remove(&entry.source_ip);
            }
        }
        Some(entry)
    }
}

struct SubscriptionManagerInner {
    dialogs: Arc<DashMap<DialogId, Dialog>>,
    dialog_lookup: Arc<DashMap<String, DialogId>>,
    expiry_tasks: Arc<SubscriptionExpiryRegistry>,
    event_packages: Arc<DashMap<String, Box<dyn EventPackage>>>,
    event_tx: mpsc::Sender<DialogEvent>,
    policy: StdRwLock<SubscriptionPolicy>,
    authorizer: StdRwLock<Option<Arc<dyn SubscribeAuthorizer>>>,
    owned: StdMutex<OwnedSubscriptions>,
}

impl Drop for SubscriptionManagerInner {
    fn drop(&mut self) {
        self.expiry_tasks.abort_all_on_drop();
    }
}

/// Manages SIP event subscriptions
///
/// Inbound SUBSCRIBE requests are admitted according to a
/// [`SubscriptionPolicy`]. The default policy rejects every new subscription
/// with `403 Forbidden`; see [`Self::set_policy`] and
/// [`Self::set_subscribe_authorizer`] to opt in. Subscriptions this manager
/// accepts are removed from the shared dialog stores when they are
/// unsubscribed, expire or are terminated.
pub struct SubscriptionManager {
    inner: Arc<SubscriptionManagerInner>,
}

impl SubscriptionManager {
    /// Create a new subscription manager with shared dialog stores and the
    /// default (reject-all) [`SubscriptionPolicy`].
    pub fn new(
        dialogs: Arc<DashMap<DialogId, Dialog>>,
        dialog_lookup: Arc<DashMap<String, DialogId>>,
        event_tx: mpsc::Sender<DialogEvent>,
    ) -> Self {
        Self::with_policy(
            dialogs,
            dialog_lookup,
            event_tx,
            SubscriptionPolicy::default(),
        )
    }

    /// Create a new subscription manager with shared dialog stores and the
    /// given inbound SUBSCRIBE policy.
    pub fn with_policy(
        dialogs: Arc<DashMap<DialogId, Dialog>>,
        dialog_lookup: Arc<DashMap<String, DialogId>>,
        event_tx: mpsc::Sender<DialogEvent>,
        policy: SubscriptionPolicy,
    ) -> Self {
        let mut manager = Self {
            inner: Arc::new(SubscriptionManagerInner {
                dialogs,
                dialog_lookup,
                expiry_tasks: SubscriptionExpiryRegistry::new(),
                event_packages: Arc::new(DashMap::new()),
                event_tx,
                policy: StdRwLock::new(policy),
                authorizer: StdRwLock::new(None),
                owned: StdMutex::new(OwnedSubscriptions::default()),
            }),
        };

        // Register default event packages
        manager.register_default_packages();

        manager
    }

    /// Replace the inbound SUBSCRIBE policy. It applies to SUBSCRIBE requests
    /// handled from now on; existing subscriptions are kept.
    pub fn set_policy(&self, policy: SubscriptionPolicy) {
        *self
            .inner
            .policy
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = policy;
    }

    /// The current inbound SUBSCRIBE policy.
    pub fn policy(&self) -> SubscriptionPolicy {
        self.inner
            .policy
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Install (or with `None`, remove) the application's decision for new
    /// inbound subscriptions. While installed it decides instead of
    /// [`SubscriptionPolicy::admission`]; the policy's expiry clamp and
    /// capacity limits still apply.
    pub fn set_subscribe_authorizer(&self, authorizer: Option<Arc<dyn SubscribeAuthorizer>>) {
        *self
            .inner
            .authorizer
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = authorizer;
    }

    /// Number of inbound subscriptions this manager currently holds.
    pub fn active_subscription_count(&self) -> usize {
        self.owned_lock().entries.len()
    }

    /// Dialog ids of the inbound subscriptions this manager currently holds.
    pub fn active_subscriptions(&self) -> Vec<DialogId> {
        self.owned_lock().entries.keys().cloned().collect()
    }

    fn owned_lock(&self) -> std::sync::MutexGuard<'_, OwnedSubscriptions> {
        self.inner
            .owned
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn owns(&self, dialog_id: &DialogId) -> bool {
        self.owned_lock().entries.contains_key(dialog_id)
    }

    /// Remove an owned subscription from the accounting and the shared
    /// dialog stores. Subscriptions this manager did not create are left in
    /// place for their owner.
    fn release_owned(&self, dialog_id: &DialogId) {
        let released = self.owned_lock().release(dialog_id);
        if let Some(entry) = released {
            self.inner
                .dialog_lookup
                .remove_if(&entry.lookup_key, |_, mapped| mapped == dialog_id);
            self.inner.dialogs.remove(dialog_id);
        }
    }

    /// Register default event packages
    fn register_default_packages(&mut self) {
        use super::event_package::{
            DialogPackage, MessageSummaryPackage, PresencePackage, ReferPackage,
        };

        self.register_event_package(Box::new(PresencePackage));
        self.register_event_package(Box::new(DialogPackage));
        self.register_event_package(Box::new(MessageSummaryPackage));
        self.register_event_package(Box::new(ReferPackage));
    }

    /// Register an event package
    pub fn register_event_package(&mut self, package: Box<dyn EventPackage>) {
        let name = package.name().to_string();
        self.inner.event_packages.insert(name, package);
    }

    /// Handle incoming SUBSCRIBE request
    ///
    /// A SUBSCRIBE whose To tag, Call-ID, From tag and `Event` id match a
    /// subscription this manager holds refreshes it, or with `Expires: 0`
    /// removes it. Any other SUBSCRIBE asks for a new subscription, which is
    /// admitted by the [`SubscriptionPolicy`] (or the installed
    /// [`SubscribeAuthorizer`]), granted at most
    /// [`SubscriptionPolicy::max_expires_secs`], and refused with `503` when
    /// a capacity limit is full.
    pub async fn handle_subscribe(
        &self,
        request: Request,
        source: SocketAddr,
        _local_addr: SocketAddr,
    ) -> DialogResult<(Response, Option<DialogId>)> {
        // Extract Event header
        let event = request
            .header(&HeaderName::Event)
            .and_then(|h| match h {
                TypedHeader::Event(e) => Some(e),
                _ => None,
            })
            .ok_or_else(|| DialogError::protocol_error("SUBSCRIBE requires Event header"))?;

        let event_package = event.event_type.to_string();

        // Check if event package is supported
        if !self.inner.event_packages.contains_key(&event_package) {
            // Return 489 Bad Event
            // Build 489 Bad Event response
            let supported_events = self.get_supported_events();
            let event_refs: Vec<&str> = supported_events.iter().map(|s| s.as_str()).collect();
            let response = self
                .build_response_from_request(StatusCode::BadEvent, None, &request)
                .allow_events(&event_refs)
                .build();
            return Ok((response, None));
        }

        // Read the package's expiry limits, then release the map guard before
        // any await point.
        let (default_expires, min_expires, package_max_expires) = {
            let package = self
                .inner
                .event_packages
                .get(&event_package)
                .ok_or_else(|| DialogError::protocol_error("Event package not found"))?;
            (
                package.default_expires().as_secs() as u32,
                package.min_expires().as_secs() as u32,
                package.max_expires().as_secs() as u32,
            )
        };

        let policy = self.policy();
        let max_expires = package_max_expires.min(policy.effective_max_expires_secs());

        // Extract Expires header
        let expires = request
            .header(&HeaderName::Expires)
            .and_then(|h| match h {
                TypedHeader::Expires(e) => Some(e.0),
                _ => None,
            })
            .unwrap_or(default_expires);

        // RFC 6665 §4.2.1.2: a SUBSCRIBE inside an existing subscription
        // refreshes it, or with Expires: 0 removes it. It must never create
        // a second copy of the subscription state.
        if let Some(response) = self
            .refresh_owned_subscription(
                &request,
                &event_package,
                event.id.as_deref(),
                expires,
                min_expires,
                max_expires,
            )
            .await?
        {
            return Ok((response, None));
        }

        // RFC 6665 §4.2.1.2: the notifier applies its authorization policy
        // before it keeps any state for a new subscription.
        if let Some(rejection) = self
            .authorize_new_subscription(&request, source, &event_package, &policy)
            .await
        {
            return Ok((rejection, None));
        }

        if expires < min_expires && expires != 0 {
            // Return 423 Interval Too Brief
            let response = self
                .build_response_from_request(StatusCode::IntervalTooBrief, None, &request)
                .min_expires(min_expires)
                .build();
            return Ok((response, None));
        }

        let local_tag = format!("{:08x}", rand::random::<u32>());

        if expires == 0 {
            // RFC 6665 §4.2.1.2: Expires: 0 on a new SUBSCRIBE is a one-time
            // fetch. Nothing outlives the response, so no subscription state
            // is stored.
            let response = self.build_ok_with_local_tag(&request, &local_tag, 0);
            return Ok((response, None));
        }

        let adjusted_expires = expires.min(max_expires);

        // Create subscription dialog
        let dialog_id = DialogId::new();

        // Extract dialog information from request
        let call_id = request
            .call_id()
            .map(|c| c.value().to_string())
            .unwrap_or_else(|| format!("sub-{}", uuid::Uuid::new_v4()));

        let local_uri = request
            .to()
            .map(|t| t.uri.clone())
            .ok_or_else(|| DialogError::protocol_error("Missing To header"))?;

        let remote_uri = request
            .from()
            .map(|f| f.uri.clone())
            .ok_or_else(|| DialogError::protocol_error("Missing From header"))?;

        let remote_tag = request.from().and_then(|f| f.tag().map(|t| t.to_string()));

        // Create the dialog
        let mut dialog = Dialog::new(
            call_id.clone(),
            local_uri,
            remote_uri,
            Some(local_tag.clone()),
            remote_tag,
            false, // Not initiator for incoming SUBSCRIBE
        );
        dialog.id = dialog_id.clone();
        dialog.state = DialogState::Early; // Early until we send 200 OK
        dialog.remote_cseq = request.cseq().map(|c| c.seq).unwrap_or(1);

        // Set subscription-specific fields
        dialog.subscription_state = Some(SubscriptionState::Pending);
        dialog.event_package = Some(event_package.clone());
        dialog.event_id = event.id.clone();

        // RFC 6665 §4.1.2 and RFC 3261 §12.1.1: the subscription is a dialog
        // whose remote target is the SUBSCRIBE's Contact and whose route set
        // is its Record-Route, in message order. NOTIFY requests are built
        // from these, so they reach the subscriber behind NATs and proxies
        // rather than its From URI. Without a Contact the target stays the
        // From URI, as before.
        if let Some(remote_target) = remote_target_from_request(&request) {
            if !dialog.update_remote_target(remote_target) {
                let response = self
                    .build_response_from_request(
                        StatusCode::BadRequest,
                        Some("Contact must be a SIPS URI"),
                        &request,
                    )
                    .build();
                return Ok((response, None));
            }
        }
        dialog.route_set = route_set_from_request(&request);

        // The lookup key includes the subscription's event id parameter so
        // multiple subscriptions on the same dialog (RFC 6665 §4.5.2) don't
        // clobber each other in the shared lookup map.
        let lookup_key = subscription_lookup_key(
            &dialog.call_id,
            dialog.local_tag.as_deref().unwrap_or(""),
            dialog.remote_tag.as_deref().unwrap_or(""),
            dialog.event_id.as_deref(),
        );

        // Reserve capacity before any shared state is written.
        let reservation = self.owned_lock().try_reserve(
            dialog_id.clone(),
            OwnedSubscription {
                lookup_key: lookup_key.clone(),
                source_ip: source.ip(),
            },
            &policy,
        );
        if let Err(cap) = reservation {
            debug!(
                per_source = matches!(cap, ReserveError::SourceCap),
                "SUBSCRIBE refused: subscription capacity is full"
            );
            let response = self
                .build_response_from_request(StatusCode::ServiceUnavailable, None, &request)
                .header(TypedHeader::RetryAfter(RetryAfter::new(
                    SUBSCRIPTION_CAPACITY_RETRY_AFTER_SECS,
                )))
                .build();
            return Ok((response, None));
        }

        // Store the dialog
        self.inner.dialogs.insert(dialog_id.clone(), dialog);
        self.inner
            .dialog_lookup
            .insert(lookup_key, dialog_id.clone());

        // Start the exact expiry owner.
        if let Err(error) = self
            .start_expiry_task(
                dialog_id.clone(),
                Duration::from_secs(adjusted_expires as u64),
            )
            .await
        {
            self.release_owned(&dialog_id);
            return Err(error);
        }

        let response = self.build_ok_with_local_tag(&request, &local_tag, adjusted_expires);

        // This legacy DialogEvent channel is observational only. The caller
        // owns the SUBSCRIBE response and any initial NOTIFY policy; a full or
        // absent observer must never delay the wire response.
        let _ = self
            .inner
            .event_tx
            .try_send(DialogEvent::SubscriptionCreated {
                dialog_id: dialog_id.clone(),
                event_package,
                expires: Duration::from_secs(adjusted_expires as u64),
            });

        Ok((response, Some(dialog_id)))
    }

    /// Build the 200 OK for a SUBSCRIBE, adding our To tag.
    fn build_ok_with_local_tag(
        &self,
        request: &Request,
        local_tag: &str,
        expires: u32,
    ) -> Response {
        let mut response = self
            .build_response_from_request(StatusCode::Ok, None, request)
            .expires(expires);

        // Add To tag for dialog creation
        if let Some(to) = request.to() {
            response = response.to(
                to.display_name.as_deref().unwrap_or(""),
                &to.uri.to_string(),
                Some(local_tag),
            );
        }

        response.build()
    }

    /// Decide whether a new subscription may be created. Returns the
    /// rejection to send, or `None` to proceed.
    async fn authorize_new_subscription(
        &self,
        request: &Request,
        source: SocketAddr,
        event_package: &str,
        policy: &SubscriptionPolicy,
    ) -> Option<Response> {
        let authorizer = self
            .inner
            .authorizer
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let decision = match authorizer {
            Some(authorizer) => authorizer.authorize(request, source, event_package).await,
            None if policy.admission.admits(event_package) => SubscribeDecision::Accept,
            None => SubscribeDecision::reject(StatusCode::Forbidden),
        };
        match decision {
            SubscribeDecision::Accept => None,
            SubscribeDecision::Reject { status, headers } => {
                let status = if status.as_u16() >= 400 {
                    status
                } else {
                    StatusCode::Forbidden
                };
                debug!(
                    status = status.as_u16(),
                    "SUBSCRIBE refused by subscription policy"
                );
                let mut builder = self.build_response_from_request(status, None, request);
                for header in headers {
                    builder = builder.header(header);
                }
                Some(builder.build())
            }
        }
    }

    /// Refresh or remove a subscription this manager holds when `request` is
    /// a SUBSCRIBE inside it. Returns `None` when the request does not match
    /// an owned subscription.
    async fn refresh_owned_subscription(
        &self,
        request: &Request,
        event_package: &str,
        event_id: Option<&str>,
        expires: u32,
        min_expires: u32,
        max_expires: u32,
    ) -> DialogResult<Option<Response>> {
        let Some(local_tag) = request.to().and_then(|to| to.tag().map(|t| t.to_string())) else {
            return Ok(None);
        };
        let Some(call_id) = request.call_id().map(|c| c.value().to_string()) else {
            return Ok(None);
        };
        let remote_tag = request
            .from()
            .and_then(|from| from.tag().map(|t| t.to_string()))
            .unwrap_or_default();
        let lookup_key = subscription_lookup_key(&call_id, &local_tag, &remote_tag, event_id);
        let Some(dialog_id) = self
            .inner
            .dialog_lookup
            .get(&lookup_key)
            .map(|entry| entry.value().clone())
        else {
            return Ok(None);
        };
        if !self.owns(&dialog_id) {
            return Ok(None);
        }
        let same_package = self
            .inner
            .dialogs
            .get(&dialog_id)
            .is_some_and(|dialog| dialog.event_package.as_deref() == Some(event_package));
        if !same_package {
            return Ok(None);
        }

        if expires == 0 {
            self.terminate_subscription_owned(
                &dialog_id,
                Some(SubscriptionTerminationReason::ClientRequested),
                None,
            )
            .await?;
            let response = self
                .build_response_from_request(StatusCode::Ok, None, request)
                .expires(0)
                .build();
            return Ok(Some(response));
        }

        if expires < min_expires {
            let response = self
                .build_response_from_request(StatusCode::IntervalTooBrief, None, request)
                .min_expires(min_expires)
                .build();
            return Ok(Some(response));
        }

        let granted = expires.min(max_expires);
        if let Some(mut dialog) = self.inner.dialogs.get_mut(&dialog_id) {
            if let Some(cseq) = request.cseq() {
                dialog.remote_cseq = cseq.seq;
            }
            // RFC 6665 §4.1.2: SUBSCRIBE is a target refresh request. The
            // route set stays as the initial SUBSCRIBE set it.
            if let Some(remote_target) = remote_target_from_request(request) {
                if !dialog.update_remote_target(remote_target) {
                    warn!(
                        dialog = %dialog_id,
                        "Kept subscription target: refresh Contact is not a SIPS URI"
                    );
                }
            }
        }
        if let Err(error) = self
            .start_expiry_task(dialog_id.clone(), Duration::from_secs(granted as u64))
            .await
        {
            self.release_owned(&dialog_id);
            return Err(error);
        }
        if !self.owns(&dialog_id) {
            // The previous expiry claimed the subscription while this refresh
            // waited for it; drop the timer that refresh just armed.
            self.inner
                .expiry_tasks
                .cancel_dialog(&dialog_id)
                .await
                .map_err(Self::expiry_error)?;
            let response = self
                .build_response_from_request(
                    StatusCode::CallOrTransactionDoesNotExist,
                    None,
                    request,
                )
                .build();
            return Ok(Some(response));
        }
        let response = self
            .build_response_from_request(StatusCode::Ok, None, request)
            .expires(granted)
            .build();
        Ok(Some(response))
    }

    /// Handle incoming NOTIFY request
    pub async fn handle_notify(
        &self,
        request: Request,
        _source: SocketAddr,
    ) -> DialogResult<Response> {
        // Extract Subscription-State header
        let subscription_state = request
            .header(&HeaderName::SubscriptionState)
            .and_then(|h| match h {
                TypedHeader::SubscriptionState(s) => Some(s),
                _ => None,
            })
            .ok_or_else(|| {
                DialogError::protocol_error("NOTIFY requires Subscription-State header")
            })?;

        // Find subscription by Call-ID, tags, and Event header `id` parameter.
        // Per RFC 6665 §4.5.2, multiple subscriptions can share one dialog;
        // the `Event: pkg;id=<sid>` parameter disambiguates them.
        let call_id = request
            .call_id()
            .map(|c| c.value().to_string())
            .ok_or_else(|| DialogError::protocol_error("Missing Call-ID"))?;

        let to_tag = request.to().and_then(|t| t.tag().map(|s| s.to_string()));

        let from_tag = request.from().and_then(|f| f.tag().map(|s| s.to_string()));

        let event_id = request.header(&HeaderName::Event).and_then(|h| match h {
            TypedHeader::Event(e) => e.id.clone(),
            _ => None,
        });

        let lookup_key = subscription_lookup_key(
            &call_id,
            to_tag.as_deref().unwrap_or(""),
            from_tag.as_deref().unwrap_or(""),
            event_id.as_deref(),
        );

        if let Some(dialog_id_entry) = self.inner.dialog_lookup.get(&lookup_key) {
            let dialog_id = dialog_id_entry.value().clone();
            drop(dialog_id_entry);

            if let Some(mut dialog) = self.inner.dialogs.get_mut(&dialog_id) {
                // Update subscription state
                let new_state =
                    SubscriptionState::from_header_value(&subscription_state.to_string());
                dialog.subscription_state = Some(new_state.clone());
                let terminated = new_state.is_terminated();
                drop(dialog);

                // The DialogManager's typed causal sink owns session
                // processing. Keep this public compatibility channel as a
                // best-effort observation only.
                let _ = self.inner.event_tx.try_send(DialogEvent::NotifyReceived {
                    dialog_id: dialog_id.clone(),
                    state: new_state.clone(),
                    body: if !request.body().is_empty() {
                        Some(request.body().to_vec())
                    } else {
                        None
                    },
                });

                // If subscription is terminated, clean up
                if terminated {
                    self.cleanup_subscription(&dialog_id).await?;
                }
            }
        }

        // Always respond 200 OK to NOTIFY (RFC 6665)
        // Always respond 200 OK to NOTIFY (RFC 6665)
        let response = self
            .build_response_from_request(StatusCode::Ok, None, &request)
            .build();

        Ok(response)
    }

    /// Mark subscription as active after initial NOTIFY is sent
    pub async fn activate_subscription(&self, dialog_id: &DialogId) -> DialogResult<()> {
        if let Some(mut dialog) = self.inner.dialogs.get_mut(dialog_id) {
            if let Some(SubscriptionState::Pending) = &dialog.subscription_state {
                dialog.subscription_state = Some(SubscriptionState::Active {
                    remaining_duration: Duration::from_secs(3600),
                    original_duration: Duration::from_secs(3600),
                });
                dialog.state = DialogState::Confirmed;
                debug!("Subscription {} activated", dialog_id);
            }
        }
        Ok(())
    }

    /// Install the one exact-dialog expiry owner for this generation.
    async fn start_expiry_task(
        &self,
        dialog_id: DialogId,
        duration: Duration,
    ) -> DialogResult<u64> {
        self.inner
            .expiry_tasks
            .schedule(Arc::downgrade(&self.inner), dialog_id, duration)
            .await
            .map_err(Self::expiry_error)
    }

    /// Clean up a terminated subscription
    async fn cleanup_subscription(&self, dialog_id: &DialogId) -> DialogResult<()> {
        self.inner
            .expiry_tasks
            .cancel_dialog(dialog_id)
            .await
            .map_err(Self::expiry_error)?;
        self.mark_subscription_terminated(dialog_id);
        Ok(())
    }

    /// Mark a subscription terminated. A subscription this manager created
    /// from an inbound SUBSCRIBE is then removed from the shared dialog
    /// stores and the capacity accounting, so ended subscriptions do not
    /// accumulate.
    fn mark_subscription_terminated(&self, dialog_id: &DialogId) {
        if let Some(mut dialog) = self.inner.dialogs.get_mut(dialog_id) {
            dialog.state = DialogState::Terminated;
        }
        self.release_owned(dialog_id);
        debug!("Cleaned up subscription {}", dialog_id);
    }

    fn expiry_error(error: SubscriptionExpiryError) -> DialogError {
        DialogError::internal_error(
            &format!("Subscription expiry lifecycle failed: {error}"),
            None,
        )
    }

    /// Close admission and observe every expiry task's completion. This is
    /// called by `DialogManager::stop` before the dialog store is cleared.
    pub(crate) async fn close_expiry_tasks(&self) -> DialogResult<()> {
        self.inner
            .expiry_tasks
            .close_all()
            .await
            .map_err(Self::expiry_error)
    }

    #[cfg(test)]
    fn expiry_task_count(&self) -> usize {
        self.inner.expiry_tasks.len()
    }

    /// Build a response from a request, copying necessary headers
    fn build_response_from_request(
        &self,
        status: StatusCode,
        reason: Option<&str>,
        request: &Request,
    ) -> SimpleResponseBuilder {
        let mut builder = SimpleResponseBuilder::new(status, reason);

        // Copy required headers
        if let Some(from) = request.from() {
            builder = builder.from(
                from.display_name.as_deref().unwrap_or(""),
                &from.uri.to_string(),
                from.tag().as_deref(),
            );
        }

        if let Some(to) = request.to() {
            builder = builder.to(
                to.display_name.as_deref().unwrap_or(""),
                &to.uri.to_string(),
                to.tag().as_deref(),
            );
        }

        if let Some(call_id) = request.call_id() {
            builder = builder.call_id(&call_id.value());
        }

        if let Some(cseq) = request.cseq() {
            builder = builder.cseq(cseq.seq, cseq.method.clone());
        }

        // RFC 3261 §8.2.6.2: the response's Via values MUST equal the
        // request's, in order. Copy each header unchanged rather than
        // rebuilding it from host text, which would lose the sent-by port's
        // absence, `received`/`rport`, and an IPv6reference's brackets.
        for header in &request.headers {
            if let TypedHeader::Via(via) = header {
                builder = builder.header(TypedHeader::Via(via.clone()));
            }
        }

        builder
    }

    /// Get list of supported event packages
    fn get_supported_events(&self) -> Vec<String> {
        self.inner
            .event_packages
            .iter()
            .map(|entry| entry.key().clone())
            .collect()
    }

    /// Terminate a subscription
    pub async fn terminate_subscription(
        &self,
        dialog_id: &DialogId,
        reason: Option<SubscriptionTerminationReason>,
    ) -> DialogResult<()> {
        self.terminate_subscription_owned(dialog_id, reason, None)
            .await
    }

    async fn terminate_subscription_owned(
        &self,
        dialog_id: &DialogId,
        reason: Option<SubscriptionTerminationReason>,
        expiry_generation: Option<u64>,
    ) -> DialogResult<()> {
        if let Some(generation) = expiry_generation {
            if !self.inner.expiry_tasks.owns_claimed(dialog_id, generation) {
                return Ok(());
            }
        } else {
            // An explicit termination owns the result only after the previous
            // expiry generation is either cancelled or has completed.
            self.inner
                .expiry_tasks
                .cancel_dialog(dialog_id)
                .await
                .map_err(Self::expiry_error)?;
        }

        let already_terminated = self
            .inner
            .dialogs
            .get(dialog_id)
            .and_then(|dialog| dialog.subscription_state.clone())
            .is_some_and(|state| state.is_terminated());
        if already_terminated {
            self.mark_subscription_terminated(dialog_id);
            return Ok(());
        }

        let Some(mut dialog) = self.inner.dialogs.get_mut(dialog_id) else {
            return Ok(());
        };
        dialog.subscription_state = Some(SubscriptionState::Terminated {
            reason: reason.clone(),
        });
        drop(dialog);

        // Report the committed termination without putting observer
        // backpressure on expiry ownership or shutdown drain.
        let _ = self
            .inner
            .event_tx
            .try_send(DialogEvent::SubscriptionTerminated {
                dialog_id: dialog_id.clone(),
                reason: reason.map(|value| value.to_string()),
            });

        self.mark_subscription_terminated(dialog_id);
        Ok(())
    }
}

// Debug implementation for SubscriptionManager
impl std::fmt::Debug for SubscriptionManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubscriptionManager")
            .field("dialogs", &self.inner.dialogs.len())
            .field("expiry_tasks", &self.inner.expiry_tasks.len())
            .field("event_packages", &self.inner.event_packages.len())
            .finish()
    }
}

// Clone implementation for SubscriptionManager
impl Clone for SubscriptionManager {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvoip_sip_core::types::Uri;

    fn manager_with_subscription() -> (
        SubscriptionManager,
        Arc<DashMap<DialogId, Dialog>>,
        mpsc::Receiver<DialogEvent>,
        DialogId,
    ) {
        let dialogs = Arc::new(DashMap::new());
        let lookup = Arc::new(DashMap::new());
        let (event_tx, event_rx) = mpsc::channel(8);
        let manager = SubscriptionManager::new(Arc::clone(&dialogs), lookup, event_tx);
        let local_uri: Uri = "sip:subscriber@example.com".parse().unwrap();
        let remote_uri: Uri = "sip:notifier@example.com".parse().unwrap();
        let dialog_id = DialogId::new();
        let mut dialog = Dialog::new(
            "subscription-expiry-test".to_string(),
            local_uri,
            remote_uri,
            Some("local-tag".to_string()),
            Some("remote-tag".to_string()),
            true,
        );
        dialog.id = dialog_id.clone();
        dialog.event_package = Some("presence".to_string());
        dialog.subscription_state = Some(SubscriptionState::Pending);
        dialogs.insert(dialog_id.clone(), dialog);
        (manager, dialogs, event_rx, dialog_id)
    }

    async fn wait_for_no_expiry_tasks(manager: &SubscriptionManager) {
        tokio::time::timeout(Duration::from_secs(1), async {
            while manager.expiry_task_count() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("expiry task record must be released");
    }

    #[tokio::test]
    async fn subscribe_response_copies_ipv6_vias_unchanged() {
        let (manager, _dialogs, _events, _dialog_id) = manager_with_subscription();
        let request = rvoip_sip_core::builder::SimpleRequestBuilder::new(
            rvoip_sip_core::Method::Subscribe,
            "sip:notifier@[2001:db8::2]",
        )
        .unwrap()
        .from("", "sip:subscriber@[2001:db8::1]", Some("from-tag"))
        .to("", "sip:notifier@[2001:db8::2]", None)
        .call_id("subscribe-ipv6")
        .cseq(1)
        .via("[2001:db8::9]:5070", "UDP", Some("z9hG4bK.proxy"))
        .via("[2001:db8::1]", "UDP", Some("z9hG4bK.uac"))
        .build();

        let response = manager
            .build_response_from_request(StatusCode::Ok, None, &request)
            .build();
        let wire = response.to_string();
        // RFC 3261 §8.2.6.2: Via values equal the request's, in order; an
        // absent sent-by port stays absent and IPv6 stays bracketed.
        let proxy = wire
            .find("Via: SIP/2.0/UDP [2001:db8::9]:5070;branch=z9hG4bK.proxy")
            .expect(&wire);
        let uac = wire
            .find("Via: SIP/2.0/UDP [2001:db8::1];branch=z9hG4bK.uac")
            .expect(&wire);
        assert!(proxy < uac, "{wire}");
        manager.close_expiry_tasks().await.unwrap();
    }

    #[tokio::test]
    async fn exact_expiry_terminates_once_and_releases_task_record() {
        let (manager, dialogs, mut events, dialog_id) = manager_with_subscription();
        manager
            .start_expiry_task(dialog_id.clone(), Duration::from_millis(20))
            .await
            .unwrap();

        let event = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .expect("expiry event timeout")
            .expect("expiry event channel closed");
        match event {
            DialogEvent::SubscriptionTerminated {
                dialog_id: expired_dialog,
                reason,
            } => {
                assert_eq!(expired_dialog, dialog_id);
                assert_eq!(reason.as_deref(), Some("expired"));
            }
            other => panic!("expected subscription termination, got {other:?}"),
        }

        wait_for_no_expiry_tasks(&manager).await;
        let dialog = dialogs.get(&dialog_id).unwrap();
        assert_eq!(dialog.state, DialogState::Terminated);
        assert_eq!(
            dialog.subscription_state,
            Some(SubscriptionState::Terminated {
                reason: Some(SubscriptionTerminationReason::Expired),
            })
        );
        drop(dialog);
        assert!(
            tokio::time::timeout(Duration::from_millis(60), events.recv())
                .await
                .is_err(),
            "one expiry generation must emit exactly one termination"
        );
        manager.close_expiry_tasks().await.unwrap();
    }

    #[tokio::test]
    async fn stale_generation_cannot_remove_or_fire_replacement() {
        let (manager, _dialogs, mut events, dialog_id) = manager_with_subscription();
        let stale_generation = manager
            .start_expiry_task(dialog_id.clone(), Duration::from_secs(60))
            .await
            .unwrap();
        let replacement_generation = manager
            .start_expiry_task(dialog_id.clone(), Duration::from_millis(20))
            .await
            .unwrap();
        assert_ne!(stale_generation, replacement_generation);

        // This is the same exact removal a late completion guard performs.
        // It must not erase the newer dialog generation.
        assert!(manager
            .inner
            .expiry_tasks
            .remove_exact(&dialog_id, stale_generation)
            .is_none());
        assert_eq!(manager.expiry_task_count(), 1);

        let event = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .expect("replacement expiry event timeout")
            .expect("replacement expiry event channel closed");
        assert!(matches!(
            event,
            DialogEvent::SubscriptionTerminated { reason, .. }
                if reason.as_deref() == Some("expired")
        ));
        wait_for_no_expiry_tasks(&manager).await;
        manager.close_expiry_tasks().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_closes_admission_and_drains_long_expiry() {
        let (manager, _dialogs, mut events, dialog_id) = manager_with_subscription();
        manager
            .start_expiry_task(dialog_id.clone(), Duration::from_secs(60))
            .await
            .unwrap();
        assert_eq!(manager.expiry_task_count(), 1);

        manager.close_expiry_tasks().await.unwrap();
        assert_eq!(manager.expiry_task_count(), 0);
        assert!(events.try_recv().is_err());
        let error = manager
            .start_expiry_task(dialog_id, Duration::from_secs(60))
            .await
            .expect_err("closed registry must reject new expiry work");
        assert_eq!(error.diagnostic_class(), "internal");
    }

    #[tokio::test]
    async fn saturated_observer_cannot_delay_expiry_or_shutdown_drain() {
        let (manager, dialogs, _events, dialog_id) = manager_with_subscription();
        for _ in 0..8 {
            manager
                .inner
                .event_tx
                .try_send(DialogEvent::ShutdownReady)
                .expect("fill observational channel");
        }

        manager
            .start_expiry_task(dialog_id.clone(), Duration::from_millis(20))
            .await
            .expect("start exact expiry with saturated observer");
        wait_for_no_expiry_tasks(&manager).await;
        assert_eq!(
            dialogs.get(&dialog_id).expect("subscription dialog").state,
            DialogState::Terminated,
            "observer saturation must not suppress the committed expiry"
        );
        manager
            .close_expiry_tasks()
            .await
            .expect("observer saturation must not block drain");
    }

    // ---- Inbound SUBSCRIBE admission, limits and cleanup ----

    use crate::subscription::policy::{SubscriptionAdmission, SubscriptionPolicy};

    fn empty_manager(
        policy: SubscriptionPolicy,
    ) -> (
        SubscriptionManager,
        Arc<DashMap<DialogId, Dialog>>,
        Arc<DashMap<String, DialogId>>,
    ) {
        let dialogs = Arc::new(DashMap::new());
        let lookup = Arc::new(DashMap::new());
        let (event_tx, _event_rx) = mpsc::channel(1024);
        let manager = SubscriptionManager::with_policy(
            Arc::clone(&dialogs),
            Arc::clone(&lookup),
            event_tx,
            policy,
        );
        (manager, dialogs, lookup)
    }

    fn subscribe(
        call_id: &str,
        event: &str,
        expires: u32,
        to_tag: Option<&str>,
    ) -> rvoip_sip_core::Request {
        rvoip_sip_core::builder::SimpleRequestBuilder::new(
            rvoip_sip_core::Method::Subscribe,
            "sip:victim@192.0.2.1",
        )
        .unwrap()
        .from("", "sip:anon@evil.example", Some("from-tag"))
        .to("", "sip:victim@192.0.2.1", to_tag)
        .call_id(call_id)
        .cseq(1)
        .via(
            "198.51.100.7:5060",
            "UDP",
            Some(&format!("z9hG4bK-{call_id}")),
        )
        .event(event)
        .expires(expires)
        .build()
    }

    fn src(ip: &str) -> SocketAddr {
        format!("{ip}:5060").parse().unwrap()
    }

    fn local() -> SocketAddr {
        "192.0.2.1:5060".parse().unwrap()
    }

    fn response_expires(response: &Response) -> Option<u32> {
        response.header(&HeaderName::Expires).and_then(|h| match h {
            TypedHeader::Expires(e) => Some(e.0),
            _ => None,
        })
    }

    fn response_to_tag(response: &Response) -> String {
        response
            .to()
            .and_then(|to| to.tag().map(|t| t.to_string()))
            .expect("200 OK carries a To tag")
    }

    fn assert_no_subscription_state(
        manager: &SubscriptionManager,
        dialogs: &DashMap<DialogId, Dialog>,
        lookup: &DashMap<String, DialogId>,
    ) {
        assert_eq!(dialogs.len(), 0, "no subscription dialog may remain");
        assert_eq!(lookup.len(), 0, "no subscription lookup key may remain");
        assert_eq!(manager.active_subscription_count(), 0);
        assert!(manager.owned_lock().per_source.is_empty());
    }

    struct ShortPackage;

    impl EventPackage for ShortPackage {
        fn name(&self) -> &str {
            "short"
        }
        fn accept_types(&self) -> Vec<rvoip_sip_core::types::content_type::ContentType> {
            Vec::new()
        }
        fn validate_body(&self, _body: &[u8]) -> Result<(), String> {
            Ok(())
        }
        fn default_expires(&self) -> Duration {
            Duration::from_secs(1)
        }
        fn min_expires(&self) -> Duration {
            Duration::from_secs(1)
        }
    }

    #[tokio::test]
    async fn default_policy_rejects_anonymous_subscribe_and_keeps_no_state() {
        let (manager, dialogs, lookup) = empty_manager(SubscriptionPolicy::default());
        for i in 0..30 {
            let event = ["dialog", "presence", "message-summary", "refer"][i % 4];
            let (response, dialog_id) = manager
                .handle_subscribe(
                    subscribe(&format!("flood-{i}"), event, 86400, None),
                    src("198.51.100.7"),
                    local(),
                )
                .await
                .unwrap();
            assert_eq!(response.status_code(), 403, "event {event}");
            assert!(dialog_id.is_none());
        }
        assert_no_subscription_state(&manager, &dialogs, &lookup);
        assert_eq!(manager.expiry_task_count(), 0);
        manager.close_expiry_tasks().await.unwrap();
    }

    #[tokio::test]
    async fn opt_in_admits_only_listed_event_packages() {
        let (manager, _dialogs, _lookup) =
            empty_manager(SubscriptionPolicy::default().accept_event_packages(["presence"]));
        let (accepted, id) = manager
            .handle_subscribe(
                subscribe("ok", "presence", 600, None),
                src("198.51.100.7"),
                local(),
            )
            .await
            .unwrap();
        assert_eq!(accepted.status_code(), 200);
        assert!(id.is_some());
        let (rejected, id) = manager
            .handle_subscribe(
                subscribe("no", "dialog", 600, None),
                src("198.51.100.7"),
                local(),
            )
            .await
            .unwrap();
        assert_eq!(rejected.status_code(), 403);
        assert!(id.is_none());
        // Unregistered packages still answer 489.
        let (bad, _) = manager
            .handle_subscribe(
                subscribe("bad", "nope", 600, None),
                src("198.51.100.7"),
                local(),
            )
            .await
            .unwrap();
        assert_eq!(bad.status_code(), 489);
        assert_eq!(manager.active_subscription_count(), 1);
        manager.close_expiry_tasks().await.unwrap();
    }

    #[tokio::test]
    async fn accept_all_restores_legacy_admission() {
        let (manager, _dialogs, _lookup) = empty_manager(SubscriptionPolicy::default());
        manager.set_policy(SubscriptionPolicy::accept_all());
        assert_eq!(manager.policy().admission, SubscriptionAdmission::AcceptAll);
        for (i, event) in ["dialog", "presence", "message-summary", "refer"]
            .iter()
            .enumerate()
        {
            let (response, _) = manager
                .handle_subscribe(
                    subscribe(&format!("legacy-{i}"), event, 600, None),
                    src("198.51.100.7"),
                    local(),
                )
                .await
                .unwrap();
            assert_eq!(response.status_code(), 200, "event {event}");
        }
        manager.close_expiry_tasks().await.unwrap();
    }

    #[tokio::test]
    async fn granted_expires_is_clamped_to_policy_maximum() {
        let (manager, _dialogs, _lookup) = empty_manager(SubscriptionPolicy::accept_all());
        let (response, _) = manager
            .handle_subscribe(
                subscribe("clamp-1", "presence", 86400, None),
                src("198.51.100.7"),
                local(),
            )
            .await
            .unwrap();
        assert_eq!(response.status_code(), 200);
        assert_eq!(response_expires(&response), Some(3600));

        manager.set_policy(SubscriptionPolicy::accept_all().with_max_expires_secs(600));
        let (response, _) = manager
            .handle_subscribe(
                subscribe("clamp-2", "presence", 86400, None),
                src("198.51.100.7"),
                local(),
            )
            .await
            .unwrap();
        assert_eq!(response_expires(&response), Some(600));
        manager.close_expiry_tasks().await.unwrap();
    }

    #[tokio::test]
    async fn per_source_and_total_caps_answer_503_with_retry_after() {
        let (manager, _dialogs, _lookup) = empty_manager(
            SubscriptionPolicy::accept_all()
                .with_max_subscriptions(3)
                .with_max_subscriptions_per_source(2),
        );
        for i in 0..2 {
            let (response, _) = manager
                .handle_subscribe(
                    subscribe(&format!("a-{i}"), "presence", 600, None),
                    src("198.51.100.7"),
                    local(),
                )
                .await
                .unwrap();
            assert_eq!(response.status_code(), 200);
        }
        let (over_source, id) = manager
            .handle_subscribe(
                subscribe("a-2", "presence", 600, None),
                src("198.51.100.7"),
                local(),
            )
            .await
            .unwrap();
        assert_eq!(over_source.status_code(), 503);
        assert!(id.is_none());
        assert!(over_source.header(&HeaderName::RetryAfter).is_some());

        // Another source still fits under the total cap...
        let (other, _) = manager
            .handle_subscribe(
                subscribe("b-0", "presence", 600, None),
                src("203.0.113.9"),
                local(),
            )
            .await
            .unwrap();
        assert_eq!(other.status_code(), 200);
        // ...until the total cap is full.
        let (over_total, _) = manager
            .handle_subscribe(
                subscribe("c-0", "presence", 600, None),
                src("192.0.2.200"),
                local(),
            )
            .await
            .unwrap();
        assert_eq!(over_total.status_code(), 503);
        assert_eq!(manager.active_subscription_count(), 3);
        manager.close_expiry_tasks().await.unwrap();
    }

    #[tokio::test]
    async fn unsubscribe_and_terminate_cycles_leave_no_state() {
        let (manager, dialogs, lookup) =
            empty_manager(SubscriptionPolicy::accept_all().with_max_subscriptions_per_source(4));
        for i in 0..50 {
            // Unsubscribe in-dialog with Expires: 0.
            let call_id = format!("cycle-unsub-{i}");
            let (ok, id) = manager
                .handle_subscribe(
                    subscribe(&call_id, "presence", 600, None),
                    src("198.51.100.7"),
                    local(),
                )
                .await
                .unwrap();
            assert_eq!(ok.status_code(), 200);
            assert!(id.is_some());
            let to_tag = response_to_tag(&ok);
            let (unsub, id) = manager
                .handle_subscribe(
                    subscribe(&call_id, "presence", 0, Some(&to_tag)),
                    src("198.51.100.7"),
                    local(),
                )
                .await
                .unwrap();
            assert_eq!(unsub.status_code(), 200);
            assert_eq!(response_expires(&unsub), Some(0));
            assert!(id.is_none(), "an unsubscribe never creates a dialog");

            // Terminate from the notifier side.
            let (ok, id) = manager
                .handle_subscribe(
                    subscribe(&format!("cycle-term-{i}"), "dialog", 600, None),
                    src("198.51.100.7"),
                    local(),
                )
                .await
                .unwrap();
            assert_eq!(ok.status_code(), 200);
            manager
                .terminate_subscription(
                    &id.unwrap(),
                    Some(SubscriptionTerminationReason::ServerTerminated(
                        "test".into(),
                    )),
                )
                .await
                .unwrap();

            // A one-time fetch keeps nothing.
            let (fetch, id) = manager
                .handle_subscribe(
                    subscribe(&format!("cycle-fetch-{i}"), "presence", 0, None),
                    src("198.51.100.7"),
                    local(),
                )
                .await
                .unwrap();
            assert_eq!(fetch.status_code(), 200);
            assert!(id.is_none());
        }
        assert_no_subscription_state(&manager, &dialogs, &lookup);
        wait_for_no_expiry_tasks(&manager).await;
        manager.close_expiry_tasks().await.unwrap();
    }

    #[tokio::test]
    async fn in_dialog_refresh_reuses_subscription_and_reclamps() {
        let (manager, dialogs, lookup) = empty_manager(SubscriptionPolicy::accept_all());
        let (ok, id) = manager
            .handle_subscribe(
                subscribe("refresh", "presence", 600, None),
                src("198.51.100.7"),
                local(),
            )
            .await
            .unwrap();
        let id = id.unwrap();
        let to_tag = response_to_tag(&ok);
        let (refresh, refresh_id) = manager
            .handle_subscribe(
                subscribe("refresh", "presence", 86400, Some(&to_tag)),
                src("198.51.100.7"),
                local(),
            )
            .await
            .unwrap();
        assert_eq!(refresh.status_code(), 200);
        assert_eq!(response_expires(&refresh), Some(3600));
        assert!(refresh_id.is_none());
        assert_eq!(dialogs.len(), 1);
        assert_eq!(lookup.len(), 1);
        assert_eq!(manager.active_subscriptions(), vec![id]);
        assert_eq!(manager.expiry_task_count(), 1);
        manager.close_expiry_tasks().await.unwrap();
    }

    #[tokio::test]
    async fn expired_subscription_is_removed_from_shared_stores() {
        let (mut manager, dialogs, lookup) = empty_manager(SubscriptionPolicy::accept_all());
        manager.register_event_package(Box::new(ShortPackage));
        for i in 0..5 {
            let (ok, _) = manager
                .handle_subscribe(
                    subscribe(&format!("expire-{i}"), "short", 1, None),
                    src("198.51.100.7"),
                    local(),
                )
                .await
                .unwrap();
            assert_eq!(ok.status_code(), 200);
        }
        assert_eq!(manager.active_subscription_count(), 5);
        tokio::time::timeout(Duration::from_secs(5), async {
            while manager.active_subscription_count() != 0 || !dialogs.is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("expired subscriptions must be released");
        assert_no_subscription_state(&manager, &dialogs, &lookup);
        wait_for_no_expiry_tasks(&manager).await;
        manager.close_expiry_tasks().await.unwrap();
    }

    #[tokio::test]
    async fn authorizer_decides_instead_of_static_admission() {
        use crate::subscription::policy::{SubscribeAuthorizer, SubscribeDecision};

        struct OnlyTrusted;

        #[async_trait::async_trait]
        impl SubscribeAuthorizer for OnlyTrusted {
            async fn authorize(
                &self,
                _request: &Request,
                source: SocketAddr,
                _event_package: &str,
            ) -> SubscribeDecision {
                if source.ip().to_string() == "203.0.113.9" {
                    SubscribeDecision::Accept
                } else {
                    SubscribeDecision::reject(StatusCode::Unauthorized)
                }
            }
        }

        let (manager, _dialogs, _lookup) = empty_manager(SubscriptionPolicy::default());
        manager.set_subscribe_authorizer(Some(Arc::new(OnlyTrusted)));
        let (trusted, _) = manager
            .handle_subscribe(
                subscribe("trusted", "presence", 600, None),
                src("203.0.113.9"),
                local(),
            )
            .await
            .unwrap();
        assert_eq!(trusted.status_code(), 200);
        let (other, id) = manager
            .handle_subscribe(
                subscribe("other", "presence", 600, None),
                src("198.51.100.7"),
                local(),
            )
            .await
            .unwrap();
        assert_eq!(other.status_code(), 401);
        assert!(id.is_none());

        manager.set_subscribe_authorizer(None);
        let (fallback, _) = manager
            .handle_subscribe(
                subscribe("fallback", "presence", 600, None),
                src("203.0.113.9"),
                local(),
            )
            .await
            .unwrap();
        assert_eq!(fallback.status_code(), 403);
        manager.close_expiry_tasks().await.unwrap();
    }

    // ---- Subscription dialog remote target and route set ----

    fn subscribe_from_contact(
        call_id: &str,
        from: &str,
        to_tag: Option<&str>,
        cseq: u32,
        contact: Option<&str>,
        record_route: Option<&str>,
    ) -> Request {
        use rvoip_sip_core::types::record_route::RecordRoute;
        use std::str::FromStr;

        let mut builder = rvoip_sip_core::builder::SimpleRequestBuilder::new(
            rvoip_sip_core::Method::Subscribe,
            "sip:victim@192.0.2.1",
        )
        .unwrap()
        .from("", from, Some("from-tag"))
        .to("", "sip:victim@192.0.2.1", to_tag)
        .call_id(call_id)
        .cseq(cseq)
        .via(
            "198.51.100.7:5060",
            "UDP",
            Some(&format!("z9hG4bK-{call_id}-{cseq}")),
        )
        .event("presence")
        .expires(600);
        if let Some(contact) = contact {
            builder = builder.contact(contact, None);
        }
        let mut request = builder.build();
        if let Some(record_route) = record_route {
            request.headers.push(TypedHeader::RecordRoute(
                RecordRoute::from_str(record_route).expect("record-route"),
            ));
        }
        request
    }

    #[tokio::test]
    async fn subscription_dialog_targets_contact_and_record_route() {
        let (manager, dialogs, _lookup) = empty_manager(SubscriptionPolicy::accept_all());
        let contact: Uri = "sip:anon@198.51.100.20:5070".parse().unwrap();
        let (ok, id) = manager
            .handle_subscribe(
                subscribe_from_contact(
                    "target",
                    "sip:anon@subscriber.example",
                    None,
                    1,
                    Some(&contact.to_string()),
                    Some("<sip:p1.example.com;lr>, <sip:p2.example.com;lr>"),
                ),
                src("198.51.100.7"),
                local(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status_code(), 200);
        let id = id.expect("subscription dialog");

        let mut dialog = dialogs.get_mut(&id).expect("subscription dialog");
        // RFC 6665 §4.1.2: the remote target is the Contact, not the From URI.
        assert_eq!(dialog.remote_target, contact);
        assert!(dialog.remote_uri.to_string().contains("subscriber.example"));
        // RFC 3261 §12.1.1: the UAS keeps Record-Route in message order.
        let routes: Vec<String> = dialog.route_set.iter().map(ToString::to_string).collect();
        assert_eq!(routes.len(), 2, "{routes:?}");
        assert!(routes[0].contains("p1.example.com"), "{routes:?}");
        assert!(routes[1].contains("p2.example.com"), "{routes:?}");
        // The NOTIFY template is built from the dialog's target and routes.
        let notify = dialog.create_request_template(rvoip_sip_core::Method::Notify);
        assert_eq!(notify.target_uri, contact);
        assert_eq!(notify.route_set, dialog.route_set);
        drop(dialog);
        manager.close_expiry_tasks().await.unwrap();
    }

    #[tokio::test]
    async fn resubscribe_refreshes_target_and_keeps_route_set() {
        let (manager, dialogs, _lookup) = empty_manager(SubscriptionPolicy::accept_all());
        let (ok, id) = manager
            .handle_subscribe(
                subscribe_from_contact(
                    "refresh-target",
                    "sip:anon@subscriber.example",
                    None,
                    1,
                    Some("sip:anon@198.51.100.20:5070"),
                    Some("<sip:p1.example.com;lr>"),
                ),
                src("198.51.100.7"),
                local(),
            )
            .await
            .unwrap();
        let id = id.expect("subscription dialog");
        let to_tag = response_to_tag(&ok);

        let moved: Uri = "sip:anon@198.51.100.21:5072".parse().unwrap();
        let (refresh, refresh_id) = manager
            .handle_subscribe(
                subscribe_from_contact(
                    "refresh-target",
                    "sip:anon@subscriber.example",
                    Some(&to_tag),
                    2,
                    Some(&moved.to_string()),
                    Some("<sip:other.example.com;lr>"),
                ),
                src("198.51.100.7"),
                local(),
            )
            .await
            .unwrap();
        assert_eq!(refresh.status_code(), 200);
        assert!(refresh_id.is_none());

        let dialog = dialogs.get(&id).expect("subscription dialog");
        assert_eq!(dialog.remote_target, moved);
        // The route set is fixed when the dialog is created (RFC 3261 §12.2).
        assert_eq!(dialog.route_set.len(), 1);
        assert!(dialog.route_set[0].to_string().contains("p1.example.com"));
        drop(dialog);
        manager.close_expiry_tasks().await.unwrap();
    }

    #[tokio::test]
    async fn subscribe_without_contact_keeps_from_uri_target() {
        let (manager, dialogs, _lookup) = empty_manager(SubscriptionPolicy::accept_all());
        let (ok, id) = manager
            .handle_subscribe(
                subscribe_from_contact(
                    "no-contact",
                    "sip:anon@subscriber.example",
                    None,
                    1,
                    None,
                    None,
                ),
                src("198.51.100.7"),
                local(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status_code(), 200);
        let dialog = dialogs.get(&id.expect("subscription dialog")).unwrap();
        assert_eq!(dialog.remote_target, dialog.remote_uri);
        assert!(dialog.route_set.is_empty());
        drop(dialog);
        manager.close_expiry_tasks().await.unwrap();
    }

    #[tokio::test]
    async fn secure_subscribe_with_non_sips_contact_is_refused_without_state() {
        let (manager, dialogs, lookup) = empty_manager(SubscriptionPolicy::accept_all());
        let (response, id) = manager
            .handle_subscribe(
                subscribe_from_contact(
                    "secure",
                    "sips:anon@subscriber.example",
                    None,
                    1,
                    Some("sip:anon@198.51.100.20:5070"),
                    None,
                ),
                src("198.51.100.7"),
                local(),
            )
            .await
            .unwrap();
        assert_eq!(response.status_code(), 400);
        assert!(id.is_none());
        assert_no_subscription_state(&manager, &dialogs, &lookup);
        manager.close_expiry_tasks().await.unwrap();
    }
}
