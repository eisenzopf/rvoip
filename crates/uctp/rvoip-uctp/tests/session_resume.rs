//! `auth.response { method: "session-resume" }` with a shared
//! `SessionTokenStore` (CONVERSATION_PROTOCOL.md §5.2).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rvoip_auth_core::{
    AuthenticatedPrincipal, AuthenticationMethod, BearerAuthError, BearerValidator,
};
use rvoip_core::identity::IdentityAssurance;
use rvoip_core::ids::IdentityId;
use rvoip_uctp::envelope::UctpEnvelope;
use rvoip_uctp::payloads::{auth, control};
use rvoip_uctp::session_token::{InMemorySessionTokenStore, SessionTokenStore};
use rvoip_uctp::state::{
    UctpCoordinator, UctpCoordinatorCaps, UctpSessionEvent, ENVELOPE_CHANNEL_CAP,
};
use rvoip_uctp::types::MessageType;
use tokio::sync::mpsc;

/// Every non-empty credential is the same owner, so `auth.refresh` with a
/// new credential keeps the principal.
struct StablePrincipalValidator;

#[async_trait]
impl BearerValidator for StablePrincipalValidator {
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
        let identity = IdentityId::from_string("user:alice");
        let scopes = vec!["*".to_string()];
        Ok(AuthenticatedPrincipal {
            subject: "user:alice".into(),
            tenant: Some("tenant-a".into()),
            scopes: scopes.clone(),
            issuer: Some("https://issuer.example".into()),
            expires_at: None,
            method: AuthenticationMethod::Bearer,
            assurance: IdentityAssurance::UserAuthorized {
                identity: identity.clone(),
                user_id: identity,
                scopes,
            },
            trusted_network: None,
        })
    }
}

struct Peer {
    coord: Arc<UctpCoordinator>,
    in_tx: mpsc::Sender<UctpEnvelope>,
    out_rx: mpsc::Receiver<UctpEnvelope>,
    events_rx: mpsc::Receiver<UctpSessionEvent>,
}

/// The outcome of one auth.response: the issued session, or the error code
/// and reason.
type AuthOutcome = Result<auth::AuthSession, (u16, String)>;

async fn next_reply(out: &mut mpsc::Receiver<UctpEnvelope>) -> UctpEnvelope {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let envelope = out.recv().await.expect("out closed");
            if matches!(
                envelope.msg_type,
                MessageType::AuthSession | MessageType::Error | MessageType::AuthChallenge
            ) {
                break envelope;
            }
        }
    })
    .await
    .expect("envelope timeout")
}

fn outcome(envelope: UctpEnvelope) -> AuthOutcome {
    match envelope.msg_type {
        MessageType::AuthSession => Ok(envelope.decode_payload().unwrap()),
        MessageType::Error => {
            let error: control::Error = envelope.decode_payload().unwrap();
            Err((error.code, error.reason))
        }
        other => panic!("unexpected {other:?}"),
    }
}

