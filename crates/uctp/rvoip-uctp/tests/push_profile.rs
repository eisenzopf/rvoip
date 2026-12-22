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
        self.principal_for("user:alice")
    }

    fn principal_for(&self, subject: &str) -> AuthenticatedPrincipal {
        let identity = IdentityId::from_string(subject);
        AuthenticatedPrincipal {
            subject: subject.into(),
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
            trusted_network: None,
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
        // An `as:<subject>` credential names the subject; anything else is alice.
        Ok(match token.strip_prefix("as:") {
            Some(subject) => self.principal_for(subject),
            None => self.principal(),
        })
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
    connect_peer_as(handler, scopes, "push-test").await
}

/// Like [`connect_peer`], authenticating with `credential` (`as:<subject>`
/// picks the principal).
async fn connect_peer_as(
    handler: Arc<PushProfileHandler>,
    scopes: &[&str],
    credential: &str,
) -> (Peer, Value) {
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
                    credential: credential.into(),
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

#[tokio::test]
async fn debug_redacts_tokens() {
    let notification = PushNotification::incoming_session("conv_secret", "sess_secret");
    let rendered = format!("{notification:?}");
    assert!(!rendered.contains("secret"), "{rendered}");

    let handler = Arc::new(PushProfileHandler::new(Arc::new(RecordingHook::default())));
    let (mut peer, _) = connect_peer(handler.clone(), &["uctp:push"]).await;
    request(&mut peer, register("device-secret-token")).await;
    let registration = handler.registrations(&owner()).remove(0);
    assert_eq!(registration.token, "device-secret-token");
    let rendered = format!("{registration:?}");
    assert!(!rendered.contains("device-secret-token"), "{rendered}");
}

#[tokio::test]
async fn another_principal_cannot_unregister() {
    let handler = Arc::new(PushProfileHandler::new(Arc::new(RecordingHook::default())));
    let (mut alice, _) = connect_peer(handler.clone(), &["uctp:push"]).await;
    let registered = request(&mut alice, register("alice-device")).await;
    let registration_id = registered.payload["registration_id"].clone();

    let (mut mallory, _) =
        connect_peer_as(handler.clone(), &["uctp:push"], "as:user:mallory").await;
    let reply = request(
        &mut mallory,
        command(
            "push.unregister",
            json!({ "profile": PUSH_PROFILE, "registration_id": registration_id }),
        ),
    )
    .await;
    // Reported exactly like an unknown registration, and nothing removed.
    assert_eq!(reply.msg_type, MessageType::Ack);
    assert_eq!(reply.payload["removed"], json!(false));
    assert_eq!(handler.registrations(&owner()).len(), 1);
}

#[tokio::test]
async fn full_registry_refuses_new_principals_but_lets_owners_replace() {
    let handler = Arc::new(
        PushProfileHandler::new(Arc::new(RecordingHook::default()))
            .with_capacity(1)
            .with_registrations_per_owner(1),
    );
    let (mut alice, _) = connect_peer(handler.clone(), &["uctp:push"]).await;
    request(&mut alice, register("alice-1")).await;

    let (mut bob, _) = connect_peer_as(handler.clone(), &["uctp:push"], "as:user:bob").await;
    let reply = request(&mut bob, register("bob-1")).await;
    assert_eq!(reply.msg_type, MessageType::Error);
    assert_eq!(reply.payload["code"], json!(503));

    // Alice is at her own limit: her oldest makes room, so no 503.
    let reply = request(&mut alice, register("alice-2")).await;
    assert_eq!(reply.msg_type, MessageType::Ack);
    let tokens: Vec<String> = handler
        .registrations(&owner())
        .into_iter()
        .map(|registration| registration.token)
        .collect();
    assert_eq!(tokens, vec!["alice-2".to_string()]);
}

#[tokio::test]
async fn registrations_expire_unless_renewed() {
    let handler = Arc::new(
        PushProfileHandler::new(Arc::new(RecordingHook::default()))
            .with_registration_ttl(Duration::from_secs(1)),
    );
    let (mut peer, _) = connect_peer(handler.clone(), &["uctp:push"]).await;
    request(&mut peer, register("short-lived")).await;
    assert_eq!(handler.registrations(&owner()).len(), 1);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(handler.registrations(&owner()).is_empty());
    assert!(handler.is_empty());
}

#[tokio::test]
async fn replay_returns_the_recorded_outcome_without_running_again() {
    use rvoip_uctp::application::{ApplicationContext, ApplicationHandler};
    let handler =
        PushProfileHandler::new(Arc::new(RecordingHook::default())).with_registrations_per_owner(1);
    let validator = Validator {
        scopes: vec!["uctp:push".into()],
    };
    let context = |principal: AuthenticatedPrincipal| {
        let (outbound, _) = mpsc::channel(1);
        ApplicationContext {
            principal,
            outbound,
            closed: tokio_util::sync::CancellationToken::new(),
        }
    };
    let original = register("first");
    let reply = handler
        .handle(context(validator.principal()), original.clone())
        .await
        .expect("register");
    // A later registration replaces the first (per-owner limit 1), so
    // re-running the original command would issue a new ID.
    handler
        .handle(context(validator.principal()), register("second"))
        .await
        .expect("register second");

    let replayed = handler
        .replay(context(validator.principal()), original.clone())
        .await
        .expect("replay");
    assert_eq!(replayed.payload, reply.payload);
    let tokens: Vec<String> = handler
        .registrations(&owner())
        .into_iter()
        .map(|registration| registration.token)
        .collect();
    assert_eq!(tokens, vec!["second".to_string()], "replay had no effect");

    // A different principal, or changed content under the same ID, is
    // refused.
    let refused = handler
        .replay(
            context(validator.principal_for("user:mallory")),
            original.clone(),
        )
        .await;
    assert_eq!(refused.err().map(|error| error.code), Some(409));
    let mut altered = original;
    altered.payload["token"] = json!("other");
    let refused = handler
        .replay(context(validator.principal()), altered)
        .await;
    assert_eq!(refused.err().map(|error| error.code), Some(409));
}
