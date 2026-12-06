#[cfg(feature = "sip-policy")]
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::mpsc;

use crate::error::{Error, Result};
use crate::transport::tcp::pool::PoolConfig;
use crate::transport::tcp::{TcpFlowConfig, TcpTransport};
use crate::transport::tls::{TlsClientConfig, TlsFlowConfig, TlsRole, TlsTransport};
use crate::transport::udp::{UdpParseConfig, UdpParseDispatch, UdpSocketOptions, UdpTransport};
use crate::transport::ws::WebSocketTransport;
use crate::transport::{HandshakeAdmissionConfig, Transport, TransportEvent};
#[cfg(feature = "sip-policy")]
use crate::IngressPolicy;

/// Transport type enum for creating specific transports
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransportType {
    /// UDP transport (connectionless)
    Udp,
    /// TCP transport (connection-oriented)
    Tcp,
    /// TLS transport (secure connection-oriented)
    Tls,
    /// WebSocket transport (connection-oriented)
    WebSocket,
    /// Secure WebSocket transport (secure connection-oriented)
    SecureWebSocket,
}

impl TransportType {
    /// Creates a TransportType from a URI scheme
    pub fn from_scheme(scheme: &str) -> Result<Self> {
        match scheme.to_lowercase().as_str() {
            "sip" => Ok(TransportType::Udp),  // Default is UDP
            "sips" => Ok(TransportType::Tls), // Default secure is TLS
            "tcp" => Ok(TransportType::Tcp),
            "udp" => Ok(TransportType::Udp),
            "tls" => Ok(TransportType::Tls),
            "ws" => Ok(TransportType::WebSocket),
            "wss" => Ok(TransportType::SecureWebSocket),
            _ => Err(Error::UnsupportedTransport(scheme.to_string())),
        }
    }

    /// Returns the string representation of the transport type
    pub fn as_str(&self) -> &'static str {
        match self {
            TransportType::Udp => "udp",
            TransportType::Tcp => "tcp",
            TransportType::Tls => "tls",
            TransportType::WebSocket => "ws",
            TransportType::SecureWebSocket => "wss",
        }
    }

    /// Returns if this is a secure transport
    pub fn is_secure(&self) -> bool {
        matches!(self, TransportType::Tls | TransportType::SecureWebSocket)
    }

    /// Returns if this is a connection-oriented transport
    pub fn is_connection_oriented(&self) -> bool {
        !matches!(self, TransportType::Udp)
    }

    /// Returns the default port for this transport type
    pub fn default_port(&self) -> u16 {
        match self {
            TransportType::Udp => 5060,
            TransportType::Tcp => 5060,
            TransportType::Tls => 5061,
            TransportType::WebSocket => 80,
            TransportType::SecureWebSocket => 443,
        }
    }
}

/// Configuration for the transport factory
#[derive(Clone, Debug)]
pub struct TransportFactoryConfig {
    /// Channel capacity for transport event channels
    pub channel_capacity: usize,
    /// Configuration for TCP/TLS connection pools
    pub pool_config: PoolConfig,
    /// Path to TLS certificate file
    pub tls_cert_path: Option<String>,
    /// Path to TLS key file
    pub tls_key_path: Option<String>,
    /// Path to TLS CA file for client authentication
    pub tls_ca_path: Option<String>,
    /// TLS socket role for TLS transports created by this factory.
    pub tls_role: TlsRole,
    /// Optional client certificate for mutual TLS.
    pub tls_client_cert_path: Option<String>,
    /// Optional client private key for mutual TLS.
    pub tls_client_key_path: Option<String>,
    /// Dev-only insecure server certificate verification.
    pub tls_insecure_skip_verify: bool,
    /// Optional UDP socket receive buffer size (`SO_RCVBUF`) in bytes.
    pub udp_recv_buffer_size: Option<usize>,
    /// Optional UDP socket send buffer size (`SO_SNDBUF`) in bytes.
    pub udp_send_buffer_size: Option<usize>,
    /// Optional UDP parse worker count.
    pub udp_parse_workers: Option<usize>,
    /// Optional per-worker UDP parse queue capacity.
    pub udp_parse_queue_capacity: Option<usize>,
    /// Optional UDP parse worker dispatch strategy.
    pub udp_parse_dispatch: Option<UdpParseDispatch>,
}

