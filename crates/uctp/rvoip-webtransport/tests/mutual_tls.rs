//! Opt-in mutual TLS on the WebTransport UCTP transport.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rvoip_auth_core::bearer_stub;
use rvoip_uctp::envelope::UctpEnvelope;
use rvoip_uctp::payloads::auth;
use rvoip_uctp::substrate::{
    dev_client_config_trusting, dev_client_config_with_certificate, dispatch_by_alpn,
    self_signed_for_dev, server_config_requiring_client_certificates,
};
use rvoip_uctp::types::MessageType;
use rvoip_webtransport::{UctpWtAdapter, UctpWtClient, UctpWtConfig};
use tokio::sync::mpsc;
use url::Url;

const ALPN: &[u8] = b"h3";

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

async fn server(mut tls: rustls::ServerConfig, required: bool) -> (Arc<UctpWtAdapter>, SocketAddr) {
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let endpoint = Arc::new(
        rvoip_uctp::substrate::make_server_endpoint(
            "127.0.0.1:0".parse().unwrap(),
            Arc::new(tls),
            quinn::TransportConfig::default(),
        )
        .expect("endpoint"),
    );
    let addr = endpoint.local_addr().unwrap();
    let mut routes = dispatch_by_alpn(Arc::clone(&endpoint), &[ALPN]).expect("dispatcher");
    let adapter = UctpWtAdapter::new(
        UctpWtConfig::new(endpoint, routes.take(ALPN).unwrap(), bearer_stub())
            .with_client_certificate_required(required),
    )
    .await
    .expect("adapter");
    (adapter, addr)
}

/// Connect and send `auth.hello`; true when the server answers.
async fn handshake(addr: SocketAddr, tls: Arc<rustls::ClientConfig>) -> bool {
    let endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let url = Url::parse(&format!("https://localhost:{}/uctp", addr.port())).unwrap();
    let Ok(client) = UctpWtClient::connect(&endpoint, addr, &url, tls).await else {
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
    let (_adapter, addr) = server(mutual_server_tls(&certs), true).await;
    assert!(handshake(addr, client_tls(&certs, true)).await);
    assert!(!handshake(addr, client_tls(&certs, false)).await);

    // A certificate from an untrusted issuer fails the handshake too.
    let stranger = make_certs();
    let untrusted = Arc::new(
        dev_client_config_with_certificate(
            &certs.server_cert,
            vec![stranger.client_cert.clone()],
            stranger.client_key.clone_key(),
        )
        .unwrap(),
    );
    assert!(!handshake(addr, untrusted).await);
}

#[tokio::test]
async fn required_certificate_refuses_an_endpoint_without_client_auth() {
    let certs = make_certs();
    let (_adapter, addr) = server(plain_server_tls(&certs), true).await;
    assert!(!handshake(addr, client_tls(&certs, true)).await);

    // Default: the same endpoint admits clients as before.
    let (_adapter, addr) = server(plain_server_tls(&certs), false).await;
    assert!(handshake(addr, client_tls(&certs, false)).await);
}
