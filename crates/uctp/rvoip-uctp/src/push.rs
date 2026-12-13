//! Mobile push: the `rvoip.push/1` application profile.
//!
//! A mobile client that is about to sleep registers a push token with
//! `push.register`; when a call arrives for it, the server asks a
//! [`PushDeliveryHook`] to wake the device through its vendor (APNs, FCM,
//! Web Push, ...). The device reconnects, resumes with its session token
//! (`auth.response { method: "session-resume" }`) and answers the call with
//! the ordinary Session commands. See CONVERSATION_PROTOCOL.md §5.9.
//!
//! The profile rides on the [`ApplicationHandler`] mechanism, so it is off
//! unless an adapter installs [`PushProfileHandler`] as its application
//! handler. rvoip ships no vendor SDK: deployments implement
//! [`PushDeliveryHook`].
//!
//! Wire commands (the envelope `type` names the command, `payload.profile`
//! is `"rvoip.push/1"`):
//!
//! ```json
//! { "type": "push.register",
//!   "payload": { "profile": "rvoip.push/1", "platform": "apns",
//!                "token": "<device token>", "app_id": "com.example.app" } }
//! { "type": "push.unregister",
//!   "payload": { "profile": "rvoip.push/1", "registration_id": "preg_..." } }
//! ```
//!
//! Both are answered with `ack` carrying `registration_id`. Registering the
//! same platform and token again returns the same registration, so both
//! commands are safe to repeat.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use rvoip_core::identity::PrincipalOwnershipKey;
use serde_json::{json, Value};

use crate::application::{ApplicationContext, ApplicationError, ApplicationHandler};
use crate::envelope::UctpEnvelope;
use crate::types::MessageType;

/// The push application profile name.
pub const PUSH_PROFILE: &str = "rvoip.push/1";
/// Scope a principal needs to use the push profile.
pub const PUSH_SCOPE: &str = "uctp:push";
/// Envelope type that registers a push token.
pub const PUSH_REGISTER: &str = "push.register";
/// Envelope type that removes a push registration.
pub const PUSH_UNREGISTER: &str = "push.unregister";

/// Largest accepted push token, in bytes.
pub const MAX_PUSH_TOKEN_BYTES: usize = 4096;
/// Largest accepted platform name, in bytes.
pub const MAX_PUSH_PLATFORM_BYTES: usize = 32;
/// Largest accepted application ID, in bytes.
pub const MAX_PUSH_APP_ID_BYTES: usize = 256;
/// Default number of registrations kept per principal.
pub const DEFAULT_PUSH_REGISTRATIONS_PER_OWNER: usize = 16;
/// Default number of registrations kept in total.
pub const DEFAULT_PUSH_REGISTRATION_CAPACITY: usize = 100_000;

/// One device's push registration.
#[derive(Clone)]
#[non_exhaustive]
pub struct PushRegistration {
    /// Server-issued registration ID (`preg_...`).
    pub registration_id: String,
    /// The principal that registered the device.
    pub owner: PrincipalOwnershipKey,
    /// Push vendor, as named by the client (for example `apns`, `fcm`).
    pub platform: String,
    /// The vendor device token. Secret: never log it.
    pub token: String,
    /// The client application, when given (for example an APNs topic).
    pub app_id: Option<String>,
    /// When the registration was created or last renewed.
    pub registered_at: DateTime<Utc>,
}

impl fmt::Debug for PushRegistration {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PushRegistration")
            .field("registration_id", &self.registration_id)
            .field("platform", &self.platform)
            .field("token", &"[redacted]")
            .field("app_id_present", &self.app_id.is_some())
            .field("registered_at", &self.registered_at)
            .finish()
    }
}

/// What a push tells the device. [`Self::to_payload`] is the JSON a
/// [`PushDeliveryHook`] should carry to the device.
#[derive(Clone)]
#[non_exhaustive]
pub struct PushNotification {
    /// What happened, for example `incoming-session`.
    pub kind: String,
    /// Conversation the push is about.
    pub cid: Option<String>,
    /// Session the push is about.
    pub sid: Option<String>,
    /// Who is calling, as shown to the user.
    pub from: Option<String>,
    /// After this time the device should not act on the push.
    pub expires_at: Option<DateTime<Utc>>,
    /// Application data passed through unchanged.
    pub data: Value,
}

