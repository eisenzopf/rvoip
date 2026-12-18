//! `UctpWsServer` — TCP accept loop + WebSocket upgrade. One peer
//! coordinator per accepted socket; envelopes ride as text frames.

use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use chrono::Utc;
use dashmap::DashMap;
use futures::{SinkExt, StreamExt};
use rvoip_auth_core::BearerValidator;
use rvoip_core::adapter::{
    AdapterEvent, AdapterLifecycleSinkSlot, EndReason, OrchestratorAdapterEvent, TerminalDelivery,
};
use rvoip_core::capability::{CapabilityDescriptor, NegotiatedCodecs};
use rvoip_core::connection::{Connection, ConnectionState, Direction, Transport, TransportHandle};
use rvoip_core::ids::{ConnectionId, ParticipantId, SessionId};
use rvoip_uctp::envelope::UctpEnvelope;
use rvoip_uctp::state::{UctpCoordinator, UctpSessionEvent, ENVELOPE_CHANNEL_CAP};
use rvoip_uctp::CorrelationIdDiagnostic;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

use crate::adapter::Route;

pub struct UctpWsServer {
    admission_cancel: CancellationToken,
    peer_cancel: CancellationToken,
    stopped: CancellationToken,
}

impl Drop for UctpWsServer {
    fn drop(&mut self) {
        self.admission_cancel.cancel();
        self.peer_cancel.cancel();
    }
}

impl UctpWsServer {
    pub(crate) fn start(
        listener: TcpListener,
        bearer: Arc<dyn BearerValidator>,
        events_tx: mpsc::Sender<OrchestratorAdapterEvent>,
        lifecycle_sink: AdapterLifecycleSinkSlot,
        by_connection: Arc<DashMap<ConnectionId, String>>,
        by_uctp_sid: Arc<DashMap<String, ConnectionId>>,
        routes: Arc<DashMap<ConnectionId, Route>>,
        max_concurrent: usize,
        coordinator_caps: rvoip_uctp::state::UctpCoordinatorCaps,
        sig9421: Option<rvoip_uctp::state::Sig9421Config>,
        orchestrator: Option<Arc<rvoip_core::Orchestrator>>,
        conversation_create_hook: Option<Arc<dyn crate::adapter::ConversationCreateHook>>,
        application_handler: Option<Arc<dyn rvoip_uctp::application::ApplicationHandler>>,
        #[cfg(feature = "wss")] tls: Option<Arc<rustls::ServerConfig>>,
    ) -> Arc<Self> {
        #[cfg(feature = "wss")]
        let tls_acceptor = tls.map(tokio_rustls::TlsAcceptor::from);

        let admission_cancel = CancellationToken::new();
        let peer_cancel = CancellationToken::new();
        let stopped = CancellationToken::new();
        let accept_cancel = admission_cancel.clone();
        let shutdown = peer_cancel.clone();
        let finished = stopped.clone();
        tokio::spawn(async move {
            let mut peers = JoinSet::new();
            let connection_slots = Arc::new(tokio::sync::Semaphore::new(max_concurrent));
            loop {
                let (tcp, peer_addr) = tokio::select! {
                    biased;
                    _ = accept_cancel.cancelled() => break,
                    _ = peers.join_next(), if !peers.is_empty() => continue,
                    result = listener.accept() => match result {
                        Ok(v) => v,
                        Err(e) => {
                            warn!(error = %e, "rvoip-websocket: accept failed");
                            continue;
                        }
                    },
                };
                let permit = match Arc::clone(&connection_slots).try_acquire_owned() {
                    Ok(permit) => permit,
                    Err(_) => {
                        metrics::counter!(
                            "uctp_connections_rejected_total",
                            "transport" => "websocket",
                            "reason" => "capacity"
                        )
                        .increment(1);
                        drop(tcp);
                        continue;
                    }
                };
                let bearer = bearer.clone();
                let events_tx = events_tx.clone();
                let lifecycle_sink = lifecycle_sink.clone();
                let by_connection = Arc::clone(&by_connection);
                let by_uctp_sid = Arc::clone(&by_uctp_sid);
                let routes = Arc::clone(&routes);
                let caps = coordinator_caps.clone();
                let sig9421 = sig9421.clone();
                let orchestrator = orchestrator.clone();
                let conversation_create_hook = conversation_create_hook.clone();
                let application_handler = application_handler.clone();
                #[cfg(feature = "wss")]
                let tls_acceptor = tls_acceptor.clone();
                let peer_stop = shutdown.clone();
                peers.spawn(async move {
                    let _permit = permit;
                    let authentication_deadline = caps.authentication_deadline;
                    #[cfg(feature = "wss")]
                    {
                        if let Some(acceptor) = tls_acceptor {
                            let tls_stream = match tokio::select! {
                                biased;
                                _ = peer_stop.cancelled() => return,
                                result = tokio::time::timeout(authentication_deadline, acceptor.accept(tcp)) => result,
                            } {
                                Ok(Ok(stream)) => stream,
                                Ok(Err(_)) => {
                                    warn!(error_class = "tls-handshake", %peer_addr, "rvoip-websocket: TLS handshake failed");
                                    return;
                                }
                                Err(_) => {
                                    warn!(%peer_addr, "rvoip-websocket: TLS handshake timed out");
                                    return;
                                }
                            };
                            if caps.require_client_certificate
                                && !tls_stream
                                    .get_ref()
                                    .1
                                    .peer_certificates()
                                    .is_some_and(|chain| !chain.is_empty())
                            {
                                metrics::counter!(
                                    "uctp_connections_rejected_total",
                                    "transport" => "websocket",
                                    "reason" => "client-certificate"
                                )
                                .increment(1);
                                warn!(%peer_addr, "rvoip-websocket: client certificate required");
                                return;
                            }
                            let ws = match tokio::select! {
                                biased;
                                _ = peer_stop.cancelled() => return,
                                result = tokio::time::timeout(authentication_deadline, tokio_tungstenite::accept_async(tls_stream)) => result,
                            } {
                                Ok(Ok(ws)) => ws,
                                Ok(Err(_)) => {
                                    warn!(error_class = "websocket-upgrade", %peer_addr, "rvoip-websocket: handshake failed (wss)");
                                    return;
                                }
                                Err(_) => {
                                    warn!(%peer_addr, "rvoip-websocket: WSS upgrade timed out");
                                    return;
                                }
                            };
                            info!(%peer_addr, "rvoip-websocket: peer connected over TLS");
                            metrics::gauge!("uctp_active_connections", "transport" => "websocket")
                                .increment(1.0);
                            spawn_peer_session(
                                peer_stop,
                                ws,
                                bearer,
                                events_tx,
                                lifecycle_sink,
                                by_connection,
                                by_uctp_sid,
                                routes,
                                caps,
                                sig9421.clone(),
                                orchestrator.clone(),
                                conversation_create_hook.clone(),
                                application_handler.clone(),
                            )
                            .await;
                            info!(%peer_addr, "rvoip-websocket: peer disconnected (wss)");
                            metrics::gauge!("uctp_active_connections", "transport" => "websocket")
                                .decrement(1.0);
                            return;
                        }
                    }

                    if caps.require_client_certificate {
                        // Plain WebSocket carries no client certificate.
                        metrics::counter!(
                            "uctp_connections_rejected_total",
                            "transport" => "websocket",
                            "reason" => "client-certificate"
                        )
                        .increment(1);
                        warn!(%peer_addr, "rvoip-websocket: client certificate required; TLS is not configured");
                        return;
                    }
                    let ws = match tokio::select! {
                        biased;
                        _ = peer_stop.cancelled() => return,
                        result = tokio::time::timeout(authentication_deadline, tokio_tungstenite::accept_async(tcp)) => result,
                    } {
                        Ok(Ok(ws)) => ws,
                        Ok(Err(e)) => {
                            warn!(error = %e, %peer_addr, "rvoip-websocket: handshake failed");
                            return;
                        }
                        Err(_) => {
                            warn!(%peer_addr, "rvoip-websocket: WebSocket upgrade timed out");
                            return;
                        }
                    };
                    info!(%peer_addr, "rvoip-websocket: peer connected");
                    metrics::gauge!("uctp_active_connections", "transport" => "websocket")
                        .increment(1.0);
                    spawn_peer_session(
                        peer_stop,
                        ws,
                        bearer,
                        events_tx,
                        lifecycle_sink,
                        by_connection,
                        by_uctp_sid,
                        routes,
                        caps,
                        sig9421,
                        orchestrator,
                        conversation_create_hook,
                        application_handler,
                    )
                    .await;
                    info!(%peer_addr, "rvoip-websocket: peer disconnected");
                    metrics::gauge!("uctp_active_connections", "transport" => "websocket")
                        .decrement(1.0);
                });
            }
            // Release the port before awaiting active peers. Completed peers are
            // reaped during admission so the task registry stays bounded.
            drop(listener);
            while peers.join_next().await.is_some() {}
            finished.cancel();
        });
        Arc::new(Self {
            admission_cancel,
            peer_cancel,
            stopped,
        })
    }

