//! Shared application-profile wire vectors (`tests/vectors/application_profile`).
//!
//! The same files are consumed by `sdk/uctp-js/test/vectors.test.mjs`; this
//! suite proves the coordinator produces every reply they describe.
use async_trait::async_trait;
use rvoip_auth_core::{bearer_stub, AuthenticatedPrincipal, BearerAuthError, BearerValidator};
use rvoip_core::identity::IdentityAssurance;
use rvoip_uctp::{
    application::{ApplicationContext, ApplicationError, ApplicationHandler},
    envelope::UctpEnvelope,
    payloads::auth,
    state::{UctpCoordinator, UctpCoordinatorCaps, UctpSessionEvent, ENVELOPE_CHANNEL_CAP},
    types::MessageType,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::Duration;
use tokio::sync::mpsc;

struct VectorHandler {
    profile: &'static str,
    on_handle: Value,
    compare_replay: bool,
    handles: AtomicUsize,
    replays: AtomicUsize,
    stored: Mutex<HashMap<String, (UctpEnvelope, UctpEnvelope)>>,
}

#[async_trait]
impl ApplicationHandler for VectorHandler {
    fn profile(&self) -> &'static str {
        self.profile
    }

    async fn handle(
        &self,
        _context: ApplicationContext,
        request: UctpEnvelope,
    ) -> Result<UctpEnvelope, ApplicationError> {
        let call = self.handles.fetch_add(1, Ordering::SeqCst);
        if self.on_handle == "panic-once" && call == 0 {
            panic!("vector handler panics on its first call");
        }
        if self.on_handle == "never-complete" {
            return std::future::pending().await;
        }
        if let Some(error) = self.on_handle.get("error") {
            return Err(ApplicationError::new(
                error["code"].as_u64().unwrap() as u16,
                error["reason"].as_str().unwrap(),
            ));
        }
        let fallback = json!({"type": "ack", "payload": {"accepted": true}});
        let reply = self.on_handle.get("reply").unwrap_or(&fallback);
        let reply = UctpEnvelope::new(
            serde_json::from_value(reply["type"].clone()).unwrap(),
            reply["payload"].clone(),
        );
        self.stored
            .lock()
            .unwrap()
            .insert(request.id.clone(), (request, reply.clone()));
        Ok(reply)
    }

    async fn replay(
        &self,
        _context: ApplicationContext,
        request: UctpEnvelope,
    ) -> Result<UctpEnvelope, ApplicationError> {
        self.replays.fetch_add(1, Ordering::SeqCst);
        if !self.compare_replay {
            return Err(ApplicationError::new(409, "duplicate-request"));
        }
        let stored = self.stored.lock().unwrap();
        let (old, reply) = stored
            .get(&request.id)
            .ok_or_else(|| ApplicationError::new(409, "no-stored-outcome"))?;
        if old.payload != request.payload
            || old.cid != request.cid
            || old.sid != request.sid
            || old.connid != request.connid
        {
            return Err(ApplicationError::new(409, "request-content-changed"));
        }
        Ok(reply.clone())
    }
}

struct Scoped(Vec<String>);

#[async_trait]
impl BearerValidator for Scoped {
    async fn validate(&self, token: &str) -> Result<IdentityAssurance, BearerAuthError> {
        Ok(self.validate_principal(token).await?.assurance)
    }
    async fn validate_principal(
        &self,
        token: &str,
    ) -> Result<AuthenticatedPrincipal, BearerAuthError> {
        let mut principal = bearer_stub().validate_principal(token).await?;
        principal.scopes = self.0.clone();
        Ok(principal)
    }
}

struct Peer {
    coordinator: Arc<UctpCoordinator>,
    input: mpsc::Sender<UctpEnvelope>,
    output: mpsc::Receiver<UctpEnvelope>,
    /// Held so the coordinator's event channel stays open.
    _events: mpsc::Receiver<UctpSessionEvent>,
}

impl Peer {
    async fn receive(&mut self) -> UctpEnvelope {
        tokio::time::timeout(Duration::from_secs(3), self.output.recv())
            .await
            .expect("reply within 3 s")
            .expect("output open")
    }

    async fn exchange(&mut self, request: UctpEnvelope) -> UctpEnvelope {
        let id = request.id.clone();
        self.input.send(request).await.unwrap();
        let reply = self.receive().await;
        assert_eq!(reply.in_reply_to.as_deref(), Some(id.as_str()));
        reply
    }

    async fn authenticate(&mut self) -> Value {
        let hello = UctpEnvelope::new(
            MessageType::AuthHello,
            serde_json::to_value(auth::AuthHello {
                device: auth::Device {
                    id: "dev_vectors".into(),
                    kind: "desktop".into(),
                    platform: "test".into(),
                    sdk_version: "test/1".into(),
                },
                auth_methods: vec!["bearer".into()],
                capabilities: json!({}),
            })
            .unwrap(),
        );
        let challenge = self.exchange(hello).await;
        assert_eq!(challenge.msg_type, MessageType::AuthChallenge);
        let response = UctpEnvelope::new(
            MessageType::AuthResponse,
            serde_json::to_value(auth::AuthResponse {
                method: "bearer".into(),
                credential: "vector-token".into(),
                actor_token: None,
            })
            .unwrap(),
        )
        .with_in_reply_to(challenge.id.clone());
        assert_eq!(
            self.exchange(response).await.msg_type,
            MessageType::AuthSession
        );
        challenge.payload["server_capabilities"].clone()
    }
}