impl PushNotification {
    /// A push of `kind` with no other fields.
    pub fn new(kind: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            cid: None,
            sid: None,
            from: None,
            expires_at: None,
            data: Value::Null,
        }
    }

    /// An incoming-call push for Session `sid` in Conversation `cid`.
    pub fn incoming_session(cid: impl Into<String>, sid: impl Into<String>) -> Self {
        let mut notification = Self::new("incoming-session");
        notification.cid = Some(cid.into());
        notification.sid = Some(sid.into());
        notification
    }

    /// Set who is calling.
    pub fn with_from(mut self, from: impl Into<String>) -> Self {
        self.from = Some(from.into());
        self
    }

    /// Set when the push stops being actionable.
    pub fn with_expires_at(mut self, expires_at: DateTime<Utc>) -> Self {
        self.expires_at = Some(expires_at);
        self
    }

    /// Attach application data.
    pub fn with_data(mut self, data: Value) -> Self {
        self.data = data;
        self
    }

    /// The JSON payload delivered to the device.
    pub fn to_payload(&self) -> Value {
        let mut payload = json!({ "profile": PUSH_PROFILE, "kind": self.kind });
        let object = payload.as_object_mut().expect("object literal");
        if let Some(cid) = &self.cid {
            object.insert("cid".into(), Value::String(cid.clone()));
        }
        if let Some(sid) = &self.sid {
            object.insert("sid".into(), Value::String(sid.clone()));
        }
        if let Some(from) = &self.from {
            object.insert("from".into(), Value::String(from.clone()));
        }
        if let Some(expires_at) = &self.expires_at {
            object.insert("expires_at".into(), json!(expires_at));
        }
        if !self.data.is_null() {
            object.insert("data".into(), self.data.clone());
        }
        payload
    }
}

impl fmt::Debug for PushNotification {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PushNotification")
            .field("kind", &self.kind)
            .field("cid_present", &self.cid.is_some())
            .field("sid_present", &self.sid.is_some())
            .field("from_present", &self.from.is_some())
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Why a vendor delivery failed.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PushDeliveryError {
    /// The vendor says the token is no longer valid. The registration is
    /// removed.
    Unregistered,
    /// The vendor refused this push; the registration is kept.
    Rejected(String),
    /// The vendor could not be reached; the registration is kept.
    Unavailable(String),
}

impl fmt::Display for PushDeliveryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unregistered => formatter.write_str("push token unregistered"),
            Self::Rejected(_) => formatter.write_str("push rejected by vendor"),
            Self::Unavailable(_) => formatter.write_str("push vendor unavailable"),
        }
    }
}

impl std::error::Error for PushDeliveryError {}

/// Delivers a push through a vendor. Implemented by deployments; rvoip
/// ships none.
#[async_trait]
pub trait PushDeliveryHook: Send + Sync + fmt::Debug {
    /// Deliver `notification` to the device behind `registration`.
    async fn deliver(
        &self,
        registration: &PushRegistration,
        notification: &PushNotification,
    ) -> Result<(), PushDeliveryError>;
}

/// The outcome of [`PushProfileHandler::notify`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PushDeliveryReport {
    /// Registrations the hook was called for.
    pub attempted: usize,
    /// Deliveries the hook reported as sent.
    pub delivered: usize,
    /// Registrations removed because the vendor reported them unregistered.
    pub removed: usize,
}

#[derive(Default)]
struct Registry {
    by_id: HashMap<String, PushRegistration>,
    by_owner: HashMap<PrincipalOwnershipKey, Vec<String>>,
}

impl Registry {
    fn remove(&mut self, registration_id: &str) -> Option<PushRegistration> {
        let registration = self.by_id.remove(registration_id)?;
        if let Some(ids) = self.by_owner.get_mut(&registration.owner) {
            ids.retain(|id| id != registration_id);
            if ids.is_empty() {
                self.by_owner.remove(&registration.owner);
            }
        }
        Some(registration)
    }
}