    /// Stop admission; existing peers may finish naturally.
    pub fn begin_drain(&self) {
        self.admission_cancel.cancel();
    }

    pub fn is_draining(&self) -> bool {
        self.admission_cancel.is_cancelled()
    }

    /// Stop admission and cancel every peer, including incomplete upgrades.
    /// Returns true only after listener and peer cleanup have completed.
    /// A false result limits this caller's wait; owned cleanup continues and
    /// a later call can wait again. Concurrent calls are safe and idempotent.
    pub async fn shutdown(&self, budget: Duration) -> bool {
        self.begin_drain();
        self.peer_cancel.cancel();
        tokio::time::timeout(budget, self.stopped.cancelled())
            .await
            .is_ok()
    }
}

/// Synthesize a `rvoip_core::Connection` from an inbound session.invite.
fn build_connection(sid: SessionId, from: String) -> (ConnectionId, Connection) {
    let id = ConnectionId::new();
    let conn = Connection {
        id: id.clone(),
        session_id: sid,
        participant_id: ParticipantId::from_string(from),
        transport: Transport::WebSocket,
        direction: Direction::Inbound,
        state: ConnectionState::Connecting,
        capabilities: CapabilityDescriptor::default(),
        negotiated_codecs: NegotiatedCodecs::default(),
        streams: Vec::new(),
        messaging_enabled: false,
        // WS doesn't carry a quinn::Connection; TransportHandle wraps the
        // empty unit. The route map's out_tx is the actual handle code
        // uses for sending envelopes.
        transport_handle: TransportHandle(Arc::new(())),
        opened_at: Utc::now(),
        closed_at: None,
    };
    (id, conn)
}

