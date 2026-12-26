//! AI agents on a call.

use super::*;
use rvoip_core::commands::AiAttachOptions;
use rvoip_core::harness::{
    AsrConfig, AsrProvider, AsrResult, AsrStream, DialogAction, DialogContext, DialogProvider,
    DialogSession, TtsPlayback, TtsProvider, TtsRequest,
};
use rvoip_core::stream::MediaFrame;
use tokio::sync::Notify;

/// Providers for an agent that listens, and fails when it is told to.
#[derive(Default)]
struct Script {
    fail: Notify,
    sessions: AtomicUsize,
}

struct Providers(Arc<Script>);

#[async_trait::async_trait]
impl AsrProvider for Providers {
    async fn open_stream(&self, _: ConnectionId, _: AsrConfig) -> CoreResult<Box<dyn AsrStream>> {
        Ok(Box::new(Providers(Arc::clone(&self.0))))
    }
}

#[async_trait::async_trait]
impl AsrStream for Providers {
    async fn push(&self, _: MediaFrame) -> CoreResult<()> {
        Ok(())
    }
    async fn next(&self) -> Option<AsrResult> {
        self.0.fail.notified().await;
        Some(AsrResult {
            stream_id: rvoip_core::ids::StreamId::new(),
            speaker: None,
            text: "hello".into(),
            confidence: 1.0,
            is_final: true,
        })
    }
    async fn close(&self) -> CoreResult<()> {
        Ok(())
    }
}

struct Session(Arc<Script>);

impl Drop for Session {
    fn drop(&mut self) {
        self.0.sessions.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl DialogProvider for Providers {
    async fn open(&self, _: DialogContext) -> CoreResult<Box<dyn DialogSession>> {
        self.0.sessions.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(Session(Arc::clone(&self.0))))
    }
}

#[async_trait::async_trait]
impl DialogSession for Session {
    async fn turn(&mut self, _: &AsrResult) -> CoreResult<DialogAction> {
        Err(RvoipError::InvalidState("the model is down"))
    }
}

#[async_trait::async_trait]
impl TtsProvider for Providers {
    async fn synthesize(&self, _: TtsRequest) -> CoreResult<Box<dyn TtsPlayback>> {
        Err(RvoipError::InvalidState("this agent never speaks"))
    }
}

/// An app with the agent's providers and a user, alice, and a caller on it.
struct Fixture {
    app: RvoipApp,
    script: Arc<Script>,
    call: Call,
    phone: Arc<UnifiedCoordinator>,
    leg: rvoip_sip::SessionId,
    password: String,
}

impl Fixture {
    async fn new() -> Self {
        let password = registrar_password();
        let app = RvoipApp::builder()
            .callers(CallerPolicy::sip_only())
            .sip(
                sip_callers()
                    .allow(Role::User, [Capability::Voice])
                    .registrar_users([("alice", password.as_str())]),
            )
            .users(UserPolicy::named(["alice"]))
            .build()
            .await
            .expect("build SIP app");
        let script = Arc::new(Script::default());
        let providers = Arc::new(Providers(Arc::clone(&script)));
        let core = app.orchestrator();
        core.register_asr_provider("bot", providers.clone());
        core.register_tts_provider("bot", providers.clone());
        core.register_dialog_provider("bot", providers);

        let mut events = app.subscribe_events();
        let gateway = app.addresses().sip.expect("SIP listener");
        let (phone, phone_addr) = sip_endpoint("caller").await;
        let leg = invite(&phone, phone_addr, gateway).await;
        let connection = next_accepted(&mut events).await;
        answered(&phone, &leg).await;
        let call = the_call(&app, &connection);
        Self {
            app,
            script,
            call,
            phone,
            leg,
            password,
        }
    }

    async fn agent(&self) -> ConnectedAgent {
        self.call.connect_agent(bot()).await.expect("agent joins")
    }

    async fn no_agent_is_left(&self) {
        let core = self.app.orchestrator();
        eventually("the agent is released", || {
            core.ai_attachment_count() == 0
                && self.script.sessions.load(Ordering::SeqCst) == 0
                && self.app.state.agents.is_empty()
        })
        .await;
    }

