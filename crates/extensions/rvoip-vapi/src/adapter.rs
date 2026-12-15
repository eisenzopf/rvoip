//! Staged outbound [`ConnectionAdapter`] implementation for Vapi.

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use chrono::Utc;
use dashmap::DashMap;
use futures::{SinkExt, StreamExt};
use parking_lot::Mutex;
use rvoip_core::adapter::{
    AdapterEvent, AdapterKind, AdapterLifecycleCapabilities, AdapterLifecycleSink,
    AdapterLifecycleSinkSlot, ConnectionAdapter, ConnectionHandle, EndReason,
    ExternalConnectionReference, OriginateRequest, OutboundActivation, RejectReason,
    SignatureHeaders, TransferTarget,
};
use rvoip_core::commands::MuteDirection;
use rvoip_core::connection::{Connection, ConnectionState, Direction, Transport, TransportHandle};
use rvoip_core::error::{Result as RvoipResult, RvoipError};
use rvoip_core::harness::InputSupport;
use rvoip_core::identity::IdentityAssurance;
use rvoip_core::ids::ConnectionId;
use rvoip_core::message::Message;
use rvoip_core::stream::{MediaStream, MediaStreamHandle};
use rvoip_core::{CapabilityDescriptor, NegotiatedCodecs, Orchestrator};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::Message as WebSocketMessage;
use tracing::{warn, Instrument};

use crate::client::{connect_websocket, CreatedCall, VapiHttpClient, VapiSocket};
use crate::config::{VapiApiKey, VapiConfig};
use crate::error::{Result, VapiError};
use crate::events::{VapiEvent, VapiEventEnvelope, VapiOrderedEvent};
use crate::health::VapiMediaHealth;
use crate::media::{AudioFramer, VapiMediaStream};
use crate::types::{
    AddedMessage, VapiCallInfo, VapiCallOptions, VapiCallQuery, VapiCommand, VapiExistingCall,
    VapiMediaDelivery, VapiTerminateOutcome,
};

pub const ADAPTER_EVENT_CAPACITY: usize = 256;
pub const VAPI_CALL_REFERENCE_KIND: &str = "vapi-call-id";

/// Opaque handle placed on the rvoip connection.
pub struct VapiTransportHandle {
    connection_id: ConnectionId,
}

impl VapiTransportHandle {
    pub fn connection_id(&self) -> &ConnectionId {
        &self.connection_id
    }
}

impl fmt::Debug for VapiTransportHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("VapiTransportHandle([redacted])")
    }
}

struct Route {
    connection_id: ConnectionId,
    options: VapiCallOptions,
    existing_call: Option<VapiExistingCall>,
    stream: Arc<VapiMediaStream>,
    cancel: tokio_util::sync::CancellationToken,
    live: AtomicBool,
    active: AtomicBool,
    published: AtomicBool,
    terminal: AtomicBool,
    publication: Mutex<()>,
    activation_started: AtomicBool,
    activation_result:
        watch::Sender<Option<std::result::Result<OutboundActivation, ActivationFailure>>>,
    command_tx: Mutex<Option<mpsc::Sender<String>>>,
    call_id: Mutex<Option<String>>,
    requested_end_reason: Mutex<Option<EndReason>>,
    events: broadcast::Sender<VapiEvent>,
    initial_events: Mutex<Option<broadcast::Receiver<VapiEvent>>>,
    finished: tokio_util::sync::CancellationToken,
    health: crate::health::MediaHealthState,
    /// Ordered mode only: events stamped with their audio position. The
    /// sender lives here so the session loop owns the only producer; the
    /// receiver is taken once by the consumer.
    ordered_events_tx: Mutex<Option<mpsc::Sender<VapiOrderedEvent>>>,
    ordered_events_rx: Mutex<Option<mpsc::Receiver<VapiOrderedEvent>>>,
    /// Set only for a call that opted in to AI activity events; the reader
    /// maps each event in place. Unset, a message costs one load.
    ai_activity: std::sync::OnceLock<crate::activity::AiActivityForward>,
    /// The category of the provider's `endedReason`, recorded by the reader
    /// for the agent supervisor.
    provider_failure: Arc<crate::agent::ProviderFailureSlot>,
}

impl Route {
    fn new(
        connection_id: ConnectionId,
        options: VapiCallOptions,
        existing_call: Option<VapiExistingCall>,
        config: &VapiConfig,
    ) -> Arc<Self> {
        let cancel = tokio_util::sync::CancellationToken::new();
        // M1: this was a literal `1`, which made the inbound catch-up valve
        // structurally inert. The valve gates each extra frame on
        // `incoming_has_capacity()` (`capacity() > 0`), so with a single slot
        // `release = 1 + over_target.min(..)` could never deliver its second
        // frame — measured at 1.8-2.3% effective across two 100-call soaks,
        // 1,831 released against 78,465 blocked.
        //
        // The consequence only shows on an imperfect link: after a downlink
        // stall the queue pins at capacity and every later frame evicts an
        // older one for the rest of the call. Over cellular that cost ~24% of
        // calls up to 1.72s of assistant speech, removed in 20ms slices
        // mid-word.
        //
        // Sized to `max_catchup_frames_per_tick + 1` so the drain can always
        // deliver the frames the valve decides to release.
        let ordered = options.media_delivery == VapiMediaDelivery::Ordered;
        // Ordered mode has no drain clock to size against: the stream queue is
        // an ordinary bounded buffer and backpressure does the rest.
        let incoming_capacity = if ordered {
            config.media_queue_capacity
        } else {
            config.max_catchup_frames_per_tick.saturating_add(1).max(2)
        };
        let stream = VapiMediaStream::new(
            options.audio_format,
            incoming_capacity,
            config.media_queue_capacity,
            cancel.clone(),
            ordered.then_some(config.ordered_media_stall_timeout),
        );
        let (ordered_events_tx, ordered_events_rx) = if ordered {
            let (tx, rx) = mpsc::channel(config.event_queue_capacity);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let (events, initial_events) = broadcast::channel(config.event_queue_capacity);
        let (activation_result, _) = watch::channel(None);
        Arc::new(Self {
            connection_id,
            options,
            existing_call,
            stream,
            cancel,
            live: AtomicBool::new(true),
            active: AtomicBool::new(false),
            published: AtomicBool::new(false),
            terminal: AtomicBool::new(false),
            publication: Mutex::new(()),
            activation_started: AtomicBool::new(false),
            activation_result,
            command_tx: Mutex::new(None),
            call_id: Mutex::new(None),
            requested_end_reason: Mutex::new(None),
            events,
            initial_events: Mutex::new(Some(initial_events)),
            finished: tokio_util::sync::CancellationToken::new(),
            health: crate::health::MediaHealthState::default(),
            ordered_events_tx: Mutex::new(ordered_events_tx),
            ordered_events_rx: Mutex::new(ordered_events_rx),
            ai_activity: std::sync::OnceLock::new(),
            provider_failure: Arc::default(),
        })
    }

    fn activation_receipt(&self) -> RvoipResult<OutboundActivation> {
        let call_id = self.call_id.lock().clone().ok_or(RvoipError::InvalidState(
            "Vapi call activation has no call identifier",
        ))?;
        let reference = ExternalConnectionReference::new(VAPI_CALL_REFERENCE_KIND, call_id)
            .map_err(|_| RvoipError::Adapter("Vapi returned an invalid call identifier".into()))?;
        Ok(OutboundActivation::with_external_reference(reference))
    }

    fn take_event_receiver(&self) -> broadcast::Receiver<VapiEvent> {
        self.initial_events
            .lock()
            .take()
            .unwrap_or_else(|| self.events.subscribe())
    }
}

struct RuntimeEnvironment {
    config: VapiConfig,
    routes: Arc<DashMap<ConnectionId, Arc<Route>>>,
    adapter_events: mpsc::Sender<AdapterEvent>,
    vapi_events: broadcast::Sender<VapiEventEnvelope>,
    lifecycle: AdapterLifecycleSinkSlot,
    orchestrator: Option<Weak<Orchestrator>>,
}

#[derive(Clone, Copy)]
enum ActivationFailure {
    Vapi(VapiError),
    Cancelled,
    EventQueueFull,
}

impl ActivationFailure {
    fn into_rvoip(self, connection_id: &ConnectionId) -> RvoipError {
        match self {
            Self::Vapi(error) => error.into(),
            Self::Cancelled => RvoipError::ConnectionNotFound(connection_id.clone()),
            Self::EventQueueFull => {
                RvoipError::AdmissionRejected("Vapi adapter event queue is full")
            }
        }
    }
}

/// An outbound-only Vapi interop adapter.
pub struct VapiAdapter {
    config: VapiConfig,
    http: VapiHttpClient,
    routes: Arc<DashMap<ConnectionId, Arc<Route>>>,
    adapter_events_tx: mpsc::Sender<AdapterEvent>,
    adapter_events_rx: StdMutex<Option<mpsc::Receiver<AdapterEvent>>>,
    vapi_events: broadcast::Sender<VapiEventEnvelope>,
    lifecycle: AdapterLifecycleSinkSlot,
    orchestrator: StdMutex<Option<Weak<Orchestrator>>>,
    /// Set by [`VapiAdapter::begin_drain`]; new calls are refused afterwards.
    draining: AtomicBool,
}

impl VapiAdapter {
    pub fn new(config: VapiConfig) -> Result<Arc<Self>> {
        config.validate()?;
        let http = VapiHttpClient::new(&config)?;
        let (adapter_events_tx, adapter_events_rx) = mpsc::channel(ADAPTER_EVENT_CAPACITY);
        let (vapi_events, _) = broadcast::channel(config.event_queue_capacity);
        Ok(Arc::new(Self {
            config,
            http,
            routes: Arc::new(DashMap::new()),
            adapter_events_tx,
            adapter_events_rx: StdMutex::new(Some(adapter_events_rx)),
            vapi_events,
            lifecycle: AdapterLifecycleSinkSlot::default(),
            orchestrator: StdMutex::new(None),
            draining: AtomicBool::new(false),
        }))
    }

    /// Stop admitting new calls. Returns `true` for the call that started
    /// the drain. A call whose route was being prepared re-checks after it
    /// publishes the route, so it is either refused or seen by a following
    /// [`Self::drain`].
    pub fn begin_drain(&self) -> bool {
        !self.draining.swap(true, Ordering::SeqCst)
    }