async fn spawn_peer_session<S>(
    peer_stop: CancellationToken,
    ws: tokio_tungstenite::WebSocketStream<S>,
    bearer: Arc<dyn BearerValidator>,
    events_tx: mpsc::Sender<OrchestratorAdapterEvent>,
    lifecycle_sink: AdapterLifecycleSinkSlot,
    by_connection: Arc<DashMap<ConnectionId, String>>,
    by_uctp_sid: Arc<DashMap<String, ConnectionId>>,
    routes: Arc<DashMap<ConnectionId, Route>>,
    coordinator_caps: rvoip_uctp::state::UctpCoordinatorCaps,
    sig9421: Option<rvoip_uctp::state::Sig9421Config>,
    orchestrator: Option<Arc<rvoip_core::Orchestrator>>,
    conversation_create_hook: Option<Arc<dyn crate::adapter::ConversationCreateHook>>,
    application_handler: Option<Arc<dyn rvoip_uctp::application::ApplicationHandler>>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    // Keep peer-supplied Session IDs in this authenticated peer's namespace.
    let _adapter_global_sid_index = by_uctp_sid;
    let by_uctp_sid: Arc<DashMap<String, ConnectionId>> = Arc::new(DashMap::new());
    let authentication_deadline = coordinator_caps.authentication_deadline;
    let (mut sink, mut stream) = ws.split();

    let (in_tx, in_rx) = mpsc::channel::<UctpEnvelope>(ENVELOPE_CHANNEL_CAP);
    let (out_tx, mut out_rx) = mpsc::channel::<UctpEnvelope>(ENVELOPE_CHANNEL_CAP);
    let (coord_events_tx, mut coord_events_rx) =
        mpsc::channel::<UctpSessionEvent>(ENVELOPE_CHANNEL_CAP);

    let route_out_tx = out_tx.clone();

    let drain_grace = coordinator_caps.signaling_send_timeout;
    let subscription_handler: Arc<dyn rvoip_uctp::state::SubscriptionHandler> =
        rvoip_uctp::state::NamespacedSubscriptionHandler::new(
            ConnectionId::new().to_string(),
            rvoip_uctp::state::rejecting_handler(),
        );
    let coord = if let Some(sig9421) = sig9421 {
        UctpCoordinator::start_full_with_sig9421_context(
            "websocket",
            in_rx,
            out_tx,
            coord_events_tx,
            bearer,
            sig9421.verifier,
            sig9421.policy,
            sig9421.verification_context,
            Arc::new(rvoip_uctp::state::default_v0_descriptor()),
            subscription_handler.clone(),
            coordinator_caps,
        )
    } else {
        UctpCoordinator::start_full_with_caps(
            "websocket",
            in_rx,
            out_tx,
            coord_events_tx,
            bearer,
            Arc::new(rvoip_uctp::state::default_v0_descriptor()),
            subscription_handler,
            coordinator_caps,
        )
    };
    // Gap plan §4.2 v1 punch list — capture the coordinator's
    // `Pending` correlator so per-Route adapter code can await
    // typed responses.
    if let Some(handler) = application_handler {
        coord.set_application_handler(handler);
    }
    let pending = coord.pending();
    let auth_guard =
        rvoip_uctp::state::spawn_auth_lifecycle_guard(Arc::clone(&coord), authentication_deadline);

    // Inbound: WS text frames → coordinator.
    //
    // Gap plan §2.4 envelope-level SDP interception (under `media-webrtc`):
    // when a `connection.offer` arrives, extract its `substrate_setup` and
    // apply it to the per-route answerer bridge (or queue if the bridge
    // hasn't finished constructing). The envelope still flows to the
    // coordinator unchanged so the normal §8.1 negotiation runs. After
    // the offer is applied, autonomously emit a `connection.answer`
    // envelope so the WS server can complete the SDP handshake without
    // requiring application code to drive it. The outbound pump below
    // fills in the answer's SDP from the bridge.
    let in_tx_for_pump = in_tx.clone();
    #[cfg(feature = "media-webrtc")]
    let routes_for_inbound = Arc::clone(&routes);
    #[cfg(feature = "media-webrtc")]
    let by_uctp_sid_for_inbound = Arc::clone(&by_uctp_sid);
    #[cfg(feature = "media-webrtc")]
    let route_out_tx_for_inbound = route_out_tx.clone();
    let inbound_stop = peer_stop.clone();
    let inbound_pump = tokio::spawn(async move {
        loop {
            let msg = tokio::select! {
                biased;
                _ = inbound_stop.cancelled() => return,
                msg = stream.next() => match msg {
                    Some(msg) => msg,
                    None => return,
                },
            };
            match msg {
                Ok(Message::Text(text)) => match serde_json::from_str::<UctpEnvelope>(&text) {
                    Ok(env) => {
                        #[cfg(feature = "media-webrtc")]
                        {
                            if env.msg_type == rvoip_uctp::types::MessageType::ConnectionOffer {
                                intercept_connection_offer(
                                    &env,
                                    &routes_for_inbound,
                                    &by_uctp_sid_for_inbound,
                                    &route_out_tx_for_inbound,
                                )
                                .await;
                            }
                        }
                        if !send_inbound(&in_tx_for_pump, env, &inbound_stop).await {
                            return;
                        }
                    }
                    Err(e) => {
                        warn!(error = %e, "rvoip-websocket: malformed envelope; dropping");
                    }
                },
                Ok(Message::Close(_)) => {
                    debug!("rvoip-websocket: peer sent close");
                    return;
                }
                Ok(_) => {
                    // Ignore Binary / Ping / Pong for v0 — signaling is text-only.
                }
                Err(e) => {
                    warn!(error = %e, "rvoip-websocket: read error");
                    return;
                }
            }
        }
    });
    drop(in_tx);

    // Outbound: coordinator → WS text frames.
    //
    // Gap plan §2.4: under `media-webrtc`, before encoding a
    // `connection.answer` envelope on its way to the wire, inject the
    // local answerer SDP into the payload's `substrate_setup` field if
    // it isn't already set. This lets upper layers construct an answer
    // envelope without needing a handle to the WebRTC bridge.
    #[cfg(feature = "media-webrtc")]
    let routes_for_outbound = Arc::clone(&routes);
    #[cfg(feature = "media-webrtc")]
    let by_uctp_sid_for_outbound = Arc::clone(&by_uctp_sid);
    let outbound_pump = tokio::spawn(async move {
        while let Some(env) = out_rx.recv().await {
            #[cfg(feature = "media-webrtc")]
            let env = if env.msg_type == rvoip_uctp::types::MessageType::ConnectionAnswer {
                mutate_connection_answer(env, &routes_for_outbound, &by_uctp_sid_for_outbound).await
            } else {
                env
            };
            let text = match serde_json::to_string(&env) {
                Ok(s) => s,
                Err(e) => {
                    warn!(error = %e, "rvoip-websocket: encode failed");
                    continue;
                }
            };
            if let Err(e) = sink.send(Message::Text(text.into())).await {
                warn!(error = %e, "rvoip-websocket: write error");
                return;
            }
        }
    });

    // Coordinator events → AdapterEvent translator.
    let event_pump = {
        let events_tx = events_tx.clone();
        let by_connection = Arc::clone(&by_connection);
        let by_uctp_sid = Arc::clone(&by_uctp_sid);
        let routes = Arc::clone(&routes);
        let route_out_tx = route_out_tx.clone();
        let coord_for_translator = Arc::clone(&coord);
        let lifecycle_for_translator = lifecycle_sink.clone();
        tokio::spawn(async move {
            // Per-peer auth state; consumed by InboundInvite to emit a
            // synthetic `AdapterEvent::Authenticated` follow-up. Plan
            // §7 G1 / A3.
            let mut latest_auth: Option<(
                String,
                String,
                rvoip_core::identity::IdentityAssurance,
                Option<rvoip_core::identity::AuthenticatedPrincipal>,
            )> = None;
            let mut wire_to_core = std::collections::HashMap::<ConnectionId, ConnectionId>::new();

            let orchestrator = orchestrator.clone();
            let conversation_create_hook = conversation_create_hook.clone();
            while let Some(event) = coord_events_rx.recv().await {
                let mut app_chosen_cid = false;
                let event = match (conversation_create_hook.as_ref(), event) {
                    (
                        Some(hook),
                        rvoip_uctp::state::UctpSessionEvent::ConversationCreate {
                            env_id,
                            cid,
                            tenant_id,
                            policy,
                            idle_close_secs,
                            metadata,
                            initial_participants,
                            reply,
                        },
                    ) => {
                        let resolved = hook
                            .resolve_cid(cid.clone(), tenant_id.clone(), metadata.clone())
                            .await;
                        // A cid the hook picked itself is the application's
                        // choice; one it passes through stays the peer's.
                        app_chosen_cid = resolved.is_some() && resolved != cid;
                        rvoip_uctp::state::UctpSessionEvent::ConversationCreate {
                            env_id,
                            cid: resolved.or(cid),
                            tenant_id,
                            policy,
                            idle_close_secs,
                            metadata,
                            initial_participants,
                            reply,
                        }
                    }
                    (_, event) => event,
                };
                let principal = rvoip_uctp::conversation_ops::is_conversation_command(&event)
                    .then(|| coord_for_translator.authenticated_principal())
                    .flatten();
                let mut requester =
                    rvoip_uctp::conversation_ops::ConversationRequester::new(principal.as_ref());
                if app_chosen_cid {
                    requester = requester.with_app_chosen_cid();
                }
                let Some(event) = rvoip_uctp::conversation_ops::consume_conversation_event(
                    orchestrator.as_ref(),
                    requester,
                    event,
                )
                .await
                else {
                    continue;
                };
                let adapter_event: Option<AdapterEvent> = match event {
                    UctpSessionEvent::Authenticated {
                        identity_id,
                        participant_id,
                        assurance,
                    } => {
                        let Some(principal) = coord_for_translator.authenticated_principal() else {
                            warn!("websocket authenticated event missing retained principal");
                            break;
                        };
                        let refresh_targets = routes
                            .iter()
                            .filter(|entry| {
                                entry.value().out_tx.same_channel(&route_out_tx)
                                    && entry.value().binding.is_owned_by(&principal)
                            })
                            .map(|entry| entry.key().clone())
                            .collect::<Vec<_>>();
                        let mut refresh_delivery_failed = false;
                        for connection_id in refresh_targets {
                            if !rvoip_uctp::state::try_deliver_orchestrator_event(
                                &events_tx,
                                OrchestratorAdapterEvent::Public(
                                    AdapterEvent::PrincipalAuthenticated {
                                        connection_id,
                                        participant_id: participant_id.clone(),
                                        principal: principal.clone(),
                                    },
                                ),
                                "websocket",
                            ) {
                                refresh_delivery_failed = true;
                                break;
                            }
                        }
                        if refresh_delivery_failed {
                            break;
                        }
                        latest_auth =
                            Some((identity_id, participant_id, assurance, Some(principal)));
                        Some(AdapterEvent::Native {
                            kind: "uctp.authenticated",
                            detail: "bearer".into(),
                        })
                    }
                    UctpSessionEvent::InboundInvite {
                        cid,
                        sid,
                        from,
                        medium,
                        ..
                    } => {
                        let Some(principal) = coord_for_translator.authenticated_principal() else {
                            warn!(sid = ?CorrelationIdDiagnostic::new(sid.as_str()), "authenticated invite missing retained principal; refusing route");
                            continue;
                        };
                        let Some((_, participant_id, _, Some(_))) = latest_auth.clone() else {
                            warn!(sid = ?CorrelationIdDiagnostic::new(sid.as_str()), "authenticated invite missing atomic handoff identity; refusing route");
                            continue;
                        };
                        let (id, connection) = build_connection(sid.clone(), from);
                        by_connection.insert(id.clone(), sid.to_string());
                        by_uctp_sid.insert(sid.to_string(), id.clone());

                        // Per-Connection routing record. Under `media-webrtc`
                        // the `bridge` slot is initialized empty and populated
                        // asynchronously by `spawn_bridge_setup` below — we
                        // can't `.await` `WebRtcMediaBridge::new_answerer()`
                        // inline because that would stall envelope dispatch.
                        let route_streams = Arc::new(DashMap::new());
                        let hold_gate = rvoip_uctp::substrate::MediaHoldGate::new();
                        let route_cancel = tokio_util::sync::CancellationToken::new();
                        #[cfg(feature = "media-webrtc")]
                        let bridge_slot: Arc<
                            parking_lot::Mutex<Option<Arc<crate::media_bridge::WebRtcMediaBridge>>>,
                        > = Arc::new(parking_lot::Mutex::new(None));
                        #[cfg(feature = "media-webrtc")]
                        let pending_offer: Arc<
                            parking_lot::Mutex<
                                Option<rvoip_uctp::payloads::connection::WebRtcSubstrateSetup>,
                            >,
                        > = Arc::new(parking_lot::Mutex::new(None));
                        let route = Route {
                            cid,
                            sid: sid.to_string(),
                            medium,
                            binding:
                                rvoip_uctp::adapter_helpers::AuthenticatedConnectionBinding::new(
                                    &principal,
                                ),
                            out_tx: route_out_tx.clone(),
                            pending: Arc::clone(&pending),
                            streams: Arc::clone(&route_streams),
                            coordinator: Arc::clone(&coord_for_translator),
                            route_cancel: route_cancel.clone(),
                            hold_gate: hold_gate.clone(),
                            transfer_request: rvoip_uctp::substrate::PeerTransferRequestSlot::new(),
                            #[cfg(feature = "media-webrtc")]
                            bridge: Arc::clone(&bridge_slot),
                            #[cfg(feature = "media-webrtc")]
                            pending_offer: Arc::clone(&pending_offer),
                        };
                        routes.insert(id.clone(), route);

                        // Under `media-webrtc`, fire-and-forget the
                        // answerer-bridge construction + ready-watcher.
                        // Once `wait_connected` succeeds the watcher pushes
                        // the WebRtcMediaStream into `Route.streams` so that
                        // `adapter.streams(conn_id)` resolves to a real
                        // audio path for cross-transport bridging.
                        //
                        // The bridge-setup task also spawns the §4.1
                        // outbound trickle ICE pump, so it needs the
                        // route's out_tx + sid + connid for envelope
                        // construction.
                        #[cfg(feature = "media-webrtc")]
                        spawn_bridge_setup(
                            bridge_slot,
                            route_streams,
                            pending_offer,
                            route_out_tx.clone(),
                            sid.to_string(),
                            id.to_string(),
                            route_cancel,
                            hold_gate,
                        );

                        if !rvoip_uctp::state::try_deliver_orchestrator_event(
                            &events_tx,
                            OrchestratorAdapterEvent::AuthenticatedInboundConnection {
                                connection,
                                participant_id,
                                principal,
                            },
                            "websocket",
                        ) {
                            if let Some((_, route)) = routes.remove(&id) {
                                route.route_cancel.cancel();
                                #[cfg(feature = "media-webrtc")]
                                {
                                    let bridge = route.bridge.lock().clone();
                                    if let Some(bridge) = bridge {
                                        let _ = bridge.close().await;
                                    }
                                }
                            }
                            by_connection.remove(&id);
                            if by_uctp_sid
                                .get(sid.as_str())
                                .is_some_and(|mapped| *mapped == id)
                            {
                                by_uctp_sid.remove(sid.as_str());
                            }
                            break;
                        }
                        None
                    }
                    UctpSessionEvent::SessionConnected { sid } => {
                        match by_uctp_sid.get(sid.as_str()).map(|r| r.clone()) {
                            Some(connection_id) => Some(AdapterEvent::Connected { connection_id }),
                            None => Some(AdapterEvent::Native {
                                kind: "uctp.session_connected_orphan",
                                detail: sid.to_string(),
                            }),
                        }
                    }
                    UctpSessionEvent::ConnectionConnected { connid, .. } => wire_to_core
                        .get(&connid)
                        .cloned()
                        .map(|connection_id| AdapterEvent::Connected { connection_id })
                        .or_else(|| {
                            Some(AdapterEvent::Native {
                                kind: "uctp.connection_connected_orphan",
                                detail: connid.to_string(),
                            })
                        }),
                    UctpSessionEvent::ConnectionEnded { connid, reason, .. } => {
                        match wire_to_core.get(&connid).cloned() {
                            Some(connection_id) => {
                                let has_sibling = wire_to_core
                                    .iter()
                                    .any(|(wire, core)| wire != &connid && core == &connection_id);
                                if has_sibling {
                                    wire_to_core.remove(&connid);
                                    Some(AdapterEvent::Native {
                                        kind: "uctp.connection_ended",
                                        detail: format!("connid={connid} reason={reason}"),
                                    })
                                } else {
                                    let terminal = AdapterEvent::Ended {
                                        connection_id: connection_id.clone(),
                                        reason: EndReason::Failed { detail: reason },
                                    };
                                    let removed_route = routes.remove(&connection_id);
                                    if let Some((_, route)) = removed_route.as_ref() {
                                        route.route_cancel.cancel();
                                    }
                                    wire_to_core.remove(&connid);
                                    let sid = by_connection
                                        .get(&connection_id)
                                        .map(|entry| entry.clone());
                                    by_connection.remove(&connection_id);
                                    if let Some(sid) = sid {
                                        if by_uctp_sid
                                            .get(&sid)
                                            .is_some_and(|mapped| *mapped == connection_id)
                                        {
                                            by_uctp_sid.remove(&sid);
                                        }
                                    }
                                    if removed_route.is_some() {
                                        let _ = lifecycle_for_translator
                                            .queue_or_deliver_orchestrator_terminal(
                                                &events_tx, terminal,
                                            )
                                            .await;
                                    }
                                    #[cfg(feature = "media-webrtc")]
                                    {
                                        let bridge =
                                            removed_route.as_ref().and_then(|(_, route)| {
                                                let guard = route.bridge.lock();
                                                guard.clone()
                                            });
                                        if let Some(bridge) = bridge {
                                            let _ = tokio::time::timeout(
                                                std::time::Duration::from_secs(2),
                                                bridge.close(),
                                            )
                                            .await;
                                        }
                                    }
                                    None
                                }
                            }
                            None => Some(AdapterEvent::Native {
                                kind: "uctp.connection_ended_orphan",
                                detail: connid.to_string(),
                            }),
                        }
                    }
                    UctpSessionEvent::SessionEnded { sid, reason } => {
                        match by_uctp_sid.get(sid.as_str()).map(|entry| entry.clone()) {
                            Some(connection_id) => {
                                let terminal = AdapterEvent::Ended {
                                    connection_id: connection_id.clone(),
                                    reason: if reason == "cancelled" {
                                        EndReason::Cancelled
                                    } else {
                                        EndReason::Normal
                                    },
                                };
                                let removed_route = routes.remove(&connection_id);
                                if let Some((_, route)) = removed_route.as_ref() {
                                    route.route_cancel.cancel();
                                }
                                wire_to_core.retain(|_, core| core != &connection_id);
                                by_connection.remove(&connection_id);
                                by_uctp_sid.remove(sid.as_str());
                                if removed_route.is_some() {
                                    let _ = lifecycle_for_translator
                                        .queue_or_deliver_orchestrator_terminal(
                                            &events_tx, terminal,
                                        )
                                        .await;
                                }
                                // Close + drop the per-Connection bridge
                                // before dropping the Route. Removing the
                                // Route drops the bridge Arc, but proactive
                                // close() releases the WebRTC PeerConnection
                                // (DTLS, ICE agents) cleanly rather than
                                // waiting on Drop.
                                #[cfg(feature = "media-webrtc")]
                                {
                                    let bridge_opt =
                                        removed_route.as_ref().and_then(|(_, route)| {
                                            let guard = route.bridge.lock();
                                            guard.clone()
                                        });
                                    if let Some(bridge) = bridge_opt {
                                        tokio::spawn(async move {
                                            let _ = bridge.close().await;
                                        });
                                    }
                                }
                                None
                            }
                            None => Some(AdapterEvent::Native {
                                kind: "uctp.session_ended_orphan",
                                detail: format!("sid={} reason={}", sid, reason),
                            }),
                        }
                    }
                    UctpSessionEvent::ConnectionOpened { sid, connid, .. } => {
                        let core_connection_id =
                            by_uctp_sid.get(sid.as_str()).map(|entry| entry.clone());
                        let principal = coord_for_translator.authenticated_principal();
                        match (core_connection_id, principal) {
                            (Some(core_connection_id), Some(principal)) => {
                                let binding = routes
                                    .get(&core_connection_id)
                                    .map(|route| route.binding.clone());
                                match binding {
                                    Some(binding) => match wire_to_core.get(&connid) {
                                        Some(existing) if existing != &core_connection_id => {
                                            warn!(
                                                wire_connid = ?CorrelationIdDiagnostic::new(connid.as_str()),
                                                existing_core = ?CorrelationIdDiagnostic::new(existing.as_str()),
                                                attempted_core = ?CorrelationIdDiagnostic::new(core_connection_id.as_str()),
                                                "wire connection ID already belongs to another route"
                                            );
                                            Some(AdapterEvent::Native {
                                                kind: "uctp.connection_binding_rejected",
                                                detail: connid.to_string(),
                                            })
                                        }
                                        _ => match binding
                                            .bind_wire_connection(&principal, connid.clone())
                                        {
                                            Ok(()) => {
                                                wire_to_core
                                                    .insert(connid.clone(), core_connection_id);
                                                Some(AdapterEvent::Native {
                                                    kind: "uctp.connection_bound",
                                                    detail: connid.to_string(),
                                                })
                                            }
                                            Err(error) => {
                                                warn!(wire_connid = ?CorrelationIdDiagnostic::new(connid.as_str()), error = %error, "refusing UCTP connection binding");
                                                Some(AdapterEvent::Native {
                                                    kind: "uctp.connection_binding_rejected",
                                                    detail: connid.to_string(),
                                                })
                                            }
                                        },
                                    },
                                    None => Some(AdapterEvent::Native {
                                        kind: "uctp.connection_opened_orphan",
                                        detail: connid.to_string(),
                                    }),
                                }
                            }
                            _ => Some(AdapterEvent::Native {
                                kind: "uctp.connection_opened_orphan",
                                detail: connid.to_string(),
                            }),
                        }
                    }
                    UctpSessionEvent::Dtmf {
                        connid,
                        digits,
                        duration_ms,
                        method: _,
                    } => {
                        wire_to_core
                            .get(&connid)
                            .cloned()
                            .map(|connection_id| AdapterEvent::Dtmf {
                                connection_id,
                                digits,
                                duration_ms,
                            })
                    }
                    UctpSessionEvent::DataMessage { connid, message } => wire_to_core
                        .get(&connid)
                        .cloned()
                        .map(|connection_id| AdapterEvent::DataMessage {
                            connection_id,
                            message,
                        }),
                    UctpSessionEvent::Quality {
                        connid,
                        strm_id: _,
                        snapshot,
                        rtt_ms: _,
                        bitrate_bps: _,
                    } => wire_to_core.get(&connid).cloned().map(|connection_id| {
                        AdapterEvent::Quality {
                            connection_id,
                            snapshot,
                        }
                    }),
                    UctpSessionEvent::StepUpResponse {
                        connid,
                        method,
                        credential,
                    } => connid.and_then(|wire_connection_id| {
                        wire_to_core
                            .get(&wire_connection_id)
                            .cloned()
                            .map(|connection_id| AdapterEvent::StepUpResponse {
                                connection_id,
                                method,
                                credential,
                            })
                    }),
                    UctpSessionEvent::PeerHold { connid, .. } => {
                        peer_hold_event(&wire_to_core, &routes, &connid, true)
                    }
                    UctpSessionEvent::PeerResume { connid, .. } => {
                        peer_hold_event(&wire_to_core, &routes, &connid, false)
                    }
                    UctpSessionEvent::PeerTransferRequested {
                        connid, request, ..
                    } => wire_to_core
                        .get(&connid)
                        .cloned()
                        .and_then(|connection_id| {
                            routes.get(&connection_id)?.transfer_request.set(request);
                            Some(AdapterEvent::Native {
                                kind: "uctp.transfer_requested",
                                detail: connection_id.to_string(),
                            })
                        }),
                    UctpSessionEvent::PeerTransferStatus {
                        connid,
                        status_code,
                        reason,
                        ..
                    } => wire_to_core
                        .get(&connid)
                        .cloned()
                        .and_then(|connection_id| {
                            // Only a transfer this side asked for gets status
                            // reports; anything else is unsolicited and dropped.
                            let route = routes.get(&connection_id)?;
                            if !route.transfer_request.observe_outbound_status(status_code) {
                                return None;
                            }
                            drop(route);
                            Some(AdapterEvent::TransferStatus {
                                connection_id,
                                attempt_id: None,
                                status: rvoip_uctp::substrate::transfer_status_from_code(
                                    status_code,
                                    reason,
                                ),
                            })
                        }),
                    UctpSessionEvent::ReachabilityChanged {
                        reachable,
                        participant_id,
                        ..
                    } => Some(AdapterEvent::Native {
                        kind: "uctp.reachability",
                        detail: rvoip_uctp::adapter_helpers::reachability_detail(
                            reachable,
                            participant_id.as_deref(),
                            wire_to_core.values().map(|core| core.to_string()),
                        ),
                    }),
                    _ => Some(AdapterEvent::Native {
                        kind: "uctp.internal",
                        detail: "unmapped UCTP session event".into(),
                    }),
                };
                if let Some(ev) = adapter_event {
                    if !rvoip_uctp::state::try_deliver_orchestrator_event(
                        &events_tx,
                        OrchestratorAdapterEvent::Public(ev),
                        "websocket",
                    ) {
                        break;
                    }
                }
            }
        })
    };

    let _ = rvoip_uctp::state::supervise_peer_tasks(
        Arc::clone(&coord),
        vec![
            inbound_pump,
            outbound_pump,
            event_pump,
            auth_guard,
            tokio::spawn(async move {
                peer_stop.cancelled().await;
            }),
        ],
        drain_grace,
    )
    .await;
    let stale_routes = routes
        .iter()
        .filter(|entry| entry.value().out_tx.same_channel(&route_out_tx))
        .map(|entry| (entry.key().clone(), entry.value().sid.clone()))
        .collect::<Vec<_>>();
    for (connection_id, sid) in stale_routes {
        let terminal = AdapterEvent::Ended {
            connection_id: connection_id.clone(),
            reason: EndReason::Failed {
                detail: "websocket transport closed".into(),
            },
        };
        let Some((_, route)) = routes.remove(&connection_id) else {
            continue;
        };
        route.route_cancel.cancel();
        #[cfg(feature = "media-webrtc")]
        let bridge = {
            let guard = route.bridge.lock();
            guard.clone()
        };
        by_connection.remove(&connection_id);
        if by_uctp_sid
            .get(&sid)
            .is_some_and(|mapped| *mapped == connection_id)
        {
            by_uctp_sid.remove(&sid);
        }
        let delivery = lifecycle_sink
            .queue_or_deliver_orchestrator_terminal(&events_tx, terminal)
            .await;
        metrics::counter!(
            "uctp_terminal_delivery_total",
            "transport" => "websocket",
            "outcome" => match delivery {
                TerminalDelivery::Queued => "queued",
                TerminalDelivery::Fallback => "fallback",
                TerminalDelivery::Undeliverable => "undeliverable",
            }
        )
        .increment(1);
        if delivery == TerminalDelivery::Undeliverable {
            warn!(connection_id = ?CorrelationIdDiagnostic::new(connection_id.as_str()), "terminal event undeliverable before adapter registration");
        }
        #[cfg(feature = "media-webrtc")]
        if let Some(bridge) = bridge {
            if tokio::time::timeout(drain_grace, bridge.close())
                .await
                .is_err()
            {
                warn!(connection_id = ?CorrelationIdDiagnostic::new(connection_id.as_str()), "timed out closing WebRTC media bridge during peer drain");
            }
        }
    }
}

