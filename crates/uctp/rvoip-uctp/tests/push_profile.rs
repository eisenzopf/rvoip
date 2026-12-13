//! The `rvoip.push/1` application profile and `PushDeliveryHook`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use rvoip_auth_core::{
    AuthenticatedPrincipal, AuthenticationMethod, BearerAuthError, BearerValidator,
};
use rvoip_core::identity::IdentityAssurance;
use rvoip_core::ids::IdentityId;
use rvoip_uctp::envelope::UctpEnvelope;
use rvoip_uctp::payloads::auth;
use rvoip_uctp::push::{
    PushDeliveryError, PushDeliveryHook, PushNotification, PushProfileHandler, PushRegistration,
    PUSH_PROFILE,
};
use rvoip_uctp::state::{UctpCoordinator, ENVELOPE_CHANNEL_CAP};
use rvoip_uctp::types::MessageType;
use serde_json::{json, Value};
use tokio::sync::mpsc;

/// Grants `scopes` to a fixed principal.
struct Validator {
    scopes: Vec<String>,
}

impl Validator {
    fn principal(&self) -> AuthenticatedPrincipal {
        let identity = IdentityId::from_string("user:alice");
        AuthenticatedPrincipal {
            subject: "user:alice".into(),
            tenant: Some("tenant-a".into()),
            scopes: self.scopes.clone(),
            issuer: Some("https://issuer.example".into()),
            expires_at: None,
            method: AuthenticationMethod::Bearer,
            assurance: IdentityAssurance::UserAuthorized {
                identity: identity.clone(),
                user_id: identity,
                scopes: self.scopes.clone(),
            },
        }
    }
}

#[async_trait]
impl BearerValidator for Validator {
    async fn validate(&self, token: &str) -> Result<IdentityAssurance, BearerAuthError> {
        Ok(self.validate_principal(token).await?.assurance)
    }

    async fn validate_principal(
        &self,
        token: &str,
    ) -> Result<AuthenticatedPrincipal, BearerAuthError> {
        if token.is_empty() {
            return Err(BearerAuthError::Empty);
        }
        Ok(self.principal())
    }
}

#[derive(Debug, Default)]
struct RecordingHook {
    delivered: Mutex<Vec<(String, Value)>>,
    fail_with: Mutex<Option<PushDeliveryError>>,
}

#[async_trait]
impl PushDeliveryHook for RecordingHook {
    async fn deliver(
        &self,
        registration: &PushRegistration,
        notification: &PushNotification,
    ) -> Result<(), PushDeliveryError> {
        if let Some(error) = self.fail_with.lock().unwrap().clone() {
            return Err(error);
        }
        self.delivered
            .lock()
            .unwrap()
            .push((registration.token.clone(), notification.to_payload()));
        Ok(())
    }
}

struct Peer {
    _coord: Arc<UctpCoordinator>,
    input: mpsc::Sender<UctpEnvelope>,
    output: mpsc::Receiver<UctpEnvelope>,
}

async fn receive(output: &mut mpsc::Receiver<UctpEnvelope>) -> UctpEnvelope {
    tokio::time::timeout(Duration::from_secs(5), output.recv())
        .await
        .expect("reply timeout")
        .expect("output closed")
}

