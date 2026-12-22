//! The UCTP listener, driven by real UCTP peers over WebSocket.

use super::*;

use async_trait::async_trait;
use rvoip_auth_core::{ensure_principal_active, BearerAuthError};
use rvoip_core_traits::identity::Jwk;
use rvoip_uctp::envelope::UctpEnvelope;
use rvoip_uctp::payloads::auth;
#[cfg(feature = "opus")]
use rvoip_uctp::payloads::connection::{ConnectionAnswer, WebRtcSubstrateSetup};
use rvoip_uctp::payloads::connection::{ConnectionOffer, StreamOffer};
use rvoip_uctp::payloads::conversation::{ConversationCreate, ConversationPolicy};
use rvoip_uctp::payloads::session::{SessionEnd, SessionInvite};
use rvoip_uctp::types::MessageType;
use rvoip_websocket::UctpWsClient;
#[cfg(feature = "opus")]
use rvoip_websocket::WebRtcMediaBridge;
use url::Url;

const TENANT: &str = "acme";

/// Bearer tokens the test hands out, each for one subject. Tokens are
/// generated, so no credential is written in the source.
#[derive(Default)]
struct Badges {
    subjects: StdMutex<HashMap<String, String>>,
}

impl Badges {
    fn issue(&self, subject: &str) -> String {
        let token = uuid::Uuid::new_v4().simple().to_string();
        self.subjects
            .lock()
            .unwrap()
            .insert(token.clone(), subject.to_string());
        token
    }

    fn subject(&self, token: &str) -> Result<String, BearerAuthError> {
        self.subjects
            .lock()
            .unwrap()
            .get(token)
            .cloned()
            .ok_or_else(|| BearerAuthError::Invalid("unknown token".into()))
    }
}

#[async_trait]
impl BearerValidator for Badges {
    async fn validate(&self, token: &str) -> Result<IdentityAssurance, BearerAuthError> {
        let subject = self.subject(token)?;
        Ok(IdentityAssurance::Pseudonymous {
            ephemeral_key: Jwk(serde_json::json!({ "kty": "test", "kid": subject })),
        })
    }

    async fn validate_principal(
        &self,
        token: &str,
    ) -> Result<AuthenticatedPrincipal, BearerAuthError> {
        let mut principal = AuthenticatedPrincipal::from_assurance_with_method(
            self.validate(token).await?,
            AuthenticationMethod::Bearer,
        );
        principal.subject = self.subject(token)?;
        principal.tenant = Some(TENANT.into());
        principal.scopes = vec!["*".into()];
        ensure_principal_active(principal)
    }
}

/// One UCTP peer: a WebSocket client that has authenticated.
struct Peer {
    client: Arc<UctpWsClient>,
    inbound: mpsc::Receiver<UctpEnvelope>,
    sid: String,
    wire: String,
}

impl Peer {
    async fn connect(app: &RvoipApp, token: &str) -> Self {
        let addr = app.addresses().uctp.expect("the UCTP listener runs");
        let url = Url::parse(&format!("ws://{addr}")).expect("url");
        let client = UctpWsClient::connect(&url).await.expect("connect");
        Self::authenticate(client, token).await
    }

    async fn authenticate(client: Arc<UctpWsClient>, token: &str) -> Self {
        let inbound = client.take_inbound().expect("inbound");
        let mut peer = Self {
            client,
            inbound,
            sid: String::new(),
            wire: String::new(),
        };
        let hello = UctpEnvelope::new(
            MessageType::AuthHello,
            serde_json::to_value(auth::AuthHello {
                device: auth::Device {
                    id: "dev_app_test".into(),
                    kind: "desktop".into(),
                    platform: "test".into(),
                    sdk_version: "test/0.1".into(),
                },
                auth_methods: vec!["bearer".into()],
                capabilities: serde_json::Value::Object(Default::default()),
            })
            .unwrap(),
        );
        peer.send(hello).await;
        let challenge = peer.next(MessageType::AuthChallenge).await;
        let response = UctpEnvelope::new(
            MessageType::AuthResponse,
            serde_json::to_value(auth::AuthResponse {
                method: "bearer".into(),
                credential: token.into(),
                actor_token: None,
            })
            .unwrap(),
        )
        .with_in_reply_to(challenge.id);
        peer.send(response).await;
        peer.next(MessageType::AuthSession).await;
        peer
    }

    async fn send(&self, envelope: UctpEnvelope) {
        self.client.send(envelope).await.expect("send");
    }