/// Spawn the per-Connection WebRTC answerer-bridge setup task.
///
/// The construction (`WebRtcMediaBridge::new_answerer`) does ICE prep + DTLS
/// material gathering and may take ~50–200 ms — too long to await inline in
/// the event-translator loop. We spawn it off, store the resulting Arc in
/// the route's `bridge_slot`, and then spawn a ready-watcher that calls
/// `wait_connected` (30s deadline) and on success pushes the bridge's
/// `WebRtcMediaStream` into `Route.streams`.
///
/// Two paths advance the bridge to "connected":
/// 1. Test / application code drives the SDP exchange via
///    [`crate::UctpWsAdapter::bridge_for`] (direct access), calling
///    `set_remote_substrate_setup` + `local_substrate_setup` against a
///    peer-side offerer bridge.
/// 2. (v0.x) Server intercepts `connection.offer`/`connection.answer`
///    envelopes and drives the exchange transparently. Not implemented in
///    v0 — see plan G1 simplification notes.
/// Gap plan §2.4 inbound interception (media-webrtc only).
///
/// Look up the per-route answerer bridge by `env.sid`, extract the
/// `WebRtcSubstrateSetup` from the offer's payload, and apply it (or
/// queue it on the route's `pending_offer` slot if the bridge isn't
/// constructed yet). Always returns; failures are logged. The envelope
/// itself is forwarded to the coordinator unchanged by the caller.
///
/// Also autonomously sends a `connection.answer` envelope on the
/// route's outbound channel so the SDP exchange completes without
/// requiring application code. The answer's SDP is filled in by the
/// outbound mutator below (see [`mutate_connection_answer`]).
#[cfg(feature = "media-webrtc")]
async fn intercept_connection_offer(
    env: &UctpEnvelope,
    routes: &Arc<DashMap<ConnectionId, Route>>,
    by_uctp_sid: &Arc<DashMap<String, ConnectionId>>,
    out_tx: &mpsc::Sender<UctpEnvelope>,
) {
    let Some(sid) = env.sid.clone() else {
        return;
    };
    let Some(connid) = by_uctp_sid.get(&sid).map(|r| r.clone()) else {
        // Race: offer arrived before InboundInvite was processed. The
        // envelope still goes to the coordinator; the coordinator
        // returns an error if no session is known. The per-route
        // queue isn't reachable from here without a route lookup, so
        // we just drop the interception path; the bridge_for variant
        // still works for tests that need precise timing.
        warn!(sid = ?CorrelationIdDiagnostic::new(sid.as_str()), "rvoip-websocket: connection.offer arrived before route was registered");
        return;
    };
    let Some(route) = routes.get(&connid).map(|r| r.clone()) else {
        return;
    };

    // Decode the payload. v0 envelopes carry substrate_setup as a JSON
    // value (it may be `{}` for non-webrtc substrates); we only
    // intercept when it deserializes as a WebRtcSubstrateSetup.
    let Ok(payload) = env.decode_payload::<rvoip_uctp::payloads::connection::ConnectionOffer>()
    else {
        return;
    };
    if payload.substrate != "websocket+webrtc" {
        return;
    }
    let Ok(setup) = serde_json::from_value::<rvoip_uctp::payloads::connection::WebRtcSubstrateSetup>(
        payload.substrate_setup,
    ) else {
        return;
    };

    // Apply to the bridge if it's ready; otherwise queue.
    let bridge_opt = route.bridge.lock().clone();
    if let Some(bridge) = bridge_opt {
        if let Err(e) = bridge.set_remote_substrate_setup(setup).await {
            warn!(error = %e, "rvoip-websocket: set_remote_substrate_setup failed");
            return;
        }
    } else {
        *route.pending_offer.lock() = Some(setup);
        debug!(sid = ?CorrelationIdDiagnostic::new(sid.as_str()), "rvoip-websocket: queued connection.offer SDP; bridge not ready");
    }

    // Autonomously emit a connection.answer. The payload's
    // substrate_setup is left empty here; the outbound mutator below
    // fills it in once the bridge can produce a local answer.
    let answer = UctpEnvelope::new(
        rvoip_uctp::types::MessageType::ConnectionAnswer,
        serde_json::to_value(rvoip_uctp::payloads::connection::ConnectionAnswer {
            by_participant: "uctp-ws-server".into(),
            substrate: "websocket+webrtc".into(),
            capabilities: serde_json::Value::Object(Default::default()),
            streams_answered: Vec::new(),
            substrate_setup: serde_json::Value::Null,
        })
        .unwrap_or(serde_json::Value::Null),
    )
    .with_sid(sid)
    .with_connid(env.connid.clone().unwrap_or_default())
    .with_in_reply_to(env.id.clone());
    let _ = out_tx.send(answer).await;
}