/// Authenticate a peer with `scopes`; returns the peer and the advertised
/// capabilities.
async fn connect_peer(handler: Arc<PushProfileHandler>, scopes: &[&str]) -> (Peer, Value) {
    let (input, in_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let (out_tx, mut output) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let (events, _events_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let coord = UctpCoordinator::start(
        "quic",
        in_rx,
        out_tx,
        events,
        Arc::new(Validator {
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
        }),
    );
    coord.set_application_handler(handler);
    input
        .send(UctpEnvelope::new(
            MessageType::AuthHello,
            serde_json::to_value(auth::AuthHello {
                device: auth::Device {
                    id: "dev_push".into(),
                    kind: "mobile".into(),
                    platform: "test".into(),
                    sdk_version: "test/0.1".into(),
                },
                auth_methods: vec!["bearer".into()],
                capabilities: json!({}),
            })
            .unwrap(),
        ))
        .await
        .unwrap();
    let challenge = receive(&mut output).await;
    assert_eq!(challenge.msg_type, MessageType::AuthChallenge);
    let capabilities = challenge.payload["server_capabilities"].clone();
    input
        .send(
            UctpEnvelope::new(
                MessageType::AuthResponse,
                serde_json::to_value(auth::AuthResponse {
                    method: "bearer".into(),
                    credential: "push-test".into(),
                    actor_token: None,
                })
                .unwrap(),
            )
            .with_in_reply_to(challenge.id),
        )
        .await
        .unwrap();
    assert_eq!(
        receive(&mut output).await.msg_type,
        MessageType::AuthSession
    );
    (
        Peer {
            _coord: coord,
            input,
            output,
        },
        capabilities,
    )
}

fn command(kind: &str, payload: Value) -> UctpEnvelope {
    UctpEnvelope::new(MessageType::Unknown(kind.into()), payload)
}

async fn request(peer: &mut Peer, envelope: UctpEnvelope) -> UctpEnvelope {
    let id = envelope.id.clone();
    peer.input.send(envelope).await.unwrap();
    let reply = receive(&mut peer.output).await;
    assert_eq!(reply.in_reply_to.as_deref(), Some(id.as_str()));
    reply
}

fn register(token: &str) -> UctpEnvelope {
    command(
        "push.register",
        json!({ "profile": PUSH_PROFILE, "platform": "apns", "token": token, "app_id": "com.example" }),
    )
}

fn owner() -> rvoip_core::identity::PrincipalOwnershipKey {
    Validator { scopes: vec![] }.principal().ownership_key()
}

#[tokio::test]
async fn register_notify_and_unregister() {
    let hook = Arc::new(RecordingHook::default());
    let handler = Arc::new(PushProfileHandler::new(hook.clone()));
    let (mut peer, capabilities) = connect_peer(handler.clone(), &["uctp:push"]).await;
    assert_eq!(capabilities["application_profiles"], json!([PUSH_PROFILE]));

    let reply = request(&mut peer, register("device-token-1")).await;
    assert_eq!(reply.msg_type, MessageType::Ack);
    let registration_id = reply.payload["registration_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(registration_id.starts_with("preg_"));

    // Registering the same token again keeps the same registration.
    let again = request(&mut peer, register("device-token-1")).await;
    assert_eq!(again.payload["registration_id"], json!(registration_id));
    assert_eq!(handler.registrations(&owner()).len(), 1);

    let notification = PushNotification::incoming_session("conv_1", "sess_1").with_from("Bob");
    let report = handler.notify(&owner(), &notification).await;
    assert_eq!(
        (report.attempted, report.delivered, report.removed),
        (1, 1, 0)
    );
    let delivered = hook.delivered.lock().unwrap().clone();
    assert_eq!(delivered[0].0, "device-token-1");
    assert_eq!(
        delivered[0].1,
        json!({ "profile": PUSH_PROFILE, "kind": "incoming-session",
                "cid": "conv_1", "sid": "sess_1", "from": "Bob" })
    );

    let removed = request(
        &mut peer,
        command(
            "push.unregister",
            json!({ "profile": PUSH_PROFILE, "registration_id": registration_id }),
        ),
    )
    .await;
    assert_eq!(removed.payload["removed"], json!(true));
    assert!(handler.is_empty());
}

#[tokio::test]
async fn unregistered_tokens_are_dropped_on_delivery() {
    let hook = Arc::new(RecordingHook::default());
    *hook.fail_with.lock().unwrap() = Some(PushDeliveryError::Unregistered);
    let handler = Arc::new(PushProfileHandler::new(hook));
    let (mut peer, _) = connect_peer(handler.clone(), &["uctp:push"]).await;
    request(&mut peer, register("stale-token")).await;
    let report = handler
        .notify(&owner(), &PushNotification::new("incoming-session"))
        .await;
    assert_eq!(
        (report.attempted, report.delivered, report.removed),
        (1, 0, 1)
    );
    assert!(handler.is_empty());
}

#[tokio::test]
async fn per_owner_limit_drops_the_oldest() {
    let handler = Arc::new(
        PushProfileHandler::new(Arc::new(RecordingHook::default())).with_registrations_per_owner(2),
    );
    let (mut peer, _) = connect_peer(handler.clone(), &["uctp:push"]).await;
    for token in ["t1", "t2", "t3"] {
        request(&mut peer, register(token)).await;
    }
    let tokens: Vec<String> = handler
        .registrations(&owner())
        .into_iter()
        .map(|registration| registration.token)
        .collect();
    assert_eq!(tokens, vec!["t2".to_string(), "t3".to_string()]);
}

#[tokio::test]
async fn invalid_commands_and_missing_scope_are_refused() {
    let handler = Arc::new(PushProfileHandler::new(Arc::new(RecordingHook::default())));
    let (mut peer, _) = connect_peer(handler.clone(), &["uctp:push"]).await;
    for (kind, payload) in [
        (
            "push.register",
            json!({ "profile": PUSH_PROFILE, "platform": "apns" }),
        ),
        (
            "push.register",
            json!({ "profile": PUSH_PROFILE, "platform": "APNS!", "token": "t" }),
        ),
        (
            "push.register",
            json!({ "profile": PUSH_PROFILE, "platform": "apns", "token": 7 }),
        ),
        ("push.unregister", json!({ "profile": PUSH_PROFILE })),
        ("push.deliver", json!({ "profile": PUSH_PROFILE })),
    ] {
        let reply = request(&mut peer, command(kind, payload)).await;
        assert_eq!(reply.msg_type, MessageType::Error, "{kind}");
        assert_eq!(reply.payload["code"], json!(400), "{kind}");
    }
    assert!(handler.is_empty());

    let (mut unscoped, _) = connect_peer(handler.clone(), &["uctp:session"]).await;
    let reply = request(&mut unscoped, register("t")).await;
    assert_eq!(reply.payload["code"], json!(403));
    assert!(handler.is_empty());
}

#[test]
fn debug_redacts_tokens() {
    let notification = PushNotification::incoming_session("conv_secret", "sess_secret");
    let rendered = format!("{notification:?}");
    assert!(!rendered.contains("secret"), "{rendered}");
}