    async fn finish(self) {
        self.call.end(EndReason::Normal).await.expect("hang up");
        self.no_agent_is_left().await;
        assert_nothing_held(&self.app, DEFAULT_MAX_CALLS).await;
        let _ = self.phone.shutdown_gracefully(None).await;
    }
}

fn bot() -> Agent {
    Agent::from_providers(AiAttachOptions::new("bot"))
}

async fn ended(agent: &ConnectedAgent) -> AgentEndReason {
    tokio::time::timeout(Duration::from_secs(10), agent.ended())
        .await
        .expect("the agent leaves")
}

#[tokio::test]
async fn an_agent_joins_once_and_can_be_taken_off() {
    let fixture = Fixture::new().await;
    let agent = fixture.agent().await;
    assert!(!agent.is_ended());
    assert!(matches!(
        fixture.call.connect_agent(bot()).await,
        Err(AppError::Policy(_))
    ));
    agent.hang_up().await.expect("take it off");
    assert_eq!(ended(&agent).await, AgentEndReason::HungUp);
    fixture.no_agent_is_left().await;
    // The caller is still here, and can have another.
    fixture.agent().await;
    fixture.finish().await;
}

#[tokio::test]
async fn a_failing_agent_leaves_the_caller_to_the_handler() {
    let fixture = Fixture::new().await;
    let agent = fixture.agent().await;
    fixture.script.fail.notify_one();
    assert_eq!(ended(&agent).await, AgentEndReason::Failed);
    fixture.call.hold().await.expect("the caller is still here");
    fixture.finish().await;
}

#[tokio::test]
async fn an_agent_leaves_with_its_caller() {
    let fixture = Fixture::new().await;
    let mut events = fixture.app.subscribe_events();
    let agent = fixture.agent().await;
    fixture
        .phone
        .bye(&fixture.leg)
        .send()
        .await
        .expect("the caller hangs up");
    assert_eq!(ended(&agent).await, AgentEndReason::CallEnded);
    let kinds: Vec<_> = events_until_ended(&mut events, *fixture.call.id())
        .await
        .into_iter()
        .map(|event| event.kind)
        .collect();
    let position = |wanted: fn(&AppEventKind) -> bool| kinds.iter().position(wanted);
    let joined = position(|kind| matches!(kind, AppEventKind::AgentConnected));
    let left = position(|kind| matches!(kind, AppEventKind::AgentLeft { .. }));
    assert!(joined.expect("joined") < left.expect("left"), "{kinds:?}");
    assert!(matches!(kinds.last(), Some(AppEventKind::CallEnded { .. })));
    fixture.finish().await;
}

#[tokio::test]
async fn an_agent_hands_the_caller_to_a_user() {
    let fixture = Fixture::new().await;
    let gateway = fixture.app.addresses().sip.expect("SIP listener");
    let (alice, answer) = user(gateway, &fixture.password, true).await;
    let agent = fixture.agent().await;
    let leg = fixture
        .call
        .connect_user("alice")
        .await
        .expect("alice answers");
    assert_eq!(ended(&agent).await, AgentEndReason::HungUp);
    assert!(!leg.is_ended());
    assert!(matches!(
        fixture.call.connect_agent(bot()).await,
        Err(AppError::Policy(_))
    ));
    fixture.finish().await;
    answer.abort();
    let _ = alice.shutdown_gracefully(None).await;
}

#[tokio::test]
async fn an_agent_stays_when_the_user_declines() {
    let fixture = Fixture::new().await;
    let gateway = fixture.app.addresses().sip.expect("SIP listener");
    let (alice, answer) = user(gateway, &fixture.password, false).await;
    let agent = fixture.agent().await;
    assert!(fixture.call.connect_user("alice").await.is_err());
    assert!(!agent.is_ended(), "the caller still has the agent");
    fixture.finish().await;
    answer.abort();
    let _ = alice.shutdown_gracefully(None).await;
}

#[tokio::test]
async fn an_unknown_agent_is_an_error() {
    let fixture = Fixture::new().await;
    let unknown = Agent::from_providers(AiAttachOptions::new("nobody"));
    assert!(matches!(
        fixture.call.connect_agent(unknown).await,
        Err(AppError::Core(_))
    ));
    fixture.finish().await;
}

/// A local server in Vapi's place.
#[cfg(feature = "vapi")]
#[tokio::test]
async fn a_vapi_agent_leaves_the_caller_to_a_user() {
    use axum::extract::ws::{WebSocket, WebSocketUpgrade};
    use rvoip_vapi::{VapiAdapter, VapiApiKey, VapiAssistant, VapiCallOptions, VapiConfig};

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind Vapi");
    let addr = listener.local_addr().expect("Vapi address");
    let server = tokio::spawn(async move {
        let create = move || async move {
            axum::Json(serde_json::json!({
                "id": "call-1",
                "status": "queued",
                "transport": { "websocketCallUrl": format!("ws://{addr}/transport") },
            }))
        };
        let listen = |upgrade: WebSocketUpgrade| async {
            upgrade.on_upgrade(|mut socket: WebSocket| async move {
                while let Some(Ok(_)) = socket.recv().await {}
            })
        };
        let routes = Router::new()
            .route("/call", axum::routing::post(create))
            .route("/transport", get(listen));
        axum::serve(listener, routes).await.expect("serve Vapi");
    });
    let key = VapiApiKey::new(registrar_password()).expect("generated key");
    let config = VapiConfig::new(key)
        .with_api_base(format!("http://{addr}/").parse().expect("API base"))
        .with_loopback_test_transport();
    let vapi = VapiAdapter::new(config).expect("Vapi adapter");
    let hosted = || {
        Agent::vapi(
            Arc::clone(&vapi),
            VapiCallOptions::new(VapiAssistant::saved("assistant")),
        )
    };

    let fixture = Fixture::new().await;
    let gateway = fixture.app.addresses().sip.expect("SIP listener");
    let (alice, answer) = user(gateway, &fixture.password, true).await;

    let agent = fixture
        .call
        .connect_agent(hosted())
        .await
        .expect("the hosted agent joins");
    assert!(agent.vapi_call().is_some());
    agent.hang_up().await.expect("take it off");
    assert_eq!(ended(&agent).await, AgentEndReason::HungUp);

    let agent = fixture
        .call
        .connect_agent(hosted())
        .await
        .expect("another joins");
    fixture
        .call
        .connect_user("alice")
        .await
        .expect("alice answers");
    assert_eq!(ended(&agent).await, AgentEndReason::HungUp);
    eventually("Vapi calls end", || vapi.call_count() == 0).await;

    fixture.finish().await;
    answer.abort();
    let _ = alice.shutdown_gracefully(None).await;
    server.abort();
}