/// Gap plan §2.4 outbound mutation (media-webrtc only).
///
/// For a `connection.answer` envelope on its way to the wire, populate
/// the payload's `substrate_setup` with the local answerer SDP if it
/// isn't already set. Other envelope types pass through untouched.
#[cfg(feature = "media-webrtc")]
async fn mutate_connection_answer(
    mut env: UctpEnvelope,
    routes: &Arc<DashMap<ConnectionId, Route>>,
    by_uctp_sid: &Arc<DashMap<String, ConnectionId>>,
) -> UctpEnvelope {
    let Some(sid) = env.sid.clone() else {
        return env;
    };
    let Some(connid) = by_uctp_sid.get(&sid).map(|r| r.clone()) else {
        return env;
    };
    let Some(route) = routes.get(&connid).map(|r| r.clone()) else {
        return env;
    };
    let bridge_opt = route.bridge.lock().clone();
    let Some(bridge) = bridge_opt else {
        return env;
    };

    // Only fill substrate_setup when it's null/empty — respect any
    // value an upstream layer already provided.
    let mut payload: rvoip_uctp::payloads::connection::ConnectionAnswer = match env.decode_payload()
    {
        Ok(p) => p,
        Err(_) => return env,
    };
    let already_set = match &payload.substrate_setup {
        serde_json::Value::Null => false,
        serde_json::Value::Object(map) => !map.is_empty(),
        _ => true,
    };
    if already_set {
        return env;
    }

    let setup = match bridge.local_substrate_setup().await {
        Ok(s) => s,
        Err(e) => {
            warn!(error = %e, "rvoip-websocket: local_substrate_setup failed; sending answer without SDP");
            return env;
        }
    };
    payload.substrate_setup = match serde_json::to_value(setup) {
        Ok(v) => v,
        Err(_) => return env,
    };
    env.payload = match serde_json::to_value(payload) {
        Ok(v) => v,
        Err(_) => return env,
    };
    env
}