    /// Whether [`Self::begin_drain`] has run.
    #[must_use]
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }

    /// Number of calls this adapter still holds (prepared or live).
    #[must_use]
    pub fn call_count(&self) -> usize {
        self.routes.len()
    }

    /// Refuse new calls and end every prepared or live call, all at once,
    /// within one budget. Each live call gets the configured graceful
    /// shutdown, bounded by `timeout` overall. Errors when the budget runs
    /// out or a call is still held afterwards.
    pub async fn drain(self: &Arc<Self>, timeout: Duration) -> RvoipResult<()> {
        self.begin_drain();
        let deadline = tokio::time::Instant::now() + timeout;
        let connection_ids = self
            .routes
            .iter()
            .map(|entry| entry.key().clone())
            .collect::<Vec<_>>();
        let mut tasks = tokio::task::JoinSet::new();
        for connection_id in connection_ids {
            let adapter = Arc::clone(self);
            tasks.spawn(async move {
                match adapter.terminate(connection_id, EndReason::Cancelled).await {
                    // Ended on its own in the meantime.
                    Err(RvoipError::ConnectionNotFound(_)) => Ok(()),
                    other => other,
                }
            });
        }
        // Let every terminate finish before reporting the first failure, so
        // one failed call never leaves the others running.
        let joined = tokio::time::timeout_at(deadline, async {
            let mut first_error = None;
            while let Some(result) = tasks.join_next().await {
                let outcome = result
                    .map_err(|error| {
                        RvoipError::Adapter(format!("Vapi drain task failed: {error}"))
                    })
                    .and_then(|ended| ended);
                if let Err(error) = outcome {
                    first_error.get_or_insert(error);
                }
            }
            first_error.map_or(Ok(()), Err)
        })
        .await;
        match joined {
            Ok(result) => result?,
            Err(_) => {
                tasks.abort_all();
                return Err(RvoipError::Adapter("Vapi drain deadline expired".into()));
            }
        }
        // A route task removes its route as it finishes; allow it to land.
        while !self.routes.is_empty() {
            if tokio::time::Instant::now() >= deadline {
                return Err(RvoipError::InvalidState("Vapi drain retained calls"));
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Ok(())
    }

    /// Live media health for one call.
    ///
    /// A TCP-to-RTP bridge fails in ways that report success: a queue that
    /// fills becomes permanent delay, and a burst larger than the buffer
    /// truncates an utterance rather than delaying it. Neither raises an
    /// error. This is the counter set that makes those visible.
    pub fn media_health(&self, connection_id: &ConnectionId) -> Option<VapiMediaHealth> {
        let route = self.routes.get(connection_id)?;
        let frame_ms = u64::from(route.options.audio_format.frame_ms());
        Some(route.health.snapshot(frame_ms))
    }

    pub fn subscribe_vapi_events(&self) -> broadcast::Receiver<VapiEventEnvelope> {
        self.vapi_events.subscribe()
    }

    pub fn subscribe_call_events(
        &self,
        connection_id: &ConnectionId,
    ) -> RvoipResult<broadcast::Receiver<VapiEvent>> {
        self.routes
            .get(connection_id)
            .map(|route| route.take_event_receiver())
            .ok_or_else(|| RvoipError::ConnectionNotFound(connection_id.clone()))
    }

    /// Take the exclusive ordered event stream of a call that uses
    /// [`VapiMediaDelivery::Ordered`].
    ///
    /// Each [`VapiOrderedEvent`] carries the number of audio bytes forwarded
    /// before it. Events are queued from the moment the route exists, so a
    /// greeting's events are not missed; the queue holds
    /// [`VapiConfig::event_queue_capacity`] events and a consumer that falls
    /// that far behind fails the call instead of losing an event. Dropping
    /// the receiver stops ordered publication only. The receiver closes when
    /// the call ends. Fails for a paced call or a second take.
    pub fn take_ordered_events(
        &self,
        connection_id: &ConnectionId,
    ) -> Result<mpsc::Receiver<VapiOrderedEvent>> {
        let route = self
            .routes
            .get(connection_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or(VapiError::NotActive)?;
        let receiver = route.ordered_events_rx.lock().take();
        receiver.ok_or(VapiError::InvalidCallOptions(
            "the call does not use ordered media delivery or its events were already taken",
        ))
    }

    /// Map this call's speech, transcript and tool-call messages to core AI
    /// activity events from now on. Set once, before the bridge.
    pub(crate) fn forward_ai_activity(
        &self,
        connection_id: &ConnectionId,
        orchestrator: Weak<Orchestrator>,
        caller: ConnectionId,
    ) -> RvoipResult<()> {
        let route = self
            .routes
            .get(connection_id)
            .ok_or_else(|| RvoipError::ConnectionNotFound(connection_id.clone()))?;
        route
            .ai_activity
            .set(crate::activity::AiActivityForward::new(
                orchestrator,
                caller,
            ))
            .map_err(|_| RvoipError::InvalidState("Vapi AI activity is already forwarded"))
    }

    /// Where this call's reader records the category of the provider's
    /// `endedReason`.
    pub(crate) fn provider_failure_slot(
        &self,
        connection_id: &ConnectionId,
    ) -> RvoipResult<Arc<crate::agent::ProviderFailureSlot>> {
        self.routes
            .get(connection_id)
            .map(|route| Arc::clone(&route.provider_failure))
            .ok_or_else(|| RvoipError::ConnectionNotFound(connection_id.clone()))
    }

    pub(crate) fn call_event_sender(
        &self,
        connection_id: &ConnectionId,
    ) -> RvoipResult<broadcast::Sender<VapiEvent>> {
        self.routes
            .get(connection_id)
            .map(|route| route.events.clone())
            .ok_or_else(|| RvoipError::ConnectionNotFound(connection_id.clone()))
    }

    pub async fn say(
        &self,
        connection_id: &ConnectionId,
        content: impl Into<String>,
        end_call_after_spoken: bool,
        interrupt_assistant: bool,
    ) -> Result<()> {
        let content = content.into();
        if content.trim().is_empty() {
            return Err(VapiError::InvalidCallOptions(
                "say content must not be empty",
            ));
        }
        self.send_command(
            connection_id,
            VapiCommand::Say {
                content,
                end_call_after_spoken,
                interrupt_assistant_enabled: interrupt_assistant,
            },
        )
        .await
    }

    pub async fn add_message(
        &self,
        connection_id: &ConnectionId,
        role: impl Into<String>,
        content: impl Into<String>,
        trigger_response: bool,
    ) -> Result<()> {
        let role = role.into();
        let content = content.into();
        if !matches!(role.as_str(), "user" | "assistant" | "system") || content.trim().is_empty() {
            return Err(VapiError::InvalidCallOptions(
                "the added message role or content is invalid",
            ));
        }
        self.send_command(
            connection_id,
            VapiCommand::AddMessage {
                message: AddedMessage { role, content },
                trigger_response_enabled: trigger_response,
            },
        )
        .await
    }

    pub async fn mute_assistant(&self, connection_id: &ConnectionId) -> Result<()> {
        self.send_control(connection_id, "mute-assistant").await
    }

    pub async fn unmute_assistant(&self, connection_id: &ConnectionId) -> Result<()> {
        self.send_control(connection_id, "unmute-assistant").await
    }

    /// Whether Vapi call creation can be made idempotent with a
    /// caller-supplied key. Always `false`: Vapi's `POST /call` documents no
    /// idempotency mechanism, so a key set with
    /// [`VapiCallOptions::with_operation_key`] makes creation fail with
    /// [`VapiError::IdempotencyUnsupported`] before any request.
    pub fn supports_idempotent_create(&self) -> bool {
        false
    }

    /// Look up an existing Vapi call by its provider reference
    /// (`GET /call/{id}`) with the adapter's credential. Never creates a call.
    ///
    /// Use it to reconcile a call whose creation outcome is uncertain, then
    /// re-attach it with [`VapiCallInfo::existing_call`] and
    /// [`VapiAdapter::attach_existing_agent`], or end it with
    /// [`VapiAdapter::terminate_call`].
    pub async fn get_call(&self, reference: &ExternalConnectionReference) -> Result<VapiCallInfo> {
        self.http.get_call(&self.config, reference).await
    }

    /// [`Self::get_call`] with a tenant credential instead of the adapter's.
    pub async fn get_call_with_api_key(
        &self,
        reference: &ExternalConnectionReference,
        api_key: &VapiApiKey,
    ) -> Result<VapiCallInfo> {
        let config = self.config_with_key(api_key);
        self.http.get_call(&config, reference).await
    }

    /// List Vapi calls (`GET /call`) with the adapter's credential. Never
    /// creates a call.
    ///
    /// A plain query helper: filter by assistant, creation window and limit
    /// on Vapi's side, and by a metadata marker on the returned page. Vapi
    /// has no idempotent create, so a listed call cannot be proven to be the
    /// one an interrupted create made; treat any match as probable. Recover a
    /// match with [`VapiCallInfo::existing_call`] or end it with
    /// [`VapiAdapter::terminate_call`].
    pub async fn list_calls(&self, query: &VapiCallQuery) -> Result<Vec<VapiCallInfo>> {
        self.http.list_calls(&self.config, query).await
    }

    /// [`Self::list_calls`] with a tenant credential instead of the adapter's.
    pub async fn list_calls_with_api_key(
        &self,
        query: &VapiCallQuery,
        api_key: &VapiApiKey,
    ) -> Result<Vec<VapiCallInfo>> {
        let config = self.config_with_key(api_key);
        self.http.list_calls(&config, query).await
    }

    /// End an existing Vapi call, including one this process did not create
    /// or no longer tracks.
    ///
    /// Looks the call up first: an ended call returns
    /// [`VapiTerminateOutcome::AlreadyEnded`] without sending anything.
    /// Otherwise it sends Vapi's `end-call` command to the call's control
    /// URL. A call created by an assistant with live control disabled has no
    /// control URL and returns [`VapiError::CallControlUnavailable`]. For a
    /// call attached in this process, prefer [`crate::VapiAgentCall::end`],
    /// which also tears down the rvoip side.
    pub async fn terminate_call(
        &self,
        reference: &ExternalConnectionReference,
    ) -> Result<VapiTerminateOutcome> {
        self.http.end_call(&self.config, reference).await
    }

    /// [`Self::terminate_call`] with a tenant credential for the lookup.
    pub async fn terminate_call_with_api_key(
        &self,
        reference: &ExternalConnectionReference,
        api_key: &VapiApiKey,
    ) -> Result<VapiTerminateOutcome> {
        let config = self.config_with_key(api_key);
        self.http.end_call(&config, reference).await
    }

    fn config_with_key(&self, api_key: &VapiApiKey) -> VapiConfig {
        let mut config = self.config.clone();
        config.api_key = Some(api_key.clone());
        config
    }

    async fn send_control(
        &self,
        connection_id: &ConnectionId,
        control: &'static str,
    ) -> Result<()> {
        self.send_command(connection_id, VapiCommand::Control { control })
            .await
    }

    async fn send_command(&self, connection_id: &ConnectionId, command: VapiCommand) -> Result<()> {
        let route = self
            .routes
            .get(connection_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or(VapiError::NotActive)?;
        if !route.active.load(Ordering::Acquire) || !route.live.load(Ordering::Acquire) {
            return Err(VapiError::NotActive);
        }
        let serialized =
            serde_json::to_string(&command).map_err(|_| VapiError::ControlQueueUnavailable)?;
        if serialized.len() > self.config.max_message_bytes {
            return Err(VapiError::ControlMessageTooLarge);
        }
        let sender = route
            .command_tx
            .lock()
            .clone()
            .ok_or(VapiError::NotActive)?;
        sender
            .try_send(serialized)
            .map_err(|_| VapiError::ControlQueueUnavailable)
    }

    fn runtime_environment(&self) -> RuntimeEnvironment {
        RuntimeEnvironment {
            config: self.config.clone(),
            routes: Arc::clone(&self.routes),
            adapter_events: self.adapter_events_tx.clone(),
            vapi_events: self.vapi_events.clone(),
            lifecycle: self.lifecycle.clone(),
            orchestrator: self
                .orchestrator
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone(),
        }
    }

    pub(crate) fn bind_orchestrator(&self, orchestrator: &Arc<Orchestrator>) -> RvoipResult<()> {
        let mut current = self
            .orchestrator
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = current.as_ref().and_then(Weak::upgrade) {
            if !Arc::ptr_eq(&existing, orchestrator) {
                return Err(RvoipError::InvalidState(
                    "Vapi adapter is already bound to another orchestrator",
                ));
            }
        }
        *current = Some(Arc::downgrade(orchestrator));
        Ok(())
    }

    async fn activate_route(&self, route: Arc<Route>) -> RvoipResult<OutboundActivation> {
        let mut activation_result = route.activation_result.subscribe();
        if route
            .activation_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let mut environment = self.runtime_environment();
            if let Some(key) = route
                .existing_call
                .as_ref()
                .and_then(|call| call.api_key.as_ref())
                .or(route.options.api_key.as_ref())
            {
                environment.config.api_key = Some(key.clone());
            }
            let http = self.http.clone();
            let worker_route = Arc::clone(&route);
            tokio::spawn(async move {
                let result =
                    activate_route_worker(&environment, &http, Arc::clone(&worker_route)).await;
                worker_route.activation_result.send_replace(Some(result));
            });
        }
        loop {
            if let Some(result) = activation_result.borrow().clone() {
                return result.map_err(|failure| failure.into_rvoip(&route.connection_id));
            }
            activation_result.changed().await.map_err(|_| {
                RvoipError::InvalidState("Vapi activation owner stopped unexpectedly")
            })?;
        }
    }

    async fn terminate(&self, connection_id: ConnectionId, reason: EndReason) -> RvoipResult<()> {
        let route = self
            .routes
            .get(&connection_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| RvoipError::ConnectionNotFound(connection_id.clone()))?;
        *route.requested_end_reason.lock() = Some(reason.clone());
        route.cancel.cancel();

        if !route.active.load(Ordering::Acquire) {
            finish_route(
                &self.runtime_environment(),
                Arc::clone(&route),
                SessionOutcome::Local(reason),
            )
            .await;
            return Ok(());
        }
        if tokio::time::timeout(
            self.config.graceful_shutdown_timeout,
            route.finished.cancelled(),
        )
        .await
        .is_err()
        {
            let route = self
                .routes
                .get(&connection_id)
                .map(|entry| Arc::clone(entry.value()));
            if let Some(route) = route {
                finish_route(
                    &self.runtime_environment(),
                    route,
                    SessionOutcome::Local(reason),
                )
                .await;
            }
        }
        Ok(())
    }
}

#[async_trait]
impl ConnectionAdapter for VapiAdapter {
    fn transport(&self) -> Transport {
        Transport::Vapi
    }

    fn kind(&self) -> AdapterKind {
        AdapterKind::Interop
    }

    fn lifecycle_capabilities(&self) -> AdapterLifecycleCapabilities {
        AdapterLifecycleCapabilities {
            authoritative_liveness: true,
            atomic_inbound_handoff: true,
            terminal_fallback: true,
            staged_outbound_activation: true,
        }
    }

    fn install_lifecycle_sink(&self, sink: Arc<dyn AdapterLifecycleSink>) -> RvoipResult<()> {
        self.lifecycle
            .install(sink)
            .map_err(|_| RvoipError::InvalidState("Vapi lifecycle sink already installed"))
    }

    fn is_connection_live(&self, connection_id: &ConnectionId) -> bool {
        self.routes
            .get(connection_id)
            .is_some_and(|route| route.live.load(Ordering::Acquire))
    }

    async fn originate(&self, request: OriginateRequest) -> RvoipResult<ConnectionHandle> {
        if self.is_draining() {
            return Err(RvoipError::AdmissionRejected("Vapi adapter is draining"));
        }
        if request.direction != Direction::Outbound {
            return Err(RvoipError::AdmissionRejected(
                "Vapi originate requires outbound direction",
            ));
        }
        let existing_call = request.context.downcast_arc::<VapiExistingCall>();
        let options = if let Some(existing) = &existing_call {
            if !self.config.permits_websocket_url(&existing.websocket_url) {
                return Err(RvoipError::AdmissionRejected(
                    "existing Vapi call requires an allowed secure transport",
                ));
            }
            Arc::new(existing.options.clone())
        } else {
            request.context.downcast_arc::<VapiCallOptions>().ok_or(
                RvoipError::AdmissionRejected(
                    "Vapi originate requires call options or an existing-call context",
                ),
            )?
        };
        options.validate().map_err(RvoipError::from)?;

        let connection_id = ConnectionId::new();
        let route = Route::new(
            connection_id.clone(),
            options.as_ref().clone(),
            existing_call.as_deref().cloned(),
            &self.config,
        );
        let codec = options.audio_format.codec();
        let connection = Connection {
            id: connection_id.clone(),
            session_id: request.session_id,
            participant_id: request.participant_id,
            transport: Transport::Vapi,
            direction: Direction::Outbound,
            state: ConnectionState::Connecting,
            capabilities: options.audio_format.capabilities(),
            negotiated_codecs: NegotiatedCodecs {
                audio: Some(codec),
                video: None,
            },
            streams: vec![MediaStreamHandle::new(
                Arc::clone(&route.stream) as Arc<dyn MediaStream>
            )],
            messaging_enabled: false,
            transport_handle: TransportHandle(Arc::new(VapiTransportHandle {
                connection_id: connection_id.clone(),
            })),
            opened_at: Utc::now(),
            closed_at: None,
        };
        if self.routes.insert(connection_id, route).is_some() {
            return Err(RvoipError::AdmissionRejected(
                "Vapi provisional connection ID collided",
            ));
        }
        // A drain sets its flag before it lists routes, and this call
        // published its route before reading the flag; the map's shard lock
        // orders the two, so either the drain sees this route or this call
        // sees the flag and withdraws it. No lock on the call path.
        if self.draining.load(Ordering::SeqCst) {
            self.routes.remove(&connection.id);
            return Err(RvoipError::AdmissionRejected("Vapi adapter is draining"));
        }
        Ok(ConnectionHandle::new(connection))
    }

    async fn activate_outbound(&self, connection_id: ConnectionId) -> RvoipResult<()> {
        self.activate_outbound_with_receipt(connection_id)
            .await
            .map(|_| ())
    }

    async fn activate_outbound_with_receipt(
        &self,
        connection_id: ConnectionId,
    ) -> RvoipResult<OutboundActivation> {
        let route = self
            .routes
            .get(&connection_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| RvoipError::ConnectionNotFound(connection_id))?;
        self.activate_route(route).await
    }

    async fn accept(&self, connection_id: ConnectionId) -> RvoipResult<()> {
        if self.is_connection_live(&connection_id) {
            Ok(())
        } else {
            Err(RvoipError::ConnectionNotFound(connection_id))
        }
    }

    async fn reject(&self, connection_id: ConnectionId, _reason: RejectReason) -> RvoipResult<()> {
        self.terminate(connection_id, EndReason::Cancelled).await
    }

    async fn end(&self, connection_id: ConnectionId, reason: EndReason) -> RvoipResult<()> {
        self.terminate(connection_id, reason).await
    }

    async fn hold(&self, _connection_id: ConnectionId) -> RvoipResult<()> {
        Err(RvoipError::NotImplemented(
            "Vapi transport hold is not supported",
        ))
    }

    async fn resume(&self, _connection_id: ConnectionId) -> RvoipResult<()> {
        Err(RvoipError::NotImplemented(
            "Vapi transport resume is not supported",
        ))
    }

    async fn transfer(
        &self,
        _connection_id: ConnectionId,
        _target: TransferTarget,
    ) -> RvoipResult<()> {
        Err(RvoipError::NotImplemented(
            "Vapi transport transfer remains owned by rvoip",
        ))
    }

    async fn streams(&self, connection_id: ConnectionId) -> RvoipResult<Vec<Arc<dyn MediaStream>>> {
        let route = self
            .routes
            .get(&connection_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| RvoipError::ConnectionNotFound(connection_id.clone()))?;
        if !route.active.load(Ordering::Acquire) || !route.live.load(Ordering::Acquire) {
            return Ok(Vec::new());
        }
        Ok(vec![Arc::clone(&route.stream) as Arc<dyn MediaStream>])
    }

    async fn send_message(
        &self,
        _connection_id: ConnectionId,
        _message: Message,
    ) -> RvoipResult<()> {
        Err(RvoipError::NotImplemented(
            "use VapiAdapter::add_message for Vapi context injection",
        ))
    }

    async fn send_dtmf(
        &self,
        _connection_id: ConnectionId,
        _digits: &str,
        _duration_ms: u32,
    ) -> RvoipResult<()> {
        Err(RvoipError::NotImplemented(
            "Vapi WebSocket transport has no DTMF input message",
        ))
    }

    /// Always `Unsupported`: the Vapi WebSocket transport has no message that
    /// carries a caller's keypress, and this adapter does not imitate one by
    /// adding text to the conversation.
    fn dtmf_input_support(&self, _connection_id: &ConnectionId) -> InputSupport {
        InputSupport::Unsupported
    }

    async fn renegotiate_media(
        &self,
        _connection_id: ConnectionId,
        _capabilities: CapabilityDescriptor,
    ) -> RvoipResult<NegotiatedCodecs> {
        Err(RvoipError::NotImplemented(
            "Vapi raw-audio format is fixed for the call lifetime",
        ))
    }

    async fn mute(&self, connection_id: ConnectionId, direction: MuteDirection) -> RvoipResult<()> {
        match direction {
            MuteDirection::Send | MuteDirection::Both => {
                return Err(RvoipError::NotImplemented(
                    "Vapi customer-input mute is not a documented WebSocket control",
                ));
            }
            MuteDirection::Receive => self.send_control(&connection_id, "mute-assistant").await?,
        }
        Ok(())
    }

    async fn unmute(
        &self,
        connection_id: ConnectionId,
        direction: MuteDirection,
    ) -> RvoipResult<()> {
        match direction {
            MuteDirection::Send | MuteDirection::Both => {
                return Err(RvoipError::NotImplemented(
                    "Vapi customer-input unmute is not a documented WebSocket control",
                ));
            }
            MuteDirection::Receive => {
                self.send_control(&connection_id, "unmute-assistant")
                    .await?
            }
        }
        Ok(())
    }

    fn subscribe_events(&self) -> mpsc::Receiver<AdapterEvent> {
        match self
            .adapter_events_rx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            Some(receiver) => receiver,
            None => {
                warn!("VapiAdapter::subscribe_events called more than once");
                mpsc::channel(1).1
            }
        }
    }

    fn capabilities(&self) -> CapabilityDescriptor {
        CapabilityDescriptor {
            audio_codecs: vec![
                crate::types::VapiAudioFormat::MuLaw8Khz.codec(),
                crate::types::VapiAudioFormat::PcmS16Le16Khz.codec(),
            ],
            max_streams_per_connection: 1,
            ..CapabilityDescriptor::default()
        }
    }

    async fn verify_request_signature(
        &self,
        _connection_id: ConnectionId,
        _signature: SignatureHeaders,
    ) -> RvoipResult<IdentityAssurance> {
        Ok(IdentityAssurance::Anonymous)
    }
}

enum SessionOutcome {
    Local(EndReason),
    RemoteEnded,
    RemoteClosed,
    Failed(&'static str),
}

async fn activate_route_worker(
    environment: &RuntimeEnvironment,
    http: &VapiHttpClient,
    route: Arc<Route>,
) -> std::result::Result<OutboundActivation, ActivationFailure> {
    if route.cancel.is_cancelled() || !route.live.load(Ordering::Acquire) {
        return Err(ActivationFailure::Cancelled);
    }

    // This request deliberately lives in a detached worker. Cancellation of
    // the caller awaiting `activate_outbound` cannot abandon an ambiguous
    // POST that may already have created a billable remote call.
    let created_result = if let Some(existing) = &route.existing_call {
        // Never POST for a handoff, including failure/cancellation/recovery.
        Ok(CreatedCall {
            id: existing.call_id.clone(),
            websocket_url: existing.websocket_url.clone(),
        })
    } else {
        http.create_call(&environment.config, &route.options).await
    };
    let created = match created_result {
        Ok(created) => created,
        Err(error) => {
            metrics::counter!("rvoip_vapi_setup_failures_total", "stage" => "call_creation")
                .increment(1);
            return Err(ActivationFailure::Vapi(error));
        }
    };
    *route.call_id.lock() = Some(created.id);
    let receipt = match route.activation_receipt() {
        Ok(receipt) => receipt,
        Err(_) => {
            metrics::counter!("rvoip_vapi_setup_failures_total", "stage" => "call_response")
                .increment(1);
            cleanup_created_call(environment.config.clone(), created.websocket_url).await;
            return Err(ActivationFailure::Vapi(VapiError::InvalidResponse(
                "the call ID was invalid",
            )));
        }
    };

    if route.cancel.is_cancelled() || !route.live.load(Ordering::Acquire) {
        cleanup_created_call(environment.config.clone(), created.websocket_url).await;
        return Err(ActivationFailure::Cancelled);
    }

    let mut socket = match connect_websocket(&environment.config, &created.websocket_url).await {
        Ok(socket) => socket,
        Err(error) => {
            metrics::counter!("rvoip_vapi_setup_failures_total", "stage" => "websocket")
                .increment(1);
            let cleanup_config = environment.config.clone();
            let cleanup_url = created.websocket_url;
            tokio::spawn(async move {
                cleanup_created_call(cleanup_config, cleanup_url).await;
            });
            return Err(ActivationFailure::Vapi(error));
        }
    };
    if route.cancel.is_cancelled() || !route.live.load(Ordering::Acquire) {
        close_vapi_socket(&environment.config, &mut socket).await;
        return Err(ActivationFailure::Cancelled);
    }

    let outgoing = match route.stream.take_outgoing_receiver() {
        Ok(outgoing) => outgoing,
        Err(error) => {
            metrics::counter!("rvoip_vapi_setup_failures_total", "stage" => "media").increment(1);
            close_vapi_socket(&environment.config, &mut socket).await;
            return Err(ActivationFailure::Vapi(error));
        }
    };
    let (command_tx, command_rx) = mpsc::channel(environment.config.control_queue_capacity);
    *route.command_tx.lock() = Some(command_tx);
    route.active.store(true, Ordering::Release);
    route.stream.activate();

    if route.cancel.is_cancelled() || !route.live.load(Ordering::Acquire) {
        route.active.store(false, Ordering::Release);
        route.stream.deactivate();
        route.command_tx.lock().take();
        close_vapi_socket(&environment.config, &mut socket).await;
        let reason = route
            .requested_end_reason
            .lock()
            .clone()
            .unwrap_or(EndReason::Cancelled);
        finish_route(
            environment,
            Arc::clone(&route),
            SessionOutcome::Local(reason),
        )
        .await;
        return Err(ActivationFailure::Cancelled);
    }
    // Serialize publication against terminal teardown. This guarantees that a
    // terminal event can neither overtake `Connected` nor disappear in the
    // interval between queue admission and the published flag becoming visible.
    let publication = {
        let _publication = route.publication.lock();
        if route.cancel.is_cancelled()
            || !route.live.load(Ordering::Acquire)
            || route.terminal.load(Ordering::Acquire)
        {
            Err(ActivationFailure::Cancelled)
        } else {
            route.published.store(true, Ordering::Release);
            if environment
                .adapter_events
                .try_send(AdapterEvent::Connected {
                    connection_id: route.connection_id.clone(),
                })
                .is_err()
            {
                route.published.store(false, Ordering::Release);
                Err(ActivationFailure::EventQueueFull)
            } else {
                Ok(())
            }
        }
    };
    if let Err(failure) = publication {
        if matches!(failure, ActivationFailure::EventQueueFull) {
            metrics::counter!("rvoip_vapi_setup_failures_total", "stage" => "publication")
                .increment(1);
        }
        route.active.store(false, Ordering::Release);
        route.stream.deactivate();
        route.command_tx.lock().take();
        close_vapi_socket(&environment.config, &mut socket).await;
        let reason = route
            .requested_end_reason
            .lock()
            .clone()
            .unwrap_or(EndReason::Cancelled);
        finish_route(
            environment,
            Arc::clone(&route),
            SessionOutcome::Local(reason),
        )
        .await;
        return Err(failure);
    }
    if route.cancel.is_cancelled()
        || !route.live.load(Ordering::Acquire)
        || route.terminal.load(Ordering::Acquire)
    {
        close_vapi_socket(&environment.config, &mut socket).await;
        let reason = route
            .requested_end_reason
            .lock()
            .clone()
            .unwrap_or(EndReason::Cancelled);
        finish_route(
            environment,
            Arc::clone(&route),
            SessionOutcome::Local(reason),
        )
        .await;
        return Err(ActivationFailure::Cancelled);
    }

    let runtime_environment = RuntimeEnvironment {
        config: environment.config.clone(),
        routes: Arc::clone(&environment.routes),
        adapter_events: environment.adapter_events.clone(),
        vapi_events: environment.vapi_events.clone(),
        lifecycle: environment.lifecycle.clone(),
        orchestrator: environment.orchestrator.clone(),
    };
    let task_route = Arc::clone(&route);
    // M4: every media log line inside this task — the overflow warnings, the
    // underrun counters, the end-of-session health snapshot — is otherwise
    // unattributable. At any concurrency an operator can see that *a* call lost
    // 1.7s of assistant audio but not which one, and cannot join it to a CDR, a
    // recording, or a customer complaint. One span stamps all of them.
    let session_span = tracing::info_span!(
        "vapi_session",
        connection_id = %route.connection_id
    );
    tokio::spawn(
        async move {
            let outcome = run_websocket_session(
                &runtime_environment.config,
                &runtime_environment.vapi_events,
                runtime_environment.orchestrator.as_ref(),
                &task_route,
                socket,
                outgoing,
                command_rx,
            )
            .await;
            finish_route(&runtime_environment, task_route, outcome).await;
        }
        .instrument(session_span),
    );
    Ok(receipt)
}

async fn cleanup_created_call(config: VapiConfig, websocket_url: url::Url) {
    if let Ok(mut socket) = connect_websocket(&config, &websocket_url).await {
        close_vapi_socket(&config, &mut socket).await;
    }
}

async fn close_vapi_socket(config: &VapiConfig, socket: &mut VapiSocket) {
    let shutdown = async {
        let _ = socket
            .send(WebSocketMessage::Text(r#"{"type":"end-call"}"#.into()))
            .await;
        let _ = socket.close(None).await;
    };
    let _ = tokio::time::timeout(config.graceful_shutdown_timeout, shutdown).await;
}

fn requested_local_outcome(route: &Route) -> SessionOutcome {
    SessionOutcome::Local(
        route
            .requested_end_reason
            .lock()
            .clone()
            .unwrap_or(EndReason::Normal),
    )
}

/// What the session loop hands the writer task.
enum WriteRequest {
    Peer(rvoip_core::peer_media::PeerMediaFrame),
    Media(WebSocketMessage),
    Control(WebSocketMessage),
}

/// Why the writer stopped.
#[derive(Clone, Copy)]
enum WriterFault {
    MediaStalled,
    ControlFailed,
    Failed,
}

impl WriterFault {
    fn detail(self) -> &'static str {
        match self {
            Self::MediaStalled => "Vapi WebSocket audio writes stalled",
            Self::ControlFailed => "Vapi WebSocket control write failed",
            Self::Failed => "Vapi WebSocket write failed",
        }
    }
}

/// Classify transport failures without formatting provider bodies, URLs or
/// underlying error messages, which can contain credentials.
fn websocket_write_error_class(error: &tokio_tungstenite::tungstenite::Error) -> &'static str {
    use std::io::ErrorKind;
    use tokio_tungstenite::tungstenite::Error;
    match error {
        Error::ConnectionClosed | Error::AlreadyClosed => "closed",
        Error::Io(error) => match error.kind() {
            ErrorKind::ConnectionReset => "connection-reset",
            ErrorKind::ConnectionAborted => "connection-aborted",
            ErrorKind::BrokenPipe => "broken-pipe",
            ErrorKind::TimedOut => "io-timeout",
            ErrorKind::WouldBlock => "would-block",
            _ => "io",
        },
        Error::Protocol(_) => "protocol",
        Error::Capacity(_) => "capacity",
        Error::Tls(_) => "tls",
        _ => "other",
    }
}

#[cfg(test)]
mod ai_activity_default_tests {
    use super::*;
    use crate::types::VapiAssistant;

    /// A call that did not opt in gets no AI activity forwarder and no extra
    /// event receiver, and publishing its events is unchanged.
    #[test]
    fn a_call_without_opt_in_has_no_forwarder_or_extra_receiver() {
        let config = VapiConfig::new(VapiApiKey::new("test-key").expect("key"));
        let options = VapiCallOptions::new(VapiAssistant::saved("assistant"));
        assert!(!options.ai_activity_events());
        let route = Route::new(ConnectionId::new(), options, None, &config);
        assert!(route.ai_activity.get().is_none());
        // Only the receiver held for the application's first subscribe.
        assert_eq!(route.events.receiver_count(), 1);
        let (global, _global_rx) = broadcast::channel(4);
        publish_vapi_event(
            &global,
            &route,
            VapiEvent::parse(r#"{"type":"speech-update","status":"started","role":"user"}"#),
        );
        assert_eq!(route.events.receiver_count(), 1);
        assert!(route.ai_activity.get().is_none());
    }

    /// With nobody subscribed to the adapter-wide stream, an event is not
    /// copied onto it.
    #[test]
    fn the_adapter_wide_stream_is_skipped_without_subscribers() {
        let (global, receiver) = broadcast::channel::<VapiEventEnvelope>(4);
        drop(receiver);
        let event = VapiEvent::parse(r#"{"type":"speech-update","status":"started"}"#);
        assert!(!publish_global_vapi_event(
            &global,
            &ConnectionId::new(),
            &event
        ));
        let mut receiver = global.subscribe();
        assert!(publish_global_vapi_event(
            &global,
            &ConnectionId::new(),
            &event
        ));
        assert!(receiver.try_recv().is_ok());
    }

    /// The reader records the category of a terminal `endedReason` on the
    /// route; the latest one wins and other events leave it alone.
    #[test]
    fn the_reader_records_the_provider_failure_on_the_route() {
        let config = VapiConfig::new(VapiApiKey::new("test-key").expect("key"));
        let options = VapiCallOptions::new(VapiAssistant::saved("assistant"));
        let route = Route::new(ConnectionId::new(), options, None, &config);
        let (global, _receiver) = broadcast::channel(4);
        assert_eq!(route.provider_failure.get(), None);
        publish_vapi_event(
            &global,
            &route,
            VapiEvent::parse(r#"{"type":"status-update","status":"in-progress"}"#),
        );
        assert_eq!(route.provider_failure.get(), None);
        publish_vapi_event(
            &global,
            &route,
            VapiEvent::parse(
                r#"{"type":"status-update","status":"ended","endedReason":"silence-timed-out"}"#,
            ),
        );
        assert_eq!(
            route.provider_failure.get(),
            Some(crate::VapiAgentFailure::Timeout)
        );
        publish_vapi_event(
            &global,
            &route,
            VapiEvent::parse(
                r#"{"type":"end-of-call-report","endedReason":"pipeline-error-openai-llm-failed"}"#,
            ),
        );
        assert_eq!(
            route.provider_failure.get(),
            Some(crate::VapiAgentFailure::ProviderError)
        );
    }
}

#[cfg(test)]
mod writer_diagnostics_tests {
    use super::websocket_write_error_class;
    use std::io::{Error as IoError, ErrorKind};
    use tokio_tungstenite::tungstenite::{error::ProtocolError, Error};

    #[test]
    fn write_errors_are_distinguishable_without_exposing_underlying_details() {
        for (kind, expected) in [
            (ErrorKind::ConnectionReset, "connection-reset"),
            (ErrorKind::BrokenPipe, "broken-pipe"),
            (ErrorKind::TimedOut, "io-timeout"),
            (ErrorKind::Other, "io"),
        ] {
            let error = Error::Io(IoError::new(kind, "private-provider-url-and-credential"));
            assert_eq!(websocket_write_error_class(&error), expected);
        }
        assert_eq!(websocket_write_error_class(&Error::AlreadyClosed), "closed");
        assert_eq!(
            websocket_write_error_class(&Error::ConnectionClosed),
            "closed"
        );
        assert_eq!(
            websocket_write_error_class(&Error::Protocol(
                ProtocolError::ResetWithoutClosingHandshake
            )),
            "protocol"
        );
    }
}

/// Owns the socket's sink half so a slow write cannot park the session loop.
///
/// FreeSWITCH's media model rests on the media thread never blocking on a
/// network write: its only media-thread write is UDP `sendto` into a large
/// kernel buffer, and every stallable transport is moved to its own thread
/// reached through a bounded buffer. TCP/TLS silently breaks that assumption,
/// so the write belongs here rather than inline in the select loop.
///
/// Returns the sink so the caller can reunite it for the shutdown handshake.
async fn run_socket_writer(
    mut sink: futures::stream::SplitSink<VapiSocket, WebSocketMessage>,
    mut media: mpsc::Receiver<WriteRequest>,
    mut control: mpsc::Receiver<WriteRequest>,
    faults: mpsc::Sender<WriterFault>,
    config: VapiConfig,
    route: Arc<Route>,
) -> futures::stream::SplitSink<VapiSocket, WebSocketMessage> {
    // Ordered mode never discards caller audio to recover from a slow socket:
    // one write may take the whole stall budget, and missing it fails the call.
    let ordered = route.options.media_delivery == VapiMediaDelivery::Ordered;
    let media_write_timeout = if ordered {
        config.ordered_media_stall_timeout
    } else {
        config.media_write_timeout
    };
    use futures::SinkExt;
    let mut consecutive_media_timeouts: u32 = 0;
    let started = tokio::time::Instant::now();
    let mut last_report = started;
    let mut attempted_media_messages = 0u64;
    let mut attempted_media_bytes = 0u64;
    let mut completed_media_messages = 0u64;
    let mut largest_media_message_bytes = 0usize;
    loop {
        // M3: control and media used to share one channel, so an uplink stall
        // backed Pings, Pongs and commands up behind a media queue that drains
        // at 1/media_write_timeout. The 100-slot channel filled in ~2.2s
        // against ~50 frames/s, and the heartbeat then failed roughly 5x sooner
        // than media_write_timeout_limit implies — the session died of an
        // apparent control fault while the real problem was backpressure.
        //
        // Biased select: control liveness must never be measured through a
        // media backlog.
        let request = tokio::select! {
            biased;
            Some(request) = control.recv() => request,
            Some(request) = media.recv() => request,
            else => break,
        };
        let mut delivery_guard = None;
        let (message, deadline, is_media) = match request {
            WriteRequest::Peer(frame) => {
                let Some((frame, guard)) = frame.into_delivery() else {
                    continue;
                };
                if frame.payload_type == Some(101) || frame.payload.len() > config.max_message_bytes
                {
                    continue;
                }
                delivery_guard = Some(guard);
                (
                    WebSocketMessage::Binary(frame.payload),
                    media_write_timeout,
                    true,
                )
            }
            WriteRequest::Media(message) => (message, media_write_timeout, true),
            WriteRequest::Control(message) => (message, config.websocket_io_timeout, false),
        };
        let message_bytes = message.len();
        if is_media {
            attempted_media_messages = attempted_media_messages.saturating_add(1);
            attempted_media_bytes = attempted_media_bytes.saturating_add(message_bytes as u64);
            largest_media_message_bytes = largest_media_message_bytes.max(message_bytes);
        }
        let sent = tokio::time::timeout(deadline, sink.send(message)).await;
        drop(delivery_guard);
        match sent {
            Ok(Ok(())) => {
                if is_media {
                    consecutive_media_timeouts = 0;
                    completed_media_messages = completed_media_messages.saturating_add(1);
                }
            }
            Ok(Err(error)) => {
                tracing::warn!(
                    connection_id = %route.connection_id,
                    write_kind = if is_media { "media" } else { "control" },
                    error_class = websocket_write_error_class(&error),
                    consecutive_media_timeouts,
                    message_bytes,
                    completed_media_messages,
                    "Vapi WebSocket write failed"
                );
                let _ = faults
                    .send(if is_media {
                        WriterFault::Failed
                    } else {
                        WriterFault::ControlFailed
                    })
                    .await;
                break;
            }
            Err(_) => {
                if !is_media {
                    tracing::warn!(
                        connection_id = %route.connection_id,
                        timeout_ms = deadline.as_millis() as u64,
                        consecutive_media_timeouts,
                        message_bytes,
                        completed_media_messages,
                        "Vapi WebSocket control write exceeded its deadline"
                    );
                    let _ = faults.send(WriterFault::ControlFailed).await;
                    break;
                }
                if ordered {
                    tracing::warn!(
                        connection_id = %route.connection_id,
                        timeout_ms = media_write_timeout.as_millis() as u64,
                        message_bytes,
                        completed_media_messages,
                        "an ordered Vapi audio write stalled; failing rather than dropping audio"
                    );
                    let _ = faults.send(WriterFault::MediaStalled).await;
                    break;
                }
                // A media frame that missed its deadline is stale. Drop it and
                // keep going; only a sustained run means the peer is gone.
                consecutive_media_timeouts = consecutive_media_timeouts.saturating_add(1);
                route.health.tick_write_timeout();
                metrics::counter!("rvoip_vapi_media_write_timeouts_total").increment(1);
                if consecutive_media_timeouts == 1 {
                    tracing::warn!(
                        connection_id = %route.connection_id,
                        timeout_ms = config.media_write_timeout.as_millis() as u64,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        message_bytes,
                        attempted_media_messages,
                        attempted_media_bytes,
                        completed_media_messages,
                        largest_media_message_bytes,
                        media_queue_messages = media.len(),
                        control_queue_messages = control.len(),
                        "a Vapi audio write exceeded its deadline; dropping the frame"
                    );
                }
                if consecutive_media_timeouts >= config.media_write_timeout_limit {
                    let _ = faults.send(WriterFault::MediaStalled).await;
                    break;
                }
            }
        }
        if last_report.elapsed() >= std::time::Duration::from_secs(5) {
            last_report = tokio::time::Instant::now();
            tracing::debug!(
                connection_id = %route.connection_id,
                elapsed_ms = started.elapsed().as_millis() as u64,
                attempted_media_messages,
                attempted_media_bytes,
                completed_media_messages,
                largest_media_message_bytes,
                consecutive_media_timeouts,
                media_queue_messages = media.len(),
                control_queue_messages = control.len(),
                "Vapi socket writer progress"
            );
        }
    }
    sink
}

async fn run_websocket_session(
    config: &VapiConfig,
    global_events: &broadcast::Sender<VapiEventEnvelope>,
    orchestrator: Option<&Weak<Orchestrator>>,
    route: &Arc<Route>,
    socket: VapiSocket,
    mut outgoing: mpsc::Receiver<rvoip_core::MediaFrame>,
    mut commands: mpsc::Receiver<String>,
) -> SessionOutcome {
    // The write goes to a per-session task so a slow socket cannot park this
    // loop. Reunited before the shutdown handshake, which needs both halves.
    let Ok(mut peer_outgoing) = route.stream.take_peer_receiver() else {
        return SessionOutcome::Failed("Vapi peer media receiver unavailable");
    };
    let (sink, mut stream) = futures::StreamExt::split(socket);
    let (write_tx, write_rx) = mpsc::channel::<WriteRequest>(config.media_queue_capacity);
    // Control gets its own small channel, polled with priority (M3). Sharing
    // the media channel meant an uplink stall could kill the session through a
    // heartbeat failure long before the media-stall limit was reached.
    let (control_tx, control_rx) = mpsc::channel::<WriteRequest>(8);
    let (fault_tx, mut fault_rx) = mpsc::channel::<WriterFault>(4);
    let writer = tokio::spawn(run_socket_writer(
        sink,
        write_rx,
        control_rx,
        fault_tx,
        config.clone(),
        Arc::clone(route),
    ));

    let mut incoming_framer = AudioFramer::new(route.options.audio_format);
    let mut outgoing_framer = AudioFramer::new(route.options.audio_format);
    let mut incoming_frames = VecDeque::<Bytes>::new();
    let mut outgoing_frames = VecDeque::<Bytes>::new();
    let mut timestamp_rtp = 0u32;
    let mut inbound_dropped: u64 = 0;
    let mut inbound_drop_reported = false;
    let mut outbound_dropped: u64 = 0;
    let mut outbound_drop_reported = false;
    let mut barge_in_dropped: u64 = 0;
    let mut jitter = crate::jitter::JitterEstimator::default();
    let mut incoming_tick = tokio::time::interval(std::time::Duration::from_millis(20));
    incoming_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    incoming_tick.tick().await;
    let mut outgoing_tick = tokio::time::interval(std::time::Duration::from_millis(20));
    outgoing_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    outgoing_tick.tick().await;
    let mut heartbeat = tokio::time::interval(config.heartbeat_interval);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    heartbeat.tick().await;
    let heartbeat_deadline = tokio::time::sleep(config.websocket_io_timeout);
    tokio::pin!(heartbeat_deadline);
    let mut awaiting_heartbeat_response = false;

    // Ordered, unpaced delivery (see `VapiMediaDelivery::Ordered`). Vapi
    // audio waits in `ordered_pending` only while the consumer applies
    // backpressure; positions count every byte forwarded in arrival order.
    let ordered = route.options.media_delivery == VapiMediaDelivery::Ordered;
    let ordered_incoming = route.stream.incoming_sender();
    let ordered_events = route.ordered_events_tx.lock().clone();
    let mut ordered_pending = VecDeque::<Bytes>::new();
    let mut ordered_pending_bytes = 0usize;
    let mut ordered_offset = 0u64;
    let mut ordered_progress = tokio::time::Instant::now();
    let bytes_per_sample = match route.options.audio_format {
        crate::types::VapiAudioFormat::MuLaw8Khz => 1,
        crate::types::VapiAudioFormat::PcmS16Le16Khz => 2,
    };

    let outcome = loop {
        tokio::select! {
            _ = route.cancel.cancelled() => {
                break requested_local_outcome(route);
            }
            fault = fault_rx.recv() => {
                // The writer gave up. It owns the only view of write health,
                // so this is how a dead peer reaches the session.
                break match fault {
                    Some(fault) => SessionOutcome::Failed(fault.detail()),
                    None => SessionOutcome::Failed("Vapi WebSocket writer stopped"),
                };
            }
            _ = &mut heartbeat_deadline, if awaiting_heartbeat_response => {
                break SessionOutcome::Failed("Vapi WebSocket heartbeat response timed out");
            }
            permit = ordered_incoming.reserve(), if ordered && !ordered_pending.is_empty() => {
                let Ok(permit) = permit else {
                    break SessionOutcome::Local(EndReason::BridgeTorn);
                };
                if let Some(payload) = ordered_pending.pop_front() {
                    ordered_pending_bytes = ordered_pending_bytes.saturating_sub(payload.len());
                    let samples = (payload.len() / bytes_per_sample) as u32;
                    permit.send(route.stream.frame(payload, timestamp_rtp));
                    // The timestamp counts samples forwarded, not wall time:
                    // ordered mode has no media clock.
                    timestamp_rtp = timestamp_rtp.wrapping_add(samples);
                    route.health.add_inbound_frames(1);
                    route.health.set_inbound_depth(ordered_pending.len());
                    metrics::counter!(
                        "rvoip_vapi_audio_frames_total", "direction" => "in"
                    ).increment(1);
                    ordered_progress = tokio::time::Instant::now();
                }
            }
            _ = tokio::time::sleep_until(ordered_progress + config.ordered_media_stall_timeout),
                if ordered && !ordered_pending.is_empty() => {
                break SessionOutcome::Failed("Vapi ordered media consumer stalled");
            }
            // Deliberately unguarded in paced mode: the RTP clock must advance
            // with wall time even when no audio is available. The agent is
            // silent whenever it is not speaking, which is most of a call.
            // Ordered mode has no media clock.
            _ = incoming_tick.tick(), if !ordered => {
                if route.stream.incoming_is_closed() {
                    break SessionOutcome::Local(EndReason::BridgeTorn);
                }
                // Burst-drain valve. One frame per tick matches the source
                // rate exactly, so a backlog never recovers and its depth
                // becomes permanent delay. Above the target depth, release
                // extra frames to run faster than real time until converged.
                // Measured, not assumed. Falls back to the floor until the
                // estimator has enough history to trust.
                let target = jitter.target_frames(
                    route.options.audio_format.frame_ms(),
                    config.jitter_target_floor_ms,
                    config.jitter_target_ceiling_ms,
                );
                let over_target = incoming_frames.len().saturating_sub(target);
                let release = 1 + over_target.min(config.max_catchup_frames_per_tick);
                let mut overflowed = false;
                let mut sent = 0usize;
                for _ in 0..release {
                    if !route.stream.incoming_has_capacity() {
                        break;
                    }
                    let Some(frame) = incoming_frames.pop_front() else {
                        break;
                    };
                    if route.stream.try_push_incoming(frame, timestamp_rtp).is_err() {
                        metrics::counter!(
                            "rvoip_vapi_queue_overflow_total", "direction" => "in"
                        ).increment(1);
                        overflowed = true;
                        break;
                    }
                    sent += 1;
                    timestamp_rtp = timestamp_rtp
                        .wrapping_add(route.options.audio_format.timestamp_increment());
                    metrics::counter!(
                        "rvoip_vapi_audio_frames_total", "direction" => "in"
                    ).increment(1);
                }
                if overflowed {
                    // The downstream stream rejected a frame it had just
                    // reported capacity for. Not a transient backlog; treat it
                    // as a broken stream.
                    break SessionOutcome::Failed("Vapi inbound media queue overflow");
                }
                if sent > 1 {
                    route.health.tick_catchup();
                    metrics::counter!("rvoip_vapi_jitter_catchup_frames_total")
                        .increment((sent - 1) as u64);
                }
                if over_target > 0 && sent <= 1 {
                    // Wanted to accelerate and could not: the downstream is
                    // itself paced, so there was nowhere to put the extra
                    // frame. Distinguishing this from a successful catch-up
                    // matters — one means the valve works, the other means it
                    // cannot.
                    route.health.tick_catchup_blocked();
                }
                route.health.set_jitter(jitter.jitter_ms(), target);
                route.health.add_inbound_frames(sent as u64);
                route.health.set_inbound_depth(incoming_frames.len());
                // Keep the RTP clock honest. One tick is one frame duration of
                // wall time whether or not audio was available; without this,
                // a silent stretch is invisible to the receiver and the next
                // utterance claims a sampling instant milliseconds after the
                // previous one instead of seconds. Sending N frames in a
                // catch-up tick advances by N: those frames really are N frame
                // durations of audio.
                if sent == 0 {
                    timestamp_rtp = timestamp_rtp
                        .wrapping_add(route.options.audio_format.timestamp_increment());
                    route.health.tick_underrun();
                    metrics::counter!("rvoip_vapi_inbound_underrun_ticks_total").increment(1);
                }
            }
            _ = outgoing_tick.tick(), if !outgoing_frames.is_empty() => {
                // Same burst-drain valve as the inbound path. Without it this
                // direction drains at exactly the source rate, so a backlog
                // never recovers and its depth becomes permanent delay toward
                // the agent. Telemetry caught this: outbound high-water sat at
                // 320-500 ms across live calls while inbound stayed at
                // 120-240 ms, purely because only inbound had the valve.
                let over_target = outgoing_frames
                    .len()
                    .saturating_sub(config.jitter_target_frames);
                let release = 1 + over_target.min(config.max_catchup_frames_per_tick);
                if over_target > 0 {
                    route.health.tick_catchup();
                }
                let mut writer_gone = false;
                for _ in 0..release {
                    let Some(frame) = outgoing_frames.pop_front() else {
                        break;
                    };
                    match write_tx.try_send(WriteRequest::Media(WebSocketMessage::Binary(frame))) {
                        Ok(()) => {
                            route.health.add_outbound_frames(1);
                            metrics::counter!(
                                "rvoip_vapi_audio_frames_total", "direction" => "out"
                            ).increment(1);
                        }
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            // The writer is behind. Dropping here is the same
                            // policy as the jitter buffer: stale audio, not a
                            // stalled loop.
                            outbound_dropped = outbound_dropped.saturating_add(1);
                            route.health.add_outbound_dropped(1);
                            metrics::counter!(
                                "rvoip_vapi_outbound_frames_dropped_total"
                            ).increment(1);
                            if !outbound_drop_reported {
                                outbound_drop_reported = true;
                                tracing::warn!(
                                    "the Vapi socket writer is behind; dropping outbound frames"
                                );
                            }
                            break;
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            writer_gone = true;
                            break;
                        }
                    }
                }
                if writer_gone {
                    break SessionOutcome::Failed("Vapi WebSocket writer stopped");
                }
                route.health.set_outbound_depth(outgoing_frames.len());
            }
            _ = heartbeat.tick() => {
                if awaiting_heartbeat_response {
                    continue;
                }
                if control_tx
                    .try_send(WriteRequest::Control(WebSocketMessage::Ping(Bytes::new())))
                    .is_err()
                {
                    break SessionOutcome::Failed("Vapi WebSocket heartbeat failed");
                }
                heartbeat_deadline
                    .as_mut()
                    .reset(tokio::time::Instant::now() + config.websocket_io_timeout);
                awaiting_heartbeat_response = true;
            }
            // Ordered mode reads caller audio only when the writer can take
            // it, so backpressure reaches the media graph instead of a drop.
            Some(media) = peer_outgoing.recv(), if !ordered || write_tx.capacity() > 0 => {
                // Keep the generation ticket through every queue and validate
                // only at the socket writer, holding its guard through send.
                match write_tx.try_send(WriteRequest::Peer(media)) {
                    Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {},
                    Err(mpsc::error::TrySendError::Closed(_)) => break SessionOutcome::Failed("Vapi WebSocket writer stopped"),
                }
            }
            media = outgoing.recv(), if !ordered || write_tx.capacity() > 0 => {
                let Some(media) = media else {
                    break SessionOutcome::Local(EndReason::BridgeTorn);
                };
                if media.payload_type == Some(101) {
                    metrics::counter!("rvoip_vapi_dtmf_frames_dropped_total").increment(1);
                    continue;
                }
                if media.payload.len() > config.max_message_bytes {
                    break SessionOutcome::Failed("Vapi outbound audio frame exceeded size limit");
                }
                if ordered {
                    // Unpaced and unframed: forward each caller payload as
                    // one binary message, in order.
                    match write_tx.try_send(WriteRequest::Media(WebSocketMessage::Binary(
                        media.payload,
                    ))) {
                        Ok(()) => {
                            route.health.add_outbound_frames(1);
                            metrics::counter!(
                                "rvoip_vapi_audio_frames_total", "direction" => "out"
                            ).increment(1);
                        }
                        Err(_) => break SessionOutcome::Failed("Vapi WebSocket writer stopped"),
                    }
                    continue;
                }
                // Symmetric with the inbound path: a transient backlog must
                // degrade, not end the call. Caller RTP keeps arriving while
                // the writer works through a slow socket, so this queue can be
                // flooded by a peer that is behaving perfectly.
                outgoing_framer.push(&media.payload);
                while let Some(frame) = outgoing_framer.next_frame() {
                    if outgoing_frames.len() >= config.outbound_queue_capacity {
                        outgoing_frames.pop_front();
                        outbound_dropped = outbound_dropped.saturating_add(1);
                        route.health.add_outbound_dropped(1);
                        metrics::counter!(
                            "rvoip_vapi_outbound_frames_dropped_total"
                        ).increment(1);
                    }
                    outgoing_frames.push_back(frame);
                }
                route.health.set_outbound_depth(outgoing_frames.len());
                if outbound_dropped > 0 && !outbound_drop_reported {
                    outbound_drop_reported = true;
                    tracing::warn!(
                        capacity = config.outbound_queue_capacity,
                        "outbound audio is queueing faster than the WebSocket \
                         drains; dropping the oldest frames"
                    );
                }
            }
            command = commands.recv() => {
                let Some(json) = command else {
                    break SessionOutcome::Local(EndReason::Normal);
                };
                if control_tx
                    .try_send(WriteRequest::Control(WebSocketMessage::Text(json.into())))
                    .is_err()
                {
                    break SessionOutcome::Failed("Vapi WebSocket control write failed");
                }
            }
            // In ordered mode a full backpressure buffer stops socket reads so
            // TCP flow control reaches Vapi; the stall deadline above bounds it.
            message = futures::StreamExt::next(&mut stream),
                if !ordered || ordered_pending_bytes < config.ordered_inbound_buffer_bytes => {
                if matches!(message.as_ref(), Some(Ok(_))) {
                    awaiting_heartbeat_response = false;
                }
                match message {
                    Some(Ok(WebSocketMessage::Binary(payload))) => {
                        if payload.len() > config.max_message_bytes {
                            break SessionOutcome::Failed("Vapi audio message exceeded size limit");
                        }
                        if ordered {
                            if payload.is_empty() {
                                continue;
                            }
                            route.health.record_inbound_chunk(payload.len());
                            if ordered_pending.is_empty() {
                                ordered_progress = tokio::time::Instant::now();
                            }
                            ordered_offset = ordered_offset.saturating_add(payload.len() as u64);
                            ordered_pending_bytes =
                                ordered_pending_bytes.saturating_add(payload.len());
                            ordered_pending.push_back(payload);
                            route.health.set_inbound_depth(ordered_pending.len());
                            continue;
                        }
                        // Vapi's transport is a raw byte stream with no framing
                        // or pacing guarantee, and it delivers coalesced bursts.
                        // A transient backlog must degrade the jitter buffer, not
                        // terminate the session: dropping the oldest frame costs
                        // 20 ms of audio, whereas failing here silently ends the
                        // call for its remaining duration.
                        route.health.record_inbound_chunk(payload.len());
                        let frames_before = incoming_frames.len();
                        incoming_framer.push(&payload);
                        while let Some(frame) = incoming_framer.next_frame() {
                            if incoming_frames.len() >= config.inbound_queue_capacity {
                                incoming_frames.pop_front();
                                inbound_dropped = inbound_dropped.saturating_add(1);
                                route.health.add_inbound_dropped(1);
                                metrics::counter!(
                                    "rvoip_vapi_inbound_frames_dropped_total"
                                ).increment(1);
                            }
                            incoming_frames.push_back(frame);
                        }
                        // Report once per contiguous episode rather than per
                        // frame, so a burst does not flood the log.
                        jitter.observe(
                            tokio::time::Instant::now().into_std(),
                            incoming_frames.len().saturating_sub(frames_before),
                            route.options.audio_format.frame_ms(),
                        );
                        route.health.set_inbound_depth(incoming_frames.len());
                        if inbound_dropped > 0 && !inbound_drop_reported {
                            inbound_drop_reported = true;
                            tracing::warn!(
                                capacity = config.inbound_queue_capacity,
                                "inbound Vapi audio is arriving faster than it drains; \
                                 dropping the oldest frames"
                            );
                        }
                    }
                    Some(Ok(WebSocketMessage::Text(text))) => {
                        if text.len() > config.max_message_bytes {
                            break SessionOutcome::Failed("Vapi event exceeded size limit");
                        }
                        let event = VapiEvent::parse(text.as_str());
                        let terminal = event.is_terminal_status();
                        if let Some(ordered_events) = ordered_events.as_ref() {
                            match ordered_events.try_send(VapiOrderedEvent {
                                audio_offset: ordered_offset,
                                event: event.clone(),
                            }) {
                                Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
                                Err(mpsc::error::TrySendError::Full(_)) => {
                                    break SessionOutcome::Failed(
                                        "Vapi ordered event consumer stalled",
                                    );
                                }
                            }
                        }
                        // Ordered mode never flushes on barge-in: the consumer
                        // fences stale audio by position, which needs every
                        // byte to arrive.
                        if !ordered && event.is_user_speech_start() {
                            // Barge-in. Everything queued toward the caller is
                            // stale: without dropping it, the jitter buffer's
                            // depth becomes the barge-in latency floor and the
                            // agent talks over the interruption.
                            let mut stale = incoming_frames.len();
                            if !incoming_frames.is_empty() {
                                incoming_frames.clear();
                                incoming_framer.reset();
                            }
                            stale = stale.saturating_add(route.stream.request_flush());
                            if let Some(orchestrator) = orchestrator.and_then(Weak::upgrade) {
                                let flush_started = tokio::time::Instant::now();
                                tracing::debug!(
                                    connection_id = %route.connection_id,
                                    "Vapi barge-in graph flush started"
                                );
                                match orchestrator.flush_media_graph(&route.connection_id).await {
                                    Some(graph_stale) => {
                                        stale = stale.saturating_add(graph_stale);
                                    }
                                    None => {
                                        warn!(
                                            "Vapi barge-in could not flush the media graph"
                                        );
                                    }
                                }
                                tracing::debug!(
                                    connection_id = %route.connection_id,
                                    elapsed_ms = flush_started.elapsed().as_millis() as u64,
                                    "Vapi barge-in graph flush finished"
                                );
                            }
                            if stale > 0 {
                                let stale = stale as u64;
                                barge_in_dropped = barge_in_dropped.saturating_add(stale);
                                route.health.add_barge_in_dropped(stale);
                                metrics::counter!("rvoip_vapi_barge_in_frames_dropped_total")
                                    .increment(stale);
                            }
                        }
                        publish_vapi_event(global_events, route, event);
                        if terminal {
                            break SessionOutcome::RemoteEnded;
                        }
                    }
                    Some(Ok(WebSocketMessage::Ping(payload))) => {
                        if control_tx
                            .try_send(WriteRequest::Control(WebSocketMessage::Pong(payload)))
                            .is_err()
                        {
                            break SessionOutcome::Failed("Vapi WebSocket pong failed");
                        }
                    }
                    Some(Ok(WebSocketMessage::Pong(_))) => {}
                    Some(Ok(WebSocketMessage::Close(frame))) => {
                        // A close frame carrying no body is explicitly legal
                        // (RFC 6455 §5.5.1) and is how this adapter itself
                        // closes. Treating it as abnormal reported a failure on
                        // calls whose audio was fine and whose peer simply hung
                        // up, inflating the observed failure rate.
                        break match frame.map(|frame| frame.code) {
                            None
                            | Some(
                                CloseCode::Normal
                                | CloseCode::Away
                                | CloseCode::Restart
                                | CloseCode::Again,
                            ) => SessionOutcome::RemoteEnded,
                            _ => SessionOutcome::RemoteClosed,
                        };
                    }
                    None => break SessionOutcome::RemoteClosed,
                    Some(Ok(WebSocketMessage::Frame(_))) => {}
                    Some(Err(_)) => {
                        break SessionOutcome::Failed("Vapi WebSocket read failed");
                    }
                }
            }
        }
    };

    // Stop the writer and take the sink back so the shutdown handshake, which
    // both reads and writes, still has a whole socket.
    drop(write_tx);
    drop(control_tx);
    let mut socket = match writer.await {
        Ok(sink) => match stream.reunite(sink) {
            Ok(socket) => socket,
            Err(_) => return outcome,
        },
        Err(_) => return outcome,
    };

    {
        let health = route
            .health
            .snapshot(u64::from(route.options.audio_format.frame_ms()));
        // Always emitted: a call that looks fine but sat at 400ms of buffer
        // depth is the failure this exists to surface.
        tracing::info!(
            inbound_queue_ms = health.inbound_queue_ms,
            inbound_queue_high_water_ms = health.inbound_queue_high_water_ms,
            outbound_queue_ms = health.outbound_queue_ms,
            outbound_queue_high_water_ms = health.outbound_queue_high_water_ms,
            inbound_frames = health.inbound_frames,
            outbound_frames = health.outbound_frames,
            underrun_ticks = health.underrun_ticks,
            catchup_ticks = health.catchup_ticks,
            catchup_blocked_ticks = health.catchup_blocked_ticks,
            largest_inbound_chunk_bytes = health.largest_inbound_chunk_bytes,
            measured_jitter_ms = health.measured_jitter_ms,
            jitter_target_ms = health.jitter_target_ms,
            "Vapi media health at session end"
        );
        if health.is_burst_envelope_exceeded(
            config.inbound_queue_capacity * route.options.audio_format.frame_bytes(),
        ) {
            tracing::warn!(
                largest_inbound_chunk_bytes = health.largest_inbound_chunk_bytes,
                buffer_bytes =
                    config.inbound_queue_capacity * route.options.audio_format.frame_bytes(),
                "a single inbound burst approached the jitter buffer; drop-oldest \
                 discards speech rather than trimming delay at this size"
            );
        }
    }
    if inbound_dropped > 0 || outbound_dropped > 0 || barge_in_dropped > 0 {
        tracing::warn!(
            inbound_dropped,
            outbound_dropped,
            barge_in_dropped,
            "Vapi session dropped audio frames to keep its jitter buffers bounded"
        );
    }
    match &outcome {
        SessionOutcome::Local(_) => {
            wait_for_vapi_shutdown(config, global_events, route, &mut socket).await;
        }
        _ => {
            let _ =
                tokio::time::timeout(config.graceful_shutdown_timeout, socket.close(None)).await;
        }
    }
    outcome
}

async fn wait_for_vapi_shutdown(
    config: &VapiConfig,
    global_events: &broadcast::Sender<VapiEventEnvelope>,
    route: &Route,
    socket: &mut VapiSocket,
) {
    let deadline = tokio::time::Instant::now() + config.graceful_shutdown_timeout;
    if !matches!(
        tokio::time::timeout_at(
            deadline,
            socket.send(WebSocketMessage::Text(r#"{"type":"end-call"}"#.into())),
        )
        .await,
        Ok(Ok(()))
    ) {
        return;
    }

    loop {
        match tokio::time::timeout_at(deadline, socket.next()).await {
            Ok(Some(Ok(WebSocketMessage::Text(text)))) => {
                if text.len() > config.max_message_bytes {
                    break;
                }
                let event = VapiEvent::parse(text.as_str());
                let terminal = event.is_terminal_status();
                publish_vapi_event(global_events, route, event);
                if terminal {
                    break;
                }
            }
            Ok(Some(Ok(WebSocketMessage::Ping(payload)))) => {
                if !matches!(
                    tokio::time::timeout_at(
                        deadline,
                        socket.send(WebSocketMessage::Pong(payload)),
                    )
                    .await,
                    Ok(Ok(()))
                ) {
                    break;
                }
            }
            Ok(Some(Ok(
                WebSocketMessage::Binary(_)
                | WebSocketMessage::Pong(_)
                | WebSocketMessage::Frame(_),
            ))) => {}
            Ok(Some(Ok(WebSocketMessage::Close(_))) | Some(Err(_)) | None) | Err(_) => break,
        }
    }

    if tokio::time::Instant::now() < deadline {
        let _ = tokio::time::timeout_at(deadline, socket.close(None)).await;
    }
}

fn publish_vapi_event(
    global_events: &broadcast::Sender<VapiEventEnvelope>,
    route: &Route,
    event: VapiEvent,
) {
    if matches!(event, VapiEvent::Unknown(_)) {
        metrics::counter!("rvoip_vapi_unknown_events_total").increment(1);
    }
    if matches!(event, VapiEvent::Malformed { .. }) {
        metrics::counter!("rvoip_vapi_malformed_events_total").increment(1);
    }
    if let Some(failure) = event.ended_reason_failure() {
        route.provider_failure.record(failure);
    }
    if let Some(forward) = route.ai_activity.get() {
        forward.forward(&route.connection_id, &event);
    }
    publish_global_vapi_event(global_events, &route.connection_id, &event);
    let _ = route.events.send(event);
}

/// Copy `event` onto the adapter-wide stream only when someone subscribes to
/// it. Returns whether it was sent.
fn publish_global_vapi_event(
    global_events: &broadcast::Sender<VapiEventEnvelope>,
    connection_id: &ConnectionId,
    event: &VapiEvent,
) -> bool {
    if global_events.receiver_count() == 0 {
        return false;
    }
    global_events
        .send(VapiEventEnvelope {
            connection_id: connection_id.clone(),
            event: event.clone(),
        })
        .is_ok()
}

async fn finish_route(
    environment: &RuntimeEnvironment,
    route: Arc<Route>,
    outcome: SessionOutcome,
) {
    if route.terminal.swap(true, Ordering::AcqRel) {
        return;
    }
    let published = {
        let _publication = route.publication.lock();
        route.published.load(Ordering::Acquire)
    };
    route.live.store(false, Ordering::Release);
    route.active.store(false, Ordering::Release);
    route.stream.deactivate();
    route.cancel.cancel();
    route.command_tx.lock().take();
    route.call_id.lock().take();
    // Close the ordered event stream with the call.
    route.ordered_events_tx.lock().take();

    let remove = environment
        .routes
        .get(&route.connection_id)
        .is_some_and(|current| Arc::ptr_eq(current.value(), &route));
    if remove {
        environment.routes.remove(&route.connection_id);
    }

    match &outcome {
        SessionOutcome::RemoteEnded => {
            metrics::counter!("rvoip_vapi_disconnects_total", "outcome" => "normal").increment(1);
        }
        SessionOutcome::RemoteClosed => {
            metrics::counter!("rvoip_vapi_disconnects_total", "outcome" => "abnormal").increment(1);
        }
        SessionOutcome::Failed(detail) => {
            // Previously this incremented a counter and discarded `detail`,
            // so a terminated media session was invisible to anyone not
            // scraping metrics mid-call.
            tracing::warn!(detail, "Vapi session failed");
            metrics::counter!("rvoip_vapi_disconnects_total", "outcome" => "failed").increment(1);
        }
        SessionOutcome::Local(_) => {}
    }

    if published {
        let terminal_event = match outcome {
            SessionOutcome::Local(reason) => AdapterEvent::Ended {
                connection_id: route.connection_id.clone(),
                reason,
            },
            SessionOutcome::RemoteEnded => AdapterEvent::Ended {
                connection_id: route.connection_id.clone(),
                reason: EndReason::Normal,
            },
            SessionOutcome::RemoteClosed => AdapterEvent::Failed {
                connection_id: route.connection_id.clone(),
                detail: "Vapi WebSocket closed without a terminal status".into(),
            },
            SessionOutcome::Failed(detail) => AdapterEvent::Failed {
                connection_id: route.connection_id.clone(),
                detail: detail.into(),
            },
        };
        let _ = environment
            .lifecycle
            .queue_or_deliver_terminal(&environment.adapter_events, terminal_event)
            .await;
    }
    route.finished.cancel();
    metrics::counter!("rvoip_vapi_sessions_terminated_total").increment(1);
}