    /// The next envelope of `kind`, skipping others.
    async fn next(&mut self, kind: MessageType) -> UctpEnvelope {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let envelope = self.inbound.recv().await.expect("inbound open");
                if envelope.msg_type == kind {
                    return envelope;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no {kind:?} in time"))
    }

    /// Invite a new Session: a call for a customer, a desk for an employee.
    async fn invite(&mut self) {
        let id = uuid::Uuid::new_v4().simple().to_string();
        self.sid = format!("sess_{id}");
        self.wire = format!("conn_{id}");
        let invite = UctpEnvelope::new(
            MessageType::SessionInvite,
            serde_json::to_value(SessionInvite {
                from: "part_peer".into(),
                to: vec!["part_app".into()],
                medium: "voice".into(),
                intent: "synchronous-engagement".into(),
                capabilities_offer: serde_json::Value::Object(Default::default()),
            })
            .unwrap(),
        )
        .with_cid(format!("conv_{id}"))
        .with_sid(self.sid.clone());
        self.send(invite).await;
    }

    /// Open the Session's connection for messages only.
    async fn offer_text(&self) {
        self.offer("websocket", serde_json::Value::Null).await;
    }

    /// Open the Session's connection with WebRTC media, and wait until the
    /// media is up.
    #[cfg(feature = "opus")]
    async fn offer_media(&mut self) -> Arc<WebRtcMediaBridge> {
        let media = Arc::new(WebRtcMediaBridge::new_offerer().await.expect("offerer"));
        let setup = media.local_substrate_setup().await.expect("offer");
        self.offer("websocket+webrtc", serde_json::to_value(setup).unwrap())
            .await;
        let answer: ConnectionAnswer = self
            .next(MessageType::ConnectionAnswer)
            .await
            .decode_payload()
            .expect("answer");
        let setup: WebRtcSubstrateSetup =
            serde_json::from_value(answer.substrate_setup).expect("the answer carries SDP");
        media
            .set_remote_substrate_setup(setup)
            .await
            .expect("apply answer");
        media
            .wait_connected(Duration::from_secs(15))
            .await
            .expect("media connected");
        media
    }

    async fn offer(&self, substrate: &str, setup: serde_json::Value) {
        let offer = UctpEnvelope::new(
            MessageType::ConnectionOffer,
            serde_json::to_value(ConnectionOffer {
                by_participant: "part_peer".into(),
                substrate: substrate.into(),
                capabilities: serde_json::Value::Object(Default::default()),
                streams_offered: vec![StreamOffer {
                    id: "strm_audio".into(),
                    kind: "audio".into(),
                    direction: "sendrecv".into(),
                    codec_preferences: vec!["opus".into()],
                }],
                substrate_setup: setup,
            })
            .unwrap(),
        )
        .with_sid(self.sid.clone())
        .with_connid(self.wire.clone());
        self.send(offer).await;
    }

    async fn say(&self, text: &str) {
        let message = UctpEnvelope::new(
            MessageType::MessageSend,
            serde_json::json!({
                "msg_id": format!("msg_{}", uuid::Uuid::new_v4().simple()),
                "from": "part_peer",
                "to": "all",
                "content_type": "text/plain",
                "label": "rvoip-messages",
                "body": text,
                "body_encoding": "utf8",
                "attachments": []
            }),
        )
        .with_sid(self.sid.clone())
        .with_connid(self.wire.clone());
        self.send(message).await;
    }

    /// The text of the next message the app sends.
    async fn heard(&mut self) -> String {
        let message = self.next(MessageType::MessageSend).await;
        message.payload["body"]
            .as_str()
            .expect("a text body")
            .to_string()
    }

    async fn hang_up(&self) {
        let end = UctpEnvelope::new(
            MessageType::SessionEnd,
            serde_json::to_value(SessionEnd {
                by: "part_peer".into(),
                reason_code: 0,
                reason: "done".into(),
            })
            .unwrap(),
        )
        .with_sid(self.sid.clone());
        self.send(end).await;
    }

    /// Send a `conversation.*` request and collect its replies.
    async fn ask(&mut self, request: UctpEnvelope) -> Vec<UctpEnvelope> {
        let id = request.id.clone();
        let lists = request.msg_type == MessageType::ConversationList;
        self.send(request).await;
        let mut replies = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let reply = self.inbound.recv().await.expect("inbound open");
                if reply.in_reply_to.as_deref() != Some(id.as_str()) {
                    continue;
                }
                let ends = !(lists && reply.msg_type == MessageType::ConversationOpened);
                replies.push(reply);
                if ends {
                    return;
                }
            }
        })
        .await
        .expect("replies in time");
        replies
    }
}

