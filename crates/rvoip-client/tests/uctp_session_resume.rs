//! `rvoip-client` reconnects to an `rvoip-quic` server with
//! `Client::resume` and the session token from an earlier connection
//! (CONVERSATION_PROTOCOL.md §5.2).

#![cfg(feature = "uctp")]

use std::net::SocketAddr;
use std::sync::Arc;

use rvoip_client::{Client, ClientError, ClientOptions, Credential};
use rvoip_quic::{UctpQuicAdapter, UctpQuicConfig};
use rvoip_uctp::session_token::InMemorySessionTokenStore;

const ALPN: &[u8] = rvoip_uctp::UCTP_RAW_QUIC_ALPN_BYTES;

fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn server_endpoint() -> (
    Arc<quinn::Endpoint>,
    rustls::pki_types::CertificateDer<'static>,
) {
    let (cert_der, key_der) =
        rvoip_uctp::substrate::self_signed_for_dev(&["localhost".into()]).expect("self_signed");
    let mut tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der.clone()], key_der)
        .expect("server tls");
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let endpoint = rvoip_uctp::substrate::make_server_endpoint(
        "127.0.0.1:0".parse().unwrap(),
        Arc::new(tls),
        quinn::TransportConfig::default(),
    )
    .expect("endpoint");
    (Arc::new(endpoint), cert_der)
}

fn client_endpoint() -> Arc<quinn::Endpoint> {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
    Arc::new(
        quinn::Endpoint::new(
            quinn::EndpointConfig::default(),
            None,
            socket,
            Arc::new(quinn::TokioRuntime),
        )
        .expect("client endpoint"),
    )
}

/// A per-process credential value; the stub validator accepts any.
fn test_credential() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    format!("tok-{}-{nanos}", std::process::id())
}

fn options(cert_der: &rustls::pki_types::CertificateDer<'static>) -> ClientOptions {
    let client_cfg =
        rvoip_uctp::substrate::dev_client_config_trusting(cert_der).expect("client cfg");
    ClientOptions {
        quic_endpoint: Some(client_endpoint()),
        quic_client_config: Some(Arc::new(client_cfg)),
        server_name: Some("localhost".into()),
        ..ClientOptions::default()
    }
}

async fn quic_server(
    with_store: bool,
) -> (
    Arc<UctpQuicAdapter>,
    SocketAddr,
    rustls::pki_types::CertificateDer<'static>,
) {
    install_crypto_provider();
    let (server_ep, cert_der) = server_endpoint();
    let server_addr = server_ep.local_addr().expect("local_addr");
    let mut routes = rvoip_uctp::substrate::dispatch_by_alpn(Arc::clone(&server_ep), &[ALPN])
        .expect("dispatcher");
    let accept_rx = routes.take(ALPN).expect("alpn channel");
    let mut config = UctpQuicConfig::new(server_ep, accept_rx, rvoip_auth_core::bearer_stub());
    if with_store {
        config = config.with_session_token_store(Arc::new(InMemorySessionTokenStore::new()));
    }
    let adapter = UctpQuicAdapter::new(config).await.expect("adapter");
    (adapter, server_addr, cert_der)
}

#[tokio::test]
async fn client_resumes_with_its_session_token() {
    let (_adapter, server_addr, cert_der) = quic_server(true).await;
    let uri = format!("uctp+quic://{server_addr}");
    let first = Client::connect_with_options(
        &uri,
        Credential::Bearer(test_credential()),
        options(&cert_der),
    )
    .await
    .expect("connect");
    let token = first.session_token().to_owned();
    let identity = first.identity_id().to_owned();
    assert!(!token.is_empty());
    first.close().await.expect("close");

    let resumed = Client::resume(&uri, &token, options(&cert_der))
        .await
        .expect("resume");
    assert_eq!(resumed.identity_id(), identity);
    assert_ne!(resumed.session_token(), token);

    // A spent token cannot resume again.
    let replay = Client::resume(&uri, &token, options(&cert_der)).await;
    assert!(matches!(replay, Err(ClientError::Protocol(_))));
    resumed.close().await.expect("close");
}

#[tokio::test]
async fn resume_is_refused_when_the_server_has_no_store() {
    let (_adapter, server_addr, cert_der) = quic_server(false).await;
    let uri = format!("uctp+quic://{server_addr}");
    let first = Client::connect_with_options(
        &uri,
        Credential::Bearer(test_credential()),
        options(&cert_der),
    )
    .await
    .expect("connect");
    let token = first.session_token().to_owned();
    first.close().await.expect("close");
    let refused = Client::resume(&uri, &token, options(&cert_der)).await;
    assert!(matches!(refused, Err(ClientError::Protocol(_))));
}