impl Default for TransportFactoryConfig {
    fn default() -> Self {
        Self {
            channel_capacity: 1000,
            pool_config: PoolConfig::default(),
            tls_cert_path: None,
            tls_key_path: None,
            tls_ca_path: None,
            tls_role: TlsRole::ClientAndServer,
            tls_client_cert_path: None,
            tls_client_key_path: None,
            tls_insecure_skip_verify: false,
            udp_recv_buffer_size: None,
            udp_send_buffer_size: None,
            udp_parse_workers: None,
            udp_parse_queue_capacity: None,
            udp_parse_dispatch: None,
        }
    }
}

/// Factory for creating SIP transports
pub struct TransportFactory {
    /// Configuration for the factory
    config: TransportFactoryConfig,
    #[cfg(feature = "sip-policy")]
    ingress_policies: HashMap<(TransportType, SocketAddr), IngressPolicy>,
}

impl TransportFactory {
    /// Creates a new transport factory with the given configuration
    pub fn new(config: TransportFactoryConfig) -> Self {
        Self {
            config,
            #[cfg(feature = "sip-policy")]
            ingress_policies: HashMap::new(),
        }
    }

    /// Creates a transport factory with default configuration
    pub fn with_defaults() -> Self {
        Self::new(TransportFactoryConfig::default())
    }

    /// Policy for a listener about to bind: the exact requested address, else
    /// an unspecified address of the same family on the same port. Warns when
    /// policies exist for this transport type and none applies.
    #[cfg(feature = "sip-policy")]
    fn ingress_policy_for(
        &self,
        transport_type: TransportType,
        bind_addr: SocketAddr,
    ) -> Option<IngressPolicy> {
        if let Some(policy) = self.ingress_policies.get(&(transport_type, bind_addr)) {
            return Some(policy.clone());
        }
        if !bind_addr.ip().is_unspecified() {
            let unspecified: std::net::IpAddr = match bind_addr {
                SocketAddr::V4(_) => std::net::Ipv4Addr::UNSPECIFIED.into(),
                SocketAddr::V6(_) => std::net::Ipv6Addr::UNSPECIFIED.into(),
            };
            let wildcard = SocketAddr::new(unspecified, bind_addr.port());
            if let Some(policy) = self.ingress_policies.get(&(transport_type, wildcard)) {
                tracing::debug!(
                    ?transport_type,
                    listener = %bind_addr,
                    policy = %wildcard,
                    "Applying unspecified-address ingress policy to listener"
                );
                return Some(policy.clone());
            }
        }
        for (configured, address) in self.ingress_policies.keys() {
            if *configured == transport_type {
                tracing::warn!(
                    ?transport_type,
                    listener = %bind_addr,
                    policy_address = %address,
                    "Listener binds without an ingress policy; the configured policy address does not match it"
                );
            }
        }
        None
    }

    /// Configure early screening for a future transport bind, keyed by the
    /// transport type and requested bind address. A policy keyed by an
    /// unspecified address (`0.0.0.0` or `[::]`) also applies to a listener on
    /// a concrete address of the same family, port and transport when no
    /// exact policy exists for it. A listener of the same transport type that
    /// matches no policy logs a warning naming the unmatched policy address.
    #[cfg(feature = "sip-policy")]
    pub fn with_ingress_policy(
        mut self,
        transport: TransportType,
        bind_addr: SocketAddr,
        policy: IngressPolicy,
    ) -> Self {
        self.ingress_policies.insert((transport, bind_addr), policy);
        self
    }