fn create_conversation() -> UctpEnvelope {
    UctpEnvelope::new(
        MessageType::ConversationCreate,
        serde_json::to_value(ConversationCreate {
            tenant_id: String::new(),
            policy: ConversationPolicy::Persistent,
            idle_close_secs: None,
            metadata: serde_json::json!({}),
            initial_participants: vec![],
        })
        .unwrap(),
    )
}

fn list_conversations() -> UctpEnvelope {
    UctpEnvelope::new(MessageType::ConversationList, serde_json::json!({}))
}

fn close_conversation(cid: &str) -> UctpEnvelope {
    UctpEnvelope::new(MessageType::ConversationClose, serde_json::json!({})).with_cid(cid)
}

fn assert_not_found(replies: &[UctpEnvelope]) {
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].msg_type, MessageType::Error);
    assert_eq!(replies[0].payload["code"], 404);
    assert_eq!(replies[0].payload["reason"], "unknown-cid");
}

async fn eventually_async<F, Fut>(what: &str, mut condition: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    tokio::time::timeout(Duration::from_secs(20), async {
        while !condition().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out: {what}"));
}

/// The next app event that `pick` accepts.
async fn next_event<T>(
    events: &mut broadcast::Receiver<AppEvent>,
    mut pick: impl FnMut(AppEvent) -> Option<T>,
) -> T {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await {
                Ok(event) => {
                    if let Some(found) = pick(event) {
                        return found;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => panic!("app events closed"),
            }
        }
    })
    .await
    .expect("app event in time")
}

async fn accepted(events: &mut broadcast::Receiver<AppEvent>) -> ConnectionId {
    next_event(events, |event| match event.kind {
        AppEventKind::CallAccepted {
            connection_id,
            transport,
        } => {
            assert_eq!(transport, Transport::Uctp);
            Some(connection_id)
        }
        _ => None,
    })
    .await
}

async fn rejected(events: &mut broadcast::Receiver<AppEvent>) -> RejectCause {
    next_event(events, |event| match event.kind {
        AppEventKind::CallRejected { cause, .. } => Some(cause),
        _ => None,
    })
    .await
}

fn the_call(app: &RvoipApp, connection: &ConnectionId) -> Call {
    app.calls()
        .into_iter()
        .find(|call| call.connection_id() == connection)
        .expect("the caller has a live call")
}

/// The employee's active UCTP connection, if the directory has one.
async fn desk_of(app: &RvoipApp, employee: &str) -> Option<ConnectionId> {
    match app.resolve_employee_voice_contact(employee).await {
        Ok(ResolvedVoiceContact::ActiveConnection {
            transport: Transport::Uctp,
            connection_id,
        }) => Some(connection_id),
        _ => None,
    }
}

fn desks(app: &RvoipApp) -> usize {
    app.state.uctp.as_ref().expect("UCTP runs").desk_count()
}

/// An app with a UCTP listener on loopback. `alice` is an employee; everyone
/// else is a customer.
async fn uctp_app(badges: &Arc<Badges>) -> RvoipApp {
    RvoipApp::builder()
        .uctp(UctpConfig::websocket(
            "127.0.0.1:0",
            Arc::clone(badges) as Arc<dyn BearerValidator>,
        ))
        .uctp_role(|principal| {
            if principal.subject == "alice" {
                Role::Employee
            } else {
                Role::Customer
            }
        })
        .customers(CustomerPolicy::only([Transport::Uctp]))
        .employees(EmployeePolicy::named(["alice"]))
        .on_message(|call, message| async move {
            if message.text == "ping" {
                call.send_text("pong").await?;
            }
            Ok(())
        })
        .build()
        .await
        .expect("build the app")
}

/// Wait until core holds nothing for the app: no Conversation, Session or
/// connection.
async fn assert_core_empty(app: &RvoipApp) {
    let core = app.orchestrator();
    eventually_async("core releases everything", || {
        let core = Arc::clone(&core);
        async move {
            core.live_conversation_ids().is_empty() && core.connection_id_budget_usage().0 == 0
        }
    })
    .await;
}

#[tokio::test]
async fn the_uctp_listener_needs_tls_off_loopback() {
    let badges: Arc<dyn BearerValidator> = Arc::new(Badges::default());
    let refused = RvoipApp::builder()
        .uctp(UctpConfig::websocket("0.0.0.0:0", Arc::clone(&badges)))
        .build()
        .await;
    match refused {
        Err(AppError::Policy(reason)) => assert!(reason.contains("TLS"), "{reason}"),
        Err(other) => panic!("expected a policy error, got {other}"),
        Ok(_) => panic!("plain WebSocket off loopback must be refused"),
    }

    let app = RvoipApp::builder()
        .uctp(UctpConfig::websocket("0.0.0.0:0", Arc::clone(&badges)).allow_plaintext())
        .build()
        .await
        .expect("plaintext behind a TLS terminator");
    let addr = app.addresses().uctp.expect("UCTP address");
    assert_ne!(addr.port(), 0);
    assert!(app.uctp_adapter().is_some());

    let unconfigured = RvoipApp::builder().build().await.expect("no UCTP");
    assert!(unconfigured.addresses().uctp.is_none());
    assert!(unconfigured.uctp_adapter().is_none());
    assert!(unconfigured.state.uctp.is_none());
}

#[tokio::test]
async fn the_uctp_listener_serves_tls() {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let (cert, key) =
        rvoip_uctp::substrate::tls::self_signed_for_dev(&["localhost".into()]).expect("cert");
    let tls = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .expect("protocol versions")
        .with_no_client_auth()
        .with_single_cert(vec![cert.clone()], key)
        .expect("server TLS");
    let badges = Arc::new(Badges::default());
    let token = badges.issue("carol");
    let app = RvoipApp::builder()
        .uctp(
            UctpConfig::websocket(
                "127.0.0.1:0",
                Arc::clone(&badges) as Arc<dyn BearerValidator>,
            )
            .tls(Arc::new(tls)),
        )
        .build()
        .await
        .expect("wss listener");
    let port = app.addresses().uctp.expect("UCTP address").port();

    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert).expect("trust the test certificate");
    let client_tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    let url = Url::parse(&format!("wss://localhost:{port}")).expect("url");
    let client = UctpWsClient::connect_with_tls(&url, Arc::new(client_tls))
        .await
        .expect("connect over wss");
    // A bearer handshake over TLS.
    let _peer = Peer::authenticate(client, &token).await;
}

