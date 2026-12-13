//! Opt-in mutual TLS on the WebSocket UCTP transport (WSS).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rvoip_auth_core::bearer_stub;
use rvoip_uctp::envelope::UctpEnvelope;
use rvoip_uctp::payloads::auth;
use rvoip_uctp::substrate::{
    dev_client_config_trusting, dev_client_config_with_certificate, self_signed_for_dev,
    server_config_requiring_client_certificates,
};
use rvoip_uctp::types::MessageType;
use rvoip_websocket::{UctpWsAdapter, UctpWsClient, UctpWsConfig};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use url::Url;

struct Certs {
    server_cert: CertificateDer<'static>,
    server_key: PrivateKeyDer<'static>,
    client_cert: CertificateDer<'static>,
    client_key: PrivateKeyDer<'static>,
}

fn make_certs() -> Certs {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (server_cert, server_key) =
        self_signed_for_dev(&["localhost".into()]).expect("server cert");
    let (client_cert, client_key) =
        self_signed_for_dev(&["client.uctp.test".into()]).expect("client cert");
    Certs {
        server_cert,
        server_key,
        client_cert,
        client_key,
    }
}

fn mutual_server_tls(certs: &Certs) -> rustls::ServerConfig {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certs.client_cert.clone()).expect("client root");
    server_config_requiring_client_certificates(
        vec![certs.server_cert.clone()],
        certs.server_key.clone_key(),
        roots,
    )
    .expect("mutual tls server config")
}

fn plain_server_tls(certs: &Certs) -> rustls::ServerConfig {
    rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![certs.server_cert.clone()],
            certs.server_key.clone_key(),
        )
        .expect("server tls")
}

fn client_tls(certs: &Certs, with_certificate: bool) -> Arc<rustls::ClientConfig> {
    Arc::new(if with_certificate {
        dev_client_config_with_certificate(
            &certs.server_cert,
            vec![certs.client_cert.clone()],
            certs.client_key.clone_key(),
        )
        .expect("client tls with certificate")
    } else {
        dev_client_config_trusting(&certs.server_cert).expect("client tls")
    })
}

fn hello() -> UctpEnvelope {
    UctpEnvelope::new(
        MessageType::AuthHello,
        serde_json::to_value(auth::AuthHello {
            device: auth::Device {
                id: "dev_mtls".into(),
                kind: "server".into(),
                platform: "test".into(),
                sdk_version: "test/0.1".into(),
            },
            auth_methods: vec!["bearer".into()],
            capabilities: serde_json::json!({}),
        })
        .unwrap(),
    )
}

/// Whether `auth.hello` on this link is answered with `auth.challenge`.
async fn answered(inbound: &mut mpsc::Receiver<UctpEnvelope>) -> bool {
    matches!(
        tokio::time::timeout(Duration::from_secs(3), inbound.recv()).await,
        Ok(Some(envelope)) if envelope.msg_type == MessageType::AuthChallenge
    )
}

async fn server(
    tls: Option<rustls::ServerConfig>,
    required: bool,
) -> (Arc<UctpWsAdapter>, SocketAddr) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().unwrap();
    let mut config =
        UctpWsConfig::new(listener, bearer_stub()).with_client_certificate_required(required);
    if let Some(tls) = tls {
        config = config.with_tls(Arc::new(tls));
    }
    (UctpWsAdapter::new(config).await.expect("adapter"), addr)
}

/// Connect over WSS (or plain WS when `tls` is `None`) and send
/// `auth.hello`; true when the server answers.
async fn handshake(addr: SocketAddr, tls: Option<Arc<rustls::ClientConfig>>) -> bool {
    let connected = match tls {
        Some(tls) => {
            let url = Url::parse(&format!("wss://localhost:{}", addr.port())).unwrap();
            UctpWsClient::connect_with_tls(&url, tls).await
        }
        None => {
            let url = Url::parse(&format!("ws://127.0.0.1:{}", addr.port())).unwrap();
            UctpWsClient::connect(&url).await
        }
    };
    let Ok(client) = connected else {
        return false;
    };
    let Some(mut inbound) = client.take_inbound() else {
        return false;
    };
    if client.send(hello()).await.is_err() {
        return false;
    }
    answered(&mut inbound).await
}

#[tokio::test]
async fn mutual_tls_admits_only_clients_with_a_trusted_certificate() {
    let certs = make_certs();
    let (_adapter, addr) = server(Some(mutual_server_tls(&certs)), true).await;
    assert!(handshake(addr, Some(client_tls(&certs, true))).await);
    assert!(!handshake(addr, Some(client_tls(&certs, false))).await);
}

#[tokio::test]
async fn required_certificate_refuses_plain_websocket_and_plain_tls() {
    let certs = make_certs();
    let (_adapter, addr) = server(None, true).await;
    assert!(!handshake(addr, None).await);

    let (_adapter, addr) = server(Some(plain_server_tls(&certs)), true).await;
    assert!(!handshake(addr, Some(client_tls(&certs, true))).await);

    // Default: plain TLS admits clients as before.
    let (_adapter, addr) = server(Some(plain_server_tls(&certs)), false).await;
    assert!(handshake(addr, Some(client_tls(&certs, false))).await);
}
