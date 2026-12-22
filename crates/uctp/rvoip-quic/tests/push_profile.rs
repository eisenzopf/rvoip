//! The `rvoip.push/1` profile over a real TLS/QUIC connection: a device
//! registers its push token and the server wakes it through a
//! `PushDeliveryHook`.
use async_trait::async_trait;
use rvoip_auth_core::{
    AuthenticatedPrincipal, AuthenticationMethod, BearerAuthError, BearerValidator,
};
use rvoip_core::identity::IdentityAssurance;
use rvoip_core::ids::IdentityId;
use rvoip_quic::{UctpQuicAdapter, UctpQuicClient, UctpQuicConfig};
use rvoip_uctp::push::{
    PushDeliveryError, PushDeliveryHook, PushNotification, PushProfileHandler, PushRegistration,
    PUSH_PROFILE,
};
use rvoip_uctp::{envelope::UctpEnvelope, payloads::auth, types::MessageType};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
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

struct Fixture {
    server: Arc<quinn::Endpoint>,
    client_endpoint: Arc<quinn::Endpoint>,
    adapter: Arc<UctpQuicAdapter>,
    client: Arc<UctpQuicClient>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.adapter.begin_drain();
        self.server.close(0u32.into(), b"test complete");
        self.client_endpoint.close(0u32.into(), b"test complete");
    }
}

async fn connect(
    handler: Option<Arc<PushProfileHandler>>,
    bearer: Arc<dyn BearerValidator>,
) -> (Fixture, mpsc::Receiver<UctpEnvelope>) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (cert, key) = rvoip_uctp::substrate::self_signed_for_dev(&["localhost".into()]).unwrap();
    let mut tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert.clone()], key)
        .unwrap();
    tls.alpn_protocols = vec![rvoip_uctp::UCTP_RAW_QUIC_ALPN_BYTES.to_vec()];
    let server = Arc::new(
        rvoip_uctp::substrate::make_server_endpoint(
            "127.0.0.1:0".parse().unwrap(),
            Arc::new(tls),
            quinn::TransportConfig::default(),
        )
        .unwrap(),
    );
    let mut routes = rvoip_uctp::substrate::dispatch_by_alpn(
        server.clone(),
        &[rvoip_uctp::UCTP_RAW_QUIC_ALPN_BYTES],
    )
    .unwrap();
    let mut config = UctpQuicConfig::new(
        server.clone(),
        routes.take(rvoip_uctp::UCTP_RAW_QUIC_ALPN_BYTES).unwrap(),
        bearer,
    );
    if let Some(handler) = handler {
        config = config.with_application_handler(handler);
    }
    let adapter = UctpQuicAdapter::new(config).await.unwrap();
    let client_endpoint =
        Arc::new(quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap());
    let client_tls = rvoip_uctp::substrate::dev_client_config_trusting(&cert).unwrap();
    let client = UctpQuicClient::connect(
        &client_endpoint,
        server.local_addr().unwrap(),
        "localhost",
        Arc::new(client_tls),
    )
    .await
    .unwrap();
    let inbound = client.take_inbound().unwrap();
    (
        Fixture {
            server,
            client_endpoint,
            adapter,
            client,
        },
        inbound,
    )
}

async fn receive(output: &mut mpsc::Receiver<UctpEnvelope>) -> UctpEnvelope {
    tokio::time::timeout(Duration::from_secs(3), output.recv())
        .await
        .unwrap()
        .unwrap()
}

async fn authenticate(
    input: &UctpQuicClient,
    output: &mut mpsc::Receiver<UctpEnvelope>,
) -> serde_json::Value {
    input
        .send(UctpEnvelope::new(
            MessageType::AuthHello,
            serde_json::to_value(auth::AuthHello {
                device: auth::Device {
                    id: "dev_push".into(),
                    kind: "desktop".into(),
                    platform: "test".into(),
                    sdk_version: "test/1".into(),
                },
                auth_methods: vec!["bearer".into()],
                capabilities: json!({}),
            })
            .unwrap(),
        ))
        .await
        .unwrap();
    let challenge = receive(output).await;
    assert_eq!(challenge.msg_type, MessageType::AuthChallenge);
    let capabilities = challenge.payload["server_capabilities"].clone();
    let mut response = UctpEnvelope::new(
        MessageType::AuthResponse,
        serde_json::to_value(auth::AuthResponse {
            method: "bearer".into(),
            credential: "test-token".into(),
            actor_token: None,
        })
        .unwrap(),
    );
    response.in_reply_to = Some(challenge.id);
    input.send(response).await.unwrap();
    assert_eq!(receive(output).await.msg_type, MessageType::AuthSession);
    capabilities
}

#[tokio::test]
async fn device_registers_over_quic_and_is_woken_by_the_hook() {
    let hook = Arc::new(RecordingHook::default());
    let handler = Arc::new(PushProfileHandler::new(hook.clone()));
    let validator = Arc::new(Validator {
        scopes: vec!["uctp:push".into()],
    });
    let (fixture, mut output) = connect(Some(handler.clone()), validator.clone()).await;
    let input = &fixture.client;
    let caps = authenticate(input, &mut output).await;
    assert_eq!(caps["application_profiles"], json!([PUSH_PROFILE]));

    let register = UctpEnvelope::new(
        MessageType::Unknown("push.register".into()),
        json!({ "profile": PUSH_PROFILE, "platform": "fcm", "token": "quic-device-token" }),
    );
    input.send(register.clone()).await.unwrap();
    let reply = receive(&mut output).await;
    assert_eq!(reply.msg_type, MessageType::Ack);
    assert_eq!(reply.in_reply_to.as_deref(), Some(register.id.as_str()));
    assert!(reply.payload["registration_id"]
        .as_str()
        .unwrap()
        .starts_with("preg_"));

    let owner = validator.principal().ownership_key();
    let report = handler
        .notify(
            &owner,
            &PushNotification::incoming_session("conv_q", "sess_q"),
        )
        .await;
    assert_eq!(report.delivered, 1);
    let delivered = hook.delivered.lock().unwrap().clone();
    assert_eq!(delivered[0].0, "quic-device-token");
    assert_eq!(delivered[0].1["sid"], json!("sess_q"));
}