#[tokio::test]
async fn a_uctp_customer_is_a_call() {
    let badges = Arc::new(Badges::default());
    let app = uctp_app(&badges).await;
    let mut events = app.subscribe_events();
    let mut carol = Peer::connect(&app, &badges.issue("carol")).await;

    carol.invite().await;
    let connection = accepted(&mut events).await;
    carol.offer_text().await;
    carol.say("ping").await;
    assert_eq!(carol.heard().await, "pong");
    let call = the_call(&app, &connection);
    assert_eq!(call.caller().transport(), Transport::Uctp);
    let principal = call.caller().principal().expect("an authenticated caller");
    assert_eq!(principal.tenant.as_deref(), Some(TENANT));
    assert_eq!(desks(&app), 0);

    carol.hang_up().await;
    assert!(matches!(call.ended().await, CallEndReason::CallerLeft(_)));
    eventually_async("the call is released", || async { app.call_count() == 0 }).await;
    assert_core_empty(&app).await;
}

#[tokio::test]
async fn uctp_customers_need_the_customer_policy() {
    let badges = Arc::new(Badges::default());
    let app = RvoipApp::builder()
        .uctp(UctpConfig::websocket(
            "127.0.0.1:0",
            Arc::clone(&badges) as Arc<dyn BearerValidator>,
        ))
        .build()
        .await
        .expect("build");
    let mut events = app.subscribe_events();
    let mut carol = Peer::connect(&app, &badges.issue("carol")).await;
    carol.invite().await;
    assert_eq!(rejected(&mut events).await, RejectCause::Transport);
    carol.next(MessageType::SessionReject).await;
    assert_eq!(app.call_count(), 0);
}