    /// Creates a transport of the specified type bound to the given address
    pub async fn create_transport(
        &self,
        transport_type: TransportType,
        bind_addr: SocketAddr,
    ) -> Result<(Arc<dyn Transport>, mpsc::Receiver<TransportEvent>)> {
        #[cfg(feature = "sip-policy")]
        let ingress_policy = self.ingress_policy_for(transport_type, bind_addr);
        match transport_type {
            TransportType::Udp => {
                let options = UdpSocketOptions::new(
                    self.config.udp_recv_buffer_size,
                    self.config.udp_send_buffer_size,
                );
                let parse_config = UdpParseConfig::from_optional_with_dispatch(
                    self.config.udp_parse_workers,
                    self.config.udp_parse_queue_capacity,
                    self.config.udp_parse_dispatch,
                    self.config.channel_capacity,
                );
                #[cfg(feature = "sip-policy")]
                let bind = UdpTransport::bind_with_ingress_policy(
                    bind_addr,
                    Some(self.config.channel_capacity),
                    crate::transport::udp::UDP_SAFE_MAX_BYTES,
                    options,
                    parse_config,
                    crate::transport::udp::MAX_UDP_DATAGRAM_BYTES,
                    ingress_policy,
                );
                #[cfg(not(feature = "sip-policy"))]
                let bind = UdpTransport::bind_with_mtu_socket_options_and_parse_config(
                    bind_addr,
                    Some(self.config.channel_capacity),
                    crate::transport::udp::UDP_SAFE_MAX_BYTES,
                    options,
                    parse_config,
                );
                let (transport, rx) = bind.await?;
                Ok((Arc::new(transport), rx))
            }
            TransportType::Tcp => {
                let flow = TcpFlowConfig::default();
                #[cfg(feature = "sip-policy")]
                let flow = match ingress_policy {
                    Some(policy) => flow.with_ingress_policy(policy),
                    None => flow,
                };
                let (transport, rx) = TcpTransport::bind_with_flow_config(
                    bind_addr,
                    Some(self.config.channel_capacity),
                    Some(self.config.pool_config.clone()),
                    None,
                    flow,
                )
                .await?;
                Ok((Arc::new(transport), rx))
            }
            TransportType::Tls => {
                use std::path::PathBuf;
                let client_cfg = TlsClientConfig {
                    extra_ca_path: self.config.tls_ca_path.as_ref().map(PathBuf::from),
                    insecure_skip_verify: self.config.tls_insecure_skip_verify,
                    client_cert_path: self.config.tls_client_cert_path.as_ref().map(PathBuf::from),
                    client_key_path: self.config.tls_client_key_path.as_ref().map(PathBuf::from),
                };
                let flow = TlsFlowConfig::default();
                #[cfg(feature = "sip-policy")]
                let flow = match ingress_policy {
                    Some(policy) => flow.with_ingress_policy(policy),
                    None => flow,
                };
                let (transport, rx) = match self.config.tls_role {
                    TlsRole::ClientOnly => {
                        TlsTransport::client_only_with_flow_config(
                            bind_addr,
                            None,
                            None,
                            client_cfg,
                            HandshakeAdmissionConfig::default(),
                            flow,
                        )
                        .await?
                    }
                    TlsRole::ServerOnly | TlsRole::ClientAndServer => {
                        // Check if TLS certificates are provided for listener roles.
                        let cert_path = self.config.tls_cert_path.as_ref().ok_or_else(|| {
                            Error::InvalidState("TLS certificate path not provided".to_string())
                        })?;
                        let key_path = self.config.tls_key_path.as_ref().ok_or_else(|| {
                            Error::InvalidState("TLS key path not provided".to_string())
                        })?;
                        TlsTransport::bind_with_role_and_flow_config(
                            bind_addr,
                            std::path::Path::new(cert_path),
                            std::path::Path::new(key_path),
                            None,
                            None,
                            client_cfg,
                            Default::default(),
                            self.config.tls_role,
                            HandshakeAdmissionConfig::default(),
                            flow,
                        )
                        .await?
                    }
                };
                Ok((Arc::new(transport), rx))
            }
            TransportType::WebSocket | TransportType::SecureWebSocket => {
                let secure = transport_type == TransportType::SecureWebSocket;
                let (cert_path, key_path) = if secure {
                    let cert = self.config.tls_cert_path.as_deref().ok_or_else(|| {
                        Error::InvalidState("TLS certificate path not provided".to_string())
                    })?;
                    let key = self.config.tls_key_path.as_deref().ok_or_else(|| {
                        Error::InvalidState("TLS key path not provided".to_string())
                    })?;
                    (Some(cert), Some(key))
                } else {
                    (None, None)
                };

                #[cfg(feature = "sip-policy")]
                let bind = WebSocketTransport::bind_with_ingress_policy(
                    bind_addr,
                    secure,
                    cert_path,
                    key_path,
                    Some(self.config.channel_capacity),
                    HandshakeAdmissionConfig::default(),
                    None,
                    ingress_policy,
                );
                #[cfg(not(feature = "sip-policy"))]
                let bind = WebSocketTransport::bind(
                    bind_addr,
                    secure,
                    cert_path,
                    key_path,
                    Some(self.config.channel_capacity),
                );
                let (transport, rx) = bind.await?;
                Ok((Arc::new(transport), rx))
            }
        }
    }