/// Start a coordinator with `caps` and authenticate with `method`.
async fn connect(caps: UctpCoordinatorCaps, method: &str, credential: &str) -> (Peer, AuthOutcome) {
    let (in_tx, in_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let (out_tx, mut out_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let (events_tx, events_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let coord = UctpCoordinator::start_full_with_caps(
        "quic",
        in_rx,
        out_tx,
        events_tx,
        Arc::new(StablePrincipalValidator),
        Arc::new(rvoip_uctp::state::default_v0_descriptor()),
        rvoip_uctp::state::rejecting_handler(),
        caps,
    );
    in_tx
        .send(UctpEnvelope::new(
            MessageType::AuthHello,
            serde_json::to_value(auth::AuthHello {
                device: auth::Device {
                    id: "dev_resume".into(),
                    kind: "desktop".into(),
                    platform: "test".into(),
                    sdk_version: "test/0.1".into(),
                },
                auth_methods: vec![method.into()],
                capabilities: serde_json::json!({}),
            })
            .unwrap(),
        ))
        .await
        .unwrap();
    let challenge = next_reply(&mut out_rx).await;
    assert_eq!(challenge.msg_type, MessageType::AuthChallenge);
    in_tx
        .send(
            UctpEnvelope::new(
                MessageType::AuthResponse,
                serde_json::to_value(auth::AuthResponse {
                    method: method.into(),
                    credential: credential.into(),
                    actor_token: None,
                })
                .unwrap(),
            )
            .with_in_reply_to(challenge.id),
        )
        .await
        .unwrap();
    let result = outcome(next_reply(&mut out_rx).await);
    (
        Peer {
            coord,
            in_tx,
            out_rx,
            events_rx,
        },
        result,
    )
}

fn bearer_token() -> String {
    format!("tok-{}", uuid::Uuid::new_v4().simple())
}

#[tokio::test]
async fn resume_restores_the_principal_once_and_rotates_the_token() {
    let store = Arc::new(InMemorySessionTokenStore::new());
    let caps = UctpCoordinatorCaps::default().with_session_token_store(store.clone());

    let (_first, issued) = connect(caps.clone(), "bearer", &bearer_token()).await;
    let issued = issued.expect("bearer auth");
    assert_eq!(store.len(), 1);

    // A new connection resumes with the token and gets a fresh one.
    let (mut second, resumed) =
        connect(caps.clone(), "session-resume", &issued.session_token).await;
    let resumed = resumed.expect("resume");
    assert_eq!(resumed.identity_id, issued.identity_id);
    assert_eq!(resumed.participant_id, issued.participant_id);
    assert_ne!(resumed.session_token, issued.session_token);
    let event = tokio::time::timeout(Duration::from_secs(5), second.events_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(event, UctpSessionEvent::Authenticated { .. }));

    // The resumed connection is authenticated: keepalive with the new
    // token is acked.
    second
        .in_tx
        .send(UctpEnvelope::new(
            MessageType::AuthKeepalive,
            serde_json::to_value(auth::AuthKeepalive {
                session_token: resumed.session_token.clone(),
            })
            .unwrap(),
        ))
        .await
        .unwrap();
    let ack = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let envelope = second.out_rx.recv().await.unwrap();
            if envelope.msg_type == MessageType::Ack {
                break envelope;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(ack.msg_type, MessageType::Ack);

    // The first token is spent.
    let (_third, replay) = connect(caps.clone(), "session-resume", &issued.session_token).await;
    assert_eq!(
        replay.err(),
        Some((401, "invalid-session-token".to_string()))
    );

    // The rotated token resumes in turn.
    let (_fourth, again) = connect(caps, "session-resume", &resumed.session_token).await;
    again.expect("second resume");
}

#[tokio::test]
async fn resume_is_refused_without_a_store_or_with_an_unknown_token() {
    let (_peer, refused) = connect(
        UctpCoordinatorCaps::default(),
        "session-resume",
        "tok_unknown",
    )
    .await;
    assert_eq!(
        refused.err(),
        Some((401, "session-resume-not-configured".to_string()))
    );

    let caps = UctpCoordinatorCaps::default()
        .with_session_token_store(Arc::new(InMemorySessionTokenStore::new()));
    for credential in ["tok_unknown", ""] {
        let (_peer, refused) = connect(caps.clone(), "session-resume", credential).await;
        assert_eq!(
            refused.err(),
            Some((401, "invalid-session-token".to_string()))
        );
    }
}

#[tokio::test]
async fn refresh_replaces_the_stored_token() {
    let store = Arc::new(InMemorySessionTokenStore::new());
    let caps = UctpCoordinatorCaps::default().with_session_token_store(store.clone());
    let credential = bearer_token();
    let (mut peer, issued) = connect(caps.clone(), "bearer", &credential).await;
    let issued = issued.expect("bearer auth");

    let refresh: auth::AuthRefresh = serde_json::from_value(serde_json::json!({
        "method": "bearer",
        "credential": credential,
    }))
    .unwrap();
    peer.in_tx
        .send(UctpEnvelope::new(
            MessageType::AuthRefresh,
            serde_json::to_value(refresh).unwrap(),
        ))
        .await
        .unwrap();
    let refreshed = outcome(next_reply(&mut peer.out_rx).await).expect("refresh");
    assert_ne!(refreshed.session_token, issued.session_token);
    assert_eq!(store.len(), 1);
    assert!(store.take(&issued.session_token).await.is_none());
    assert!(store.take(&refreshed.session_token).await.is_some());
}

/// Wait until `store` no longer holds `token` (checked without consuming).
async fn wait_revoked(store: &InMemorySessionTokenStore, token: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while store.get(token).await.is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("token was not revoked");
}

#[tokio::test]
async fn auth_bye_revokes_the_token() {
    let store = Arc::new(InMemorySessionTokenStore::new());
    let caps = UctpCoordinatorCaps::default().with_session_token_store(store.clone());
    let (peer, issued) = connect(caps.clone(), "bearer", &bearer_token()).await;
    let issued = issued.expect("bearer auth");

    peer.in_tx
        .send(UctpEnvelope::new(
            MessageType::AuthBye,
            serde_json::to_value(auth::AuthBye {
                reason: "logout".into(),
            })
            .unwrap(),
        ))
        .await
        .unwrap();
    wait_revoked(&store, &issued.session_token).await;

    let (_peer, replay) = connect(caps, "session-resume", &issued.session_token).await;
    assert_eq!(
        replay.err(),
        Some((401, "invalid-session-token".to_string()))
    );
}

#[tokio::test]
async fn deliberate_shutdown_revokes_the_token() {
    let store = Arc::new(InMemorySessionTokenStore::new());
    let caps = UctpCoordinatorCaps::default().with_session_token_store(store.clone());
    let (peer, issued) = connect(caps, "bearer", &bearer_token()).await;
    let issued = issued.expect("bearer auth");
    assert!(store.get(&issued.session_token).await.is_some());
    peer.coord.shutdown().await;
    assert!(store.get(&issued.session_token).await.is_none());
}

/// An external store that checks expiry on `get` but not on `take`.
#[derive(Debug)]
struct ExpiresOnTake {
    inner: InMemorySessionTokenStore,
}

#[async_trait]
impl SessionTokenStore for ExpiresOnTake {
    async fn insert(&self, token: &str, record: rvoip_uctp::session_token::StoredSessionToken) {
        self.inner.insert(token, record).await;
    }

    async fn get(&self, token: &str) -> Option<rvoip_uctp::session_token::StoredSessionToken> {
        self.inner.get(token).await
    }

    async fn take(&self, token: &str) -> Option<rvoip_uctp::session_token::StoredSessionToken> {
        let mut record = self.inner.take(token).await?;
        record.expires_at = chrono::Utc::now() - chrono::Duration::seconds(1);
        Some(record)
    }

    async fn remove(&self, token: &str) {
        self.inner.remove(token).await;
    }
}

#[tokio::test]
async fn expiry_is_checked_again_after_take() {
    let store = Arc::new(ExpiresOnTake {
        inner: InMemorySessionTokenStore::new(),
    });
    let caps = UctpCoordinatorCaps::default().with_session_token_store(store);
    let (_first, issued) = connect(caps.clone(), "bearer", &bearer_token()).await;
    let issued = issued.expect("bearer auth");
    let (_second, refused) = connect(caps, "session-resume", &issued.session_token).await;
    assert_eq!(
        refused.err(),
        Some((401, "invalid-session-token".to_string()))
    );
}