#[tokio::test]
async fn a_uctp_employee_joins_the_directory_and_never_becomes_a_call() {
    let badges = Arc::new(Badges::default());
    let app = uctp_app(&badges).await;
    let mut events = app.subscribe_events();
    let mut alice = Peer::connect(&app, &badges.issue("alice")).await;

    alice.invite().await;
    eventually_async("alice is in the directory", || async {
        desk_of(&app, "alice").await.is_some()
    })
    .await;
    assert_eq!(app.call_count(), 0);
    assert_eq!(desks(&app), 1);
    assert_eq!(
        app.state.call_slots.available_permits(),
        DEFAULT_MAX_CALLS,
        "an employee takes no call slot"
    );

    alice.hang_up().await;
    eventually_async("alice leaves the directory", || async {
        desk_of(&app, "alice").await.is_none()
    })
    .await;
    eventually_async("her desk is closed", || async { desks(&app) == 0 }).await;
    assert_core_empty(&app).await;
    // Nothing about alice was ever a call.
    while let Ok(event) = events.try_recv() {
        assert!(
            !matches!(
                event.kind,
                AppEventKind::CallAccepted { .. } | AppEventKind::CallEnded { .. }
            ),
            "an employee became a call: {event:?}"
        );
    }
}

#[tokio::test]
async fn employees_the_app_does_not_allow_are_turned_away() {
    let badges = Arc::new(Badges::default());
    let app = RvoipApp::builder()
        .uctp(UctpConfig::websocket(
            "127.0.0.1:0",
            Arc::clone(&badges) as Arc<dyn BearerValidator>,
        ))
        .uctp_role(|principal| match principal.subject.as_str() {
            "mallory" => Role::Employee,
            "panic" => panic!("requested by the test"),
            _ => Role::Customer,
        })
        .customers(CustomerPolicy::only([Transport::Uctp]))
        .employees(EmployeePolicy::named(["alice"]))
        .build()
        .await
        .expect("build");
    let mut events = app.subscribe_events();

    let mut mallory = Peer::connect(&app, &badges.issue("mallory")).await;
    mallory.invite().await;
    assert_eq!(rejected(&mut events).await, RejectCause::Employee);
    mallory.next(MessageType::SessionReject).await;

    let mut panicky = Peer::connect(&app, &badges.issue("panic")).await;
    panicky.invite().await;
    assert_eq!(rejected(&mut events).await, RejectCause::Employee);
    panicky.next(MessageType::SessionReject).await;

    assert_eq!(app.call_count(), 0);
    assert_eq!(desks(&app), 0);
    assert!(desk_of(&app, "mallory").await.is_none());
}

/// Bridging needs the media of both peers, which is WebRTC carrying Opus.
#[cfg(feature = "opus")]
#[tokio::test]
async fn a_uctp_employee_is_bridged_and_stays_when_the_call_ends() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let badges = Arc::new(Badges::default());
    let app = uctp_app(&badges).await;
    let mut events = app.subscribe_events();

    let mut alice = Peer::connect(&app, &badges.issue("alice")).await;
    alice.invite().await;
    eventually_async("alice is in the directory", || async {
        desk_of(&app, "alice").await.is_some()
    })
    .await;
    let _alice_media = alice.offer_media().await;
    let alice_connection = desk_of(&app, "alice").await.expect("alice's connection");

    let mut carol = Peer::connect(&app, &badges.issue("carol")).await;
    carol.invite().await;
    let carol_connection = accepted(&mut events).await;
    let _carol_media = carol.offer_media().await;
    let call = the_call(&app, &carol_connection);

    let leg = call.connect_employee("alice").await.expect("bridge alice");
    assert_eq!(leg.employee_connection(), &alice_connection);
    assert_eq!(app.call_count(), 1, "alice is not a call");

    carol.hang_up().await;
    assert!(matches!(leg.ended().await, LegEndReason::CallEnded));
    eventually_async("carol's call is released", || async {
        app.call_count() == 0
    })
    .await;
    // Alice was only unbridged: she is still at her desk.
    assert_eq!(desk_of(&app, "alice").await, Some(alice_connection.clone()));
    assert!(app
        .orchestrator()
        .connection_transport(&alice_connection)
        .is_ok());

    let outcome = app.drain_for_shutdown(Duration::from_secs(20)).await;
    assert!(outcome.completed, "{outcome:?}");
    assert_eq!(desks(&app), 0);
    assert!(desk_of(&app, "alice").await.is_none());
    assert_core_empty(&app).await;
}