    /// Creates a transport based on a SIP URI scheme
    pub async fn create_transport_for_scheme(
        &self,
        scheme: &str,
        bind_addr: SocketAddr,
    ) -> Result<(Arc<dyn Transport>, mpsc::Receiver<TransportEvent>)> {
        let transport_type = TransportType::from_scheme(scheme)?;
        self.create_transport(transport_type, bind_addr).await
    }

    /// Returns the configuration of this factory
    pub fn config(&self) -> &TransportFactoryConfig {
        &self.config
    }
}

// Unit tests for the transport factory
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_transport_type_from_scheme() {
        assert_eq!(
            TransportType::from_scheme("sip").unwrap(),
            TransportType::Udp
        );
        assert_eq!(
            TransportType::from_scheme("sips").unwrap(),
            TransportType::Tls
        );
        assert_eq!(
            TransportType::from_scheme("tcp").unwrap(),
            TransportType::Tcp
        );
        assert_eq!(
            TransportType::from_scheme("udp").unwrap(),
            TransportType::Udp
        );
        assert_eq!(
            TransportType::from_scheme("tls").unwrap(),
            TransportType::Tls
        );
        assert_eq!(
            TransportType::from_scheme("ws").unwrap(),
            TransportType::WebSocket
        );
        assert_eq!(
            TransportType::from_scheme("wss").unwrap(),
            TransportType::SecureWebSocket
        );

        // Case insensitivity
        assert_eq!(
            TransportType::from_scheme("SIP").unwrap(),
            TransportType::Udp
        );
        assert_eq!(
            TransportType::from_scheme("SIPS").unwrap(),
            TransportType::Tls
        );

        // Unsupported schemes
        assert!(TransportType::from_scheme("http").is_err());
        assert!(TransportType::from_scheme("ftp").is_err());
    }

    #[test]
    fn test_transport_type_properties() {
        // Test is_secure
        assert!(!TransportType::Udp.is_secure());
        assert!(!TransportType::Tcp.is_secure());
        assert!(TransportType::Tls.is_secure());
        assert!(!TransportType::WebSocket.is_secure());
        assert!(TransportType::SecureWebSocket.is_secure());

        // Test is_connection_oriented
        assert!(!TransportType::Udp.is_connection_oriented());
        assert!(TransportType::Tcp.is_connection_oriented());
        assert!(TransportType::Tls.is_connection_oriented());
        assert!(TransportType::WebSocket.is_connection_oriented());
        assert!(TransportType::SecureWebSocket.is_connection_oriented());

        // Test default_port
        assert_eq!(TransportType::Udp.default_port(), 5060);
        assert_eq!(TransportType::Tcp.default_port(), 5060);
        assert_eq!(TransportType::Tls.default_port(), 5061);
        assert_eq!(TransportType::WebSocket.default_port(), 80);
        assert_eq!(TransportType::SecureWebSocket.default_port(), 443);
    }

    #[tokio::test]
    async fn test_factory_create_udp_transport() {
        let factory = TransportFactory::with_defaults();

        let bind_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let (transport, _rx) = factory
            .create_transport(TransportType::Udp, bind_addr)
            .await
            .unwrap();

        let bound_addr = transport.local_addr().unwrap();
        assert_ne!(bound_addr.port(), 0);

        transport.close().await.unwrap();
    }

    #[tokio::test]
    async fn test_factory_create_tcp_transport() {
        let factory = TransportFactory::with_defaults();

        let bind_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let (transport, _rx) = factory
            .create_transport(TransportType::Tcp, bind_addr)
            .await
            .unwrap();

        let bound_addr = transport.local_addr().unwrap();
        assert_ne!(bound_addr.port(), 0);

        transport.close().await.unwrap();
    }

    #[cfg(feature = "sip-policy")]
    #[test]
    fn unspecified_address_ingress_policy_matches_concrete_listener_on_same_port() {
        use rvoip_sip_policy::PolicyEngine;

        fn options() -> rvoip_sip_core::Message {
            rvoip_sip_core::parse_message(
                b"OPTIONS sip:service@example.invalid SIP/2.0\r\n\
                  Via: SIP/2.0/UDP 127.0.0.1:5070;branch=z9hG4bK-factory\r\n\
                  From: <sip:caller@example.invalid>;tag=factory\r\n\
                  To: <sip:service@example.invalid>\r\n\
                  Call-ID: factory@example.invalid\r\n\
                  CSeq: 1 OPTIONS\r\n\
                  Max-Forwards: 70\r\n\
                  Content-Length: 0\r\n\r\n",
            )
            .unwrap()
        }
        let engine = Arc::new(PolicyEngine::default());
        let wildcard = IngressPolicy::new(Arc::clone(&engine), "wildcard");
        let exact = IngressPolicy::new(Arc::clone(&engine), "exact");
        let v6 = IngressPolicy::new(engine, "v6");
        let factory = TransportFactory::with_defaults()
            .with_ingress_policy(
                TransportType::Udp,
                "0.0.0.0:5070".parse().unwrap(),
                wildcard.clone(),
            )
            .with_ingress_policy(
                TransportType::Udp,
                "127.0.0.1:5072".parse().unwrap(),
                exact.clone(),
            )
            .with_ingress_policy(TransportType::Tcp, "[::]:5070".parse().unwrap(), v6.clone());
        let source: SocketAddr = "127.0.0.1:5999".parse().unwrap();
        let screen = |policy: Option<IngressPolicy>| {
            policy.expect("policy").screen_message(&options(), source);
        };

        screen(factory.ingress_policy_for(TransportType::Udp, "127.0.0.1:5070".parse().unwrap()));
        assert_eq!(wildcard.stats().evaluated, 1);
        screen(factory.ingress_policy_for(TransportType::Udp, "0.0.0.0:5070".parse().unwrap()));
        assert_eq!(wildcard.stats().evaluated, 2);
        screen(factory.ingress_policy_for(TransportType::Udp, "127.0.0.1:5072".parse().unwrap()));
        assert_eq!(exact.stats().evaluated, 1);
        screen(factory.ingress_policy_for(TransportType::Tcp, "[::1]:5070".parse().unwrap()));
        assert_eq!(v6.stats().evaluated, 1);

        // Different port, family or transport: no policy.
        for (transport, address) in [
            (TransportType::Udp, "127.0.0.1:5071"),
            (TransportType::Udp, "[::1]:5070"),
            (TransportType::Tcp, "127.0.0.1:5070"),
            (TransportType::Udp, "127.0.0.2:5072"),
        ] {
            assert!(
                factory
                    .ingress_policy_for(transport, address.parse().unwrap())
                    .is_none(),
                "{transport:?} {address}"
            );
        }
        assert_eq!(wildcard.stats().evaluated, 2);
    }
}