/// The `rvoip.push/1` [`ApplicationHandler`], with an in-process
/// registration registry. Install it as an adapter's application handler,
/// keep an `Arc` to it, and call [`Self::notify`] when a call must wake a
/// principal's devices.
pub struct PushProfileHandler {
    hook: Arc<dyn PushDeliveryHook>,
    per_owner: usize,
    capacity: usize,
    registry: parking_lot::Mutex<Registry>,
}

impl fmt::Debug for PushProfileHandler {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PushProfileHandler")
            .field("hook", &self.hook)
            .field("per_owner", &self.per_owner)
            .field("capacity", &self.capacity)
            .field("registrations", &self.len())
            .finish()
    }
}

fn string_field(
    payload: &Value,
    name: &'static str,
    max: usize,
) -> Result<Option<String>, ApplicationError> {
    match payload.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if !text.is_empty() && text.len() <= max => {
            Ok(Some(text.clone()))
        }
        Some(_) => Err(ApplicationError::new(400, format!("invalid-{name}"))),
    }
}

fn valid_platform(platform: &str) -> bool {
    platform
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn ack(registration_id: &str, extra: Option<(&str, Value)>) -> UctpEnvelope {
    let mut payload = json!({ "profile": PUSH_PROFILE, "registration_id": registration_id });
    if let Some((key, value)) = extra {
        payload[key] = value;
    }
    UctpEnvelope::new(MessageType::Ack, payload)
}

impl PushProfileHandler {
    /// A handler delivering through `hook`, with the default limits.
    pub fn new(hook: Arc<dyn PushDeliveryHook>) -> Self {
        Self {
            hook,
            per_owner: DEFAULT_PUSH_REGISTRATIONS_PER_OWNER,
            capacity: DEFAULT_PUSH_REGISTRATION_CAPACITY,
            registry: parking_lot::Mutex::new(Registry::default()),
        }
    }

    /// Keep at most `per_owner` registrations per principal (minimum 1);
    /// registering more drops the oldest.
    pub fn with_registrations_per_owner(mut self, per_owner: usize) -> Self {
        self.per_owner = per_owner.max(1);
        self
    }

    /// Keep at most `capacity` registrations in total (minimum 1); new
    /// registrations beyond it are refused with 503.
    pub fn with_capacity(mut self, capacity: usize) -> Self {
        self.capacity = capacity.max(1);
        self
    }

    /// Number of registrations held.
    pub fn len(&self) -> usize {
        self.registry.lock().by_id.len()
    }

    /// Whether no registrations are held.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The registrations of `owner`, oldest first.
    pub fn registrations(&self, owner: &PrincipalOwnershipKey) -> Vec<PushRegistration> {
        let registry = self.registry.lock();
        registry
            .by_owner
            .get(owner)
            .into_iter()
            .flatten()
            .filter_map(|id| registry.by_id.get(id).cloned())
            .collect()
    }

    /// Push `notification` to every device `owner` registered. Devices the
    /// vendor reports as unregistered are removed.
    pub async fn notify(
        &self,
        owner: &PrincipalOwnershipKey,
        notification: &PushNotification,
    ) -> PushDeliveryReport {
        let mut report = PushDeliveryReport::default();
        for registration in self.registrations(owner) {
            report.attempted += 1;
            match self.hook.deliver(&registration, notification).await {
                Ok(()) => report.delivered += 1,
                Err(PushDeliveryError::Unregistered) => {
                    if self
                        .registry
                        .lock()
                        .remove(&registration.registration_id)
                        .is_some()
                    {
                        report.removed += 1;
                    }
                }
                Err(_) => {}
            }
        }
        metrics::counter!("uctp_push_deliveries_total", "outcome" => "delivered")
            .increment(report.delivered as u64);
        metrics::counter!("uctp_push_deliveries_total", "outcome" => "failed")
            .increment((report.attempted - report.delivered) as u64);
        report
    }

    fn register(
        &self,
        owner: PrincipalOwnershipKey,
        payload: &Value,
    ) -> Result<UctpEnvelope, ApplicationError> {
        let platform = string_field(payload, "platform", MAX_PUSH_PLATFORM_BYTES)?
            .filter(|platform| valid_platform(platform))
            .ok_or_else(|| ApplicationError::new(400, "invalid-platform"))?;
        let token = string_field(payload, "token", MAX_PUSH_TOKEN_BYTES)?
            .ok_or_else(|| ApplicationError::new(400, "invalid-token"))?;
        let app_id = string_field(payload, "app_id", MAX_PUSH_APP_ID_BYTES)?;

        let mut registry = self.registry.lock();
        let existing = registry.by_owner.get(&owner).and_then(|ids| {
            ids.iter()
                .find(|id| {
                    registry
                        .by_id
                        .get(*id)
                        .is_some_and(|r| r.platform == platform && r.token == token)
                })
                .cloned()
        });
        if let Some(registration_id) = existing {
            if let Some(registration) = registry.by_id.get_mut(&registration_id) {
                registration.app_id = app_id;
                registration.registered_at = Utc::now();
            }
            return Ok(ack(&registration_id, None));
        }
        if registry.by_id.len() >= self.capacity {
            return Err(ApplicationError::new(503, "push-registry-full"));
        }
        while registry
            .by_owner
            .get(&owner)
            .is_some_and(|ids| ids.len() >= self.per_owner)
        {
            let oldest = registry.by_owner[&owner][0].clone();
            registry.remove(&oldest);
        }
        let registration_id = format!("preg_{}", uuid::Uuid::new_v4().simple());
        registry.by_id.insert(
            registration_id.clone(),
            PushRegistration {
                registration_id: registration_id.clone(),
                owner: owner.clone(),
                platform,
                token,
                app_id,
                registered_at: Utc::now(),
            },
        );
        registry
            .by_owner
            .entry(owner)
            .or_default()
            .push(registration_id.clone());
        Ok(ack(&registration_id, None))
    }

    fn unregister(
        &self,
        owner: &PrincipalOwnershipKey,
        payload: &Value,
    ) -> Result<UctpEnvelope, ApplicationError> {
        let registration_id = string_field(payload, "registration_id", 128)?
            .ok_or_else(|| ApplicationError::new(400, "invalid-registration_id"))?;
        let mut registry = self.registry.lock();
        let owned = registry
            .by_id
            .get(&registration_id)
            .is_some_and(|registration| &registration.owner == owner);
        // A registration of another principal is reported exactly like an
        // unknown one.
        let removed = owned && registry.remove(&registration_id).is_some();
        Ok(ack(
            &registration_id,
            Some(("removed", Value::Bool(removed))),
        ))
    }

    fn command(
        &self,
        context: &ApplicationContext,
        request: &UctpEnvelope,
    ) -> Result<UctpEnvelope, ApplicationError> {
        let owner = context.principal.ownership_key();
        match &request.msg_type {
            MessageType::Unknown(kind) if kind == PUSH_REGISTER => {
                self.register(owner, &request.payload)
            }
            MessageType::Unknown(kind) if kind == PUSH_UNREGISTER => {
                self.unregister(&owner, &request.payload)
            }
            _ => Err(ApplicationError::new(400, "unsupported-push-command")),
        }
    }
}

#[async_trait]
impl ApplicationHandler for PushProfileHandler {
    fn profile(&self) -> &'static str {
        PUSH_PROFILE
    }

    fn required_scope(&self) -> &'static str {
        PUSH_SCOPE
    }

    async fn handle(
        &self,
        context: ApplicationContext,
        request: UctpEnvelope,
    ) -> Result<UctpEnvelope, ApplicationError> {
        self.command(&context, &request)
    }

    /// Both commands are idempotent, so a replay is answered by running it
    /// again: it finds the same registration and has no further effect.
    async fn replay(
        &self,
        context: ApplicationContext,
        request: UctpEnvelope,
    ) -> Result<UctpEnvelope, ApplicationError> {
        self.command(&context, &request)
    }
}