#[tokio::test]
async fn a_uctp_customer_cannot_reach_another_peers_conversations() {
    let badges = Arc::new(Badges::default());
    let app = uctp_app(&badges).await;
    let mut events = app.subscribe_events();

    let mut carol = Peer::connect(&app, &badges.issue("carol")).await;
    carol.invite().await;
    let carol_call = the_call(&app, &accepted(&mut events).await);
    let mut dave = Peer::connect(&app, &badges.issue("dave")).await;
    dave.invite().await;
    let dave_call = the_call(&app, &accepted(&mut events).await);

    // Carol opens a Conversation of her own.
    let opened = carol.ask(create_conversation()).await;
    assert_eq!(opened[0].msg_type, MessageType::ConversationOpened);
    let carols = opened[0].cid.clone().expect("cid");

    // Dave sees none of it, and cannot close Carol's Conversation or the
    // one the app opened for Carol's call.
    let listed = dave.ask(list_conversations()).await;
    assert_eq!(listed.len(), 1, "only the closing ack");
    assert_eq!(listed[0].msg_type, MessageType::Ack);
    for cid in [carols.clone(), carol_call.conversation_id().to_string()] {
        assert_not_found(&dave.ask(close_conversation(&cid)).await);
    }
    // A caller cannot close its own call's Conversation either: the app
    // owns it.
    assert_not_found(
        &dave
            .ask(close_conversation(&dave_call.conversation_id().to_string()))
            .await,
    );

    // Carol sees only her own.
    let listed = carol.ask(list_conversations()).await;
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].cid.as_deref(), Some(carols.as_str()));

    // Both calls are untouched.
    assert_eq!(app.call_count(), 2);
    assert_eq!(carol_call.state(), CallState::Active);
    assert_eq!(dave_call.state(), CallState::Active);
    assert!(app
        .orchestrator()
        .conversation(carol_call.conversation_id())
        .is_some());
}

#[tokio::test]
async fn draining_closes_the_uctp_port_and_shutdown_disconnects_every_peer() {
    let badges = Arc::new(Badges::default());
    let app = uctp_app(&badges).await;
    let addr = app.addresses().uctp.expect("UCTP address");
    let mut events = app.subscribe_events();

    let mut alice = Peer::connect(&app, &badges.issue("alice")).await;
    alice.invite().await;
    eventually_async("alice is in the directory", || async {
        desk_of(&app, "alice").await.is_some()
    })
    .await;
    let mut carol = Peer::connect(&app, &badges.issue("carol")).await;
    carol.invite().await;
    let call = the_call(&app, &accepted(&mut events).await);
    carol.offer_text().await;

    let outcome = app.drain(Duration::from_secs(5)).await;
    assert_eq!(outcome.calls_remaining, 1);
    eventually_async("the port is closed", || async {
        tokio::net::TcpStream::connect(addr).await.is_err()
    })
    .await;
    // Connected peers stay: the call goes on and alice is still reachable.
    carol.say("ping").await;
    assert_eq!(carol.heard().await, "pong");
    assert!(desk_of(&app, "alice").await.is_some());
    // A new invite on an existing connection is refused.
    let first_sid = carol.sid.clone();
    carol.invite().await;
    assert_eq!(rejected(&mut events).await, RejectCause::Draining);
    carol.next(MessageType::SessionReject).await;
    carol.sid = first_sid;

    let outcome = app.drain_for_shutdown(Duration::from_secs(20)).await;
    assert!(outcome.completed, "{outcome:?}");
    assert_eq!(outcome.calls_remaining, 0);
    assert_eq!(outcome.remaining_tasks, 0);
    assert!(matches!(call.ended().await, CallEndReason::SessionEnded));
    assert_eq!(desks(&app), 0);
    assert!(desk_of(&app, "alice").await.is_none());
    // Every peer was disconnected.
    for peer in [&mut alice, &mut carol] {
        tokio::time::timeout(Duration::from_secs(10), async {
            while peer.inbound.recv().await.is_some() {}
        })
        .await
        .expect("the peer is disconnected");
    }
}

#[tokio::test]
async fn dropping_the_app_stops_the_uctp_listener() {
    let badges = Arc::new(Badges::default());
    let app = uctp_app(&badges).await;
    let addr = app.addresses().uctp.expect("UCTP address");
    let mut alice = Peer::connect(&app, &badges.issue("alice")).await;
    alice.invite().await;
    eventually_async("alice is in the directory", || async {
        desk_of(&app, "alice").await.is_some()
    })
    .await;
    let core = app.orchestrator();

    drop(app);
    eventually_async("the port is closed", || async {
        tokio::net::TcpStream::connect(addr).await.is_err()
    })
    .await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while alice.inbound.recv().await.is_some() {}
    })
    .await
    .expect("alice is disconnected");
    eventually_async("alice's desk is released", || {
        let core = Arc::clone(&core);
        async move { core.live_conversation_ids().is_empty() }
    })
    .await;
}