fn start(server: &Value) -> (Peer, Option<Arc<VectorHandler>>) {
    let (input, in_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let (output, out_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let (events, events_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let bearer: Arc<dyn BearerValidator> = match server.get("principal_scopes") {
        Some(scopes) => Arc::new(Scoped(serde_json::from_value(scopes.clone()).unwrap())),
        None => bearer_stub(),
    };
    let mut caps = UctpCoordinatorCaps::default();
    let overrides = server.get("caps").cloned().unwrap_or(json!({}));
    if overrides.get("replay_protection") == Some(&json!(false)) {
        caps.replay_protection = None;
    }
    if let Some(ms) = overrides["application_handler_timeout_ms"].as_u64() {
        caps.application_handler_timeout = Duration::from_millis(ms);
    }
    if let Some(n) = overrides["application_handler_concurrency"].as_u64() {
        caps.application_handler_concurrency = n as usize;
    }
    let coordinator = UctpCoordinator::start_full_with_caps(
        "websocket",
        in_rx,
        output,
        events,
        bearer,
        Arc::new(rvoip_uctp::state::default_v0_descriptor()),
        rvoip_uctp::state::rejecting_handler(),
        caps,
    );
    let handler = server["handler"].as_object().map(|spec| {
        let handler = Arc::new(VectorHandler {
            profile: Box::leak(
                spec["profile"]
                    .as_str()
                    .unwrap()
                    .to_owned()
                    .into_boxed_str(),
            ),
            on_handle: spec["on_handle"].clone(),
            compare_replay: spec["replay"] == "compare-content",
            handles: AtomicUsize::new(0),
            replays: AtomicUsize::new(0),
            stored: Mutex::new(HashMap::new()),
        });
        coordinator.set_application_handler(handler.clone());
        handler
    });
    (
        Peer {
            coordinator,
            input,
            output: out_rx,
            _events: events_rx,
        },
        handler,
    )
}

/// Strip the fields the server mints for every envelope.
fn without_id_and_ts(mut envelope: Value) -> Value {
    let object = envelope.as_object_mut().expect("envelope object");
    object.remove("id");
    object.remove("ts");
    envelope
}

fn assert_subset(name: &str, actual: &Value, expected: &Value) {
    for (key, value) in expected.as_object().unwrap() {
        assert_eq!(&actual[key], value, "{name}: payload.{key}");
    }
}

async fn run(path: PathBuf) {
    let vector: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let name = vector["name"].as_str().unwrap().to_owned();
    let (mut peer, handler) = start(&vector["server"]);
    let mut authenticated = false;
    for step in vector["steps"].as_array().unwrap() {
        let before_auth = step["phase"] == "before_auth";
        if !before_auth && !authenticated {
            let caps = peer.authenticate().await;
            match vector["advertisement"].as_object() {
                Some(expected) => assert_subset(&name, &caps, &Value::Object(expected.clone())),
                None => assert!(caps.get("application_profiles").is_none(), "{name}"),
            }
            authenticated = true;
        }
        let request: UctpEnvelope = serde_json::from_value(step["send"].clone()).unwrap();
        if step["compare_with_profile_removed"] == true {
            let mut plain = request.clone();
            plain.id = format!("{}_plain", request.id);
            plain.payload.as_object_mut().unwrap().remove("profile");
            let plain_reply = peer.exchange(plain).await;
            let reply = peer.exchange(request).await;
            assert_eq!(reply.msg_type, plain_reply.msg_type, "{name}");
            assert_eq!(reply.payload, plain_reply.payload, "{name}");
            assert_ne!(reply.payload["code"], 501, "{name}");
            continue;
        }
        let expect = &step["expect"];
        if expect.is_null() {
            peer.input.send(request).await.unwrap();
            continue;
        }
        let reply = peer.exchange(request.clone()).await;
        // The whole reply envelope is pinned except its own fresh id and ts.
        assert_eq!(
            without_id_and_ts(serde_json::to_value(&reply).unwrap()),
            without_id_and_ts(expect.clone()),
            "{name}: reply envelope"
        );
    }
    let calls = &vector["handler_calls"];
    let (handles, replays) = (
        calls["handle"].as_u64().unwrap(),
        calls["replay"].as_u64().unwrap(),
    );
    let counts = || {
        handler.as_ref().map_or((0, 0), |h| {
            (
                h.handles.load(Ordering::SeqCst) as u64,
                h.replays.load(Ordering::SeqCst) as u64,
            )
        })
    };
    // Concurrent dispatch runs handlers on spawned tasks; give them a moment.
    for _ in 0..100 {
        if counts() == (handles, replays) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(counts(), (handles, replays), "{name}: handler calls");
    peer.coordinator.shutdown().await;
}

#[tokio::test]
async fn application_profile_vectors() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/vectors/application_profile");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    files.sort();
    assert!(
        files.len() >= 14,
        "vector files missing from {}",
        dir.display()
    );
    for file in files {
        run(file).await;
    }
}