#[cfg(feature = "media-webrtc")]
fn spawn_bridge_setup(
    bridge_slot: Arc<parking_lot::Mutex<Option<Arc<crate::media_bridge::WebRtcMediaBridge>>>>,
    route_streams: Arc<
        DashMap<rvoip_core::ids::StreamId, Arc<dyn rvoip_core::stream::MediaStream>>,
    >,
    pending_offer: Arc<
        parking_lot::Mutex<Option<rvoip_uctp::payloads::connection::WebRtcSubstrateSetup>>,
    >,
    route_out_tx: mpsc::Sender<UctpEnvelope>,
    sid: String,
    connid: String,
    route_cancel: tokio_util::sync::CancellationToken,
    hold_gate: rvoip_uctp::substrate::MediaHoldGate,
) {
    use std::time::Duration;
    tokio::spawn(async move {
        let bridge = match crate::media_bridge::WebRtcMediaBridge::new_answerer().await {
            Ok(b) => Arc::new(b),
            Err(e) => {
                warn!(error = %e, "rvoip-websocket: WebRTC answerer bridge construction failed");
                return;
            }
        };
        if route_cancel.is_cancelled() {
            let _ = bridge.close().await;
            return;
        }
        *bridge_slot.lock() = Some(Arc::clone(&bridge));

        // Gap plan §4.1 v1 punch-list — outbound trickle ICE pump.
        // Drain locally-gathered ICE candidates and forward them to
        // the peer as `connection.ice-candidate` envelopes until the
        // bridge's local ICE channel closes (gathering complete in
        // non-trickle mode or bridge teardown). Emit the empty-string
        // end-of-candidates marker on exit so the remote knows
        // gathering finished.
        spawn_trickle_ice_pump_with_cancel(
            Arc::clone(&bridge),
            route_out_tx.clone(),
            sid.clone(),
            connid.clone(),
            route_cancel.clone(),
        );

        // Gap plan §2.4 — drain any pending `connection.offer` SDP that
        // arrived before the bridge finished construction.
        let pending = pending_offer.lock().take();
        if let Some(setup) = pending {
            if let Err(e) = bridge.set_remote_substrate_setup(setup).await {
                warn!(error = %e, "rvoip-websocket: failed to apply queued remote offer");
            } else {
                debug!("rvoip-websocket: applied queued connection.offer SDP after bridge ready");
            }
        }

        // Ready-watcher: wait_connected and surface the media stream.
        let bridge_for_watcher = Arc::clone(&bridge);
        let watcher_cancel = route_cancel.clone();
        tokio::spawn(async move {
            let connected = tokio::select! {
                _ = watcher_cancel.cancelled() => return,
                result = bridge_for_watcher.wait_connected(Duration::from_secs(30)) => result,
            };
            if let Err(e) = connected {
                debug!(error = %e, "rvoip-websocket: bridge wait_connected timed out / failed");
                return;
            }
            if watcher_cancel.is_cancelled() {
                return;
            }
            if let Some(stream) = bridge_for_watcher.media_stream() {
                let id = rvoip_core::stream::MediaStream::id(stream.as_ref());
                // The route's hold gate drives the stream's own send gate, so
                // a held Connection stops receiving server media and the
                // frame path gains no extra task, hop or check.
                let weak = Arc::downgrade(&stream);
                hold_gate.on_change(move |held| {
                    if let Some(stream) = weak.upgrade() {
                        stream.set_outbound_held(held);
                    }
                });
                route_streams.insert(id, stream as Arc<dyn rvoip_core::stream::MediaStream>);
                debug!("rvoip-websocket: WebRTC bridge connected; stream registered");
            }
        });
    });
}

/// Gap plan §4.1 v1 punch-list — drains the bridge's
/// `next_local_ice_candidate` channel and forwards each candidate as a
/// `connection.ice-candidate` envelope on the route's outbound channel.
/// On channel close, emits the spec's end-of-candidates marker (empty
/// `candidate` string) and exits.
///
/// The pump is fire-and-forget — when the bridge drops, the underlying
/// `recv_local_ice` channel closes and the loop returns naturally. The
/// route's outbound channel may close first (peer disconnected); we
/// return on send error in that case too.
///
/// Exposed `pub` (with `#[doc(hidden)]`) so integration tests in
/// `tests/trickle_ice.rs` can exercise the pump in isolation against a
/// constructed bridge without spinning the full server.
#[doc(hidden)]
#[cfg(feature = "media-webrtc")]
pub fn spawn_trickle_ice_pump(
    bridge: Arc<crate::media_bridge::WebRtcMediaBridge>,
    out_tx: mpsc::Sender<UctpEnvelope>,
    sid: String,
    connid: String,
) {
    spawn_trickle_ice_pump_with_cancel(
        bridge,
        out_tx,
        sid,
        connid,
        tokio_util::sync::CancellationToken::new(),
    );
}

#[cfg(feature = "media-webrtc")]
fn spawn_trickle_ice_pump_with_cancel(
    bridge: Arc<crate::media_bridge::WebRtcMediaBridge>,
    out_tx: mpsc::Sender<UctpEnvelope>,
    sid: String,
    connid: String,
    route_cancel: tokio_util::sync::CancellationToken,
) {
    tokio::spawn(async move {
        loop {
            let candidate = tokio::select! {
                _ = route_cancel.cancelled() => return,
                candidate = bridge.next_local_ice_candidate() => candidate,
            };
            match candidate {
                Some(init) => {
                    let payload = match serde_json::to_value(&init) {
                        Ok(v) => v,
                        Err(e) => {
                            warn!(error = %e, "rvoip-websocket: trickle ICE: serialize candidate failed");
                            continue;
                        }
                    };
                    let env = UctpEnvelope::new(
                        rvoip_uctp::types::MessageType::ConnectionIceCandidate,
                        payload,
                    )
                    .with_sid(sid.clone())
                    .with_connid(connid.clone());
                    let sent = tokio::select! {
                        _ = route_cancel.cancelled() => return,
                        result = out_tx.send(env) => result,
                    };
                    if sent.is_err() {
                        debug!(sid = ?CorrelationIdDiagnostic::new(sid.as_str()), "rvoip-websocket: trickle ICE: outbound closed; exiting pump");
                        return;
                    }
                }
                None => {
                    // Gathering complete (or bridge closed). Emit the
                    // end-of-candidates marker once, then exit.
                    // Single-stream audio bridges use sdp_mid="0" /
                    // m-line 0 in the answer SDP that
                    // `mutate_connection_answer` produces, so the EoC
                    // marker carries the same identifiers.
                    let eoc = rvoip_uctp::payloads::connection::IceCandidateInit::end_of_candidates(
                        "0", 0,
                    );
                    let env = UctpEnvelope::new(
                        rvoip_uctp::types::MessageType::ConnectionIceCandidate,
                        serde_json::to_value(&eoc).unwrap_or(serde_json::Value::Null),
                    )
                    .with_sid(sid.clone())
                    .with_connid(connid.clone());
                    let _ = tokio::select! {
                        _ = route_cancel.cancelled() => return,
                        result = out_tx.send(env) => result,
                    };
                    debug!(sid = ?CorrelationIdDiagnostic::new(sid.as_str()), "rvoip-websocket: trickle ICE: gathering complete; pump exiting");
                    return;
                }
            }
        }
    });
}

// Cancellation must also win while the bounded coordinator queue is full.
async fn send_inbound(
    sender: &mpsc::Sender<UctpEnvelope>,
    envelope: UctpEnvelope,
    stop: &CancellationToken,
) -> bool {
    tokio::select! {
        biased;
        _ = stop.cancelled() => false,
        result = sender.send(envelope) => result.is_ok(),
    }
}

#[cfg(test)]
mod listener_tests {
    use super::*;

    #[tokio::test]
    async fn shutdown_interrupts_a_full_coordinator_queue() {
        let (sender, mut receiver) = mpsc::channel(1);
        let envelope = UctpEnvelope::new(
            rvoip_uctp::types::MessageType::AuthHello,
            serde_json::json!({}),
        );
        sender.send(envelope.clone()).await.unwrap();
        let stop = CancellationToken::new();
        let send = send_inbound(&sender, envelope.clone(), &stop);
        tokio::pin!(send);
        assert!(futures::poll!(&mut send).is_pending());
        stop.cancel();
        assert!(!tokio::time::timeout(Duration::from_secs(1), send)
            .await
            .unwrap());
        assert_eq!(receiver.recv().await.unwrap().id, envelope.id);
        assert!(receiver.try_recv().is_err());
    }
}

/// Apply a peer `connection.update` hold/resume to its route's media gate
/// and report it to adapter subscribers as a `uctp.peer_hold` /
/// `uctp.peer_resume` native event carrying the core Connection ID.
fn peer_hold_event(
    wire_to_core: &std::collections::HashMap<ConnectionId, ConnectionId>,
    routes: &DashMap<ConnectionId, Route>,
    wire_connection_id: &ConnectionId,
    held: bool,
) -> Option<AdapterEvent> {
    let connection_id = wire_to_core.get(wire_connection_id).cloned()?;
    let route = routes.get(&connection_id)?;
    route.hold_gate.set_remote_hold(held);
    Some(AdapterEvent::Native {
        kind: if held {
            "uctp.peer_hold"
        } else {
            "uctp.peer_resume"
        },
        detail: connection_id.to_string(),
    })
}
