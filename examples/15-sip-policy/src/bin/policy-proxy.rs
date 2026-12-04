use std::error::Error;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rvoip_sip_core::builder::{SimpleRequestBuilder, SimpleResponseBuilder};
use rvoip_sip_core::types::headers::HeaderValue;
use rvoip_sip_core::{parse_message, HeaderName, Message, Method, StatusCode, TypedHeader};
use rvoip_sip_dialog::transaction::transport::{TransportManager, TransportManagerConfig};
use rvoip_sip_dialog::transaction::TransactionManager;
use rvoip_sip_policy::{ResolvedRoute, RouteAccess, RouteFacts, RouteOperation};
use rvoip_sip_proxy::{
    ProxyConfig, ProxyRouteLookup, ProxyRouteOperation, ProxyRoutePolicy, ProxyRouteResolver,
    ProxyRouteTarget, ProxyRuntimeOptions, RouteDecision, StatefulProxy,
};
use rvoip_sip_transport::{transport::TransportType, IngressPolicy};
use sip_policy_examples::{policy_engine, LISTENER_ID, SCREENED_PRODUCT};
use tokio::net::UdpSocket;
use tokio::time::timeout;

const PUBLIC: &str = "sip:public@example.invalid";
const PRIVATE: &str = "sip:private@example.invalid";
const LOOPBACK: &str = "127.0.0.1:0";
const DEADLINE: Duration = Duration::from_secs(3);
const QUIET: Duration = Duration::from_millis(80);

struct Routes {
    backend: SocketAddr,
    observations: AtomicUsize,
}

impl ProxyRouteResolver for Routes {
    fn resolve<'a>(&'a self, lookup: ProxyRouteLookup<'a>) -> RouteFacts<'a> {
        self.observations.fetch_add(1, Ordering::Relaxed);
        let ProxyRouteTarget::Socket(route) = lookup.target else {
            return RouteFacts::new(None, None);
        };
        if lookup.operation != ProxyRouteOperation::Forward
            || route.transport_type != Some(TransportType::Udp)
            || route.destination != self.backend
        {
            return RouteFacts::new(None, None);
        }
        let (destination, access) = match lookup.request.uri().to_string().as_str() {
            PUBLIC => ("public", RouteAccess::Public),
            PRIVATE => ("private", RouteAccess::Protected),
            _ => return RouteFacts::new(None, None),
        };
        RouteFacts::new(
            Some(ResolvedRoute::new(
                "example-tenant",
                destination,
                RouteOperation::Inbound,
                access,
            )),
            None,
        )
    }
}

async fn options(
    client: &UdpSocket,
    proxy: SocketAddr,
    call_id: &str,
    destination: &str,
    product: &str,
) -> Result<(), Box<dyn Error>> {
    let source = client.local_addr()?;
    let request = SimpleRequestBuilder::new(Method::Options, destination)?
        .from("Caller", "sip:caller@example.invalid", Some("policy-proxy"))
        .to("Destination", destination, None)
        .call_id(call_id)
        .cseq(1)
        .via_socket_addr(source, "UDP", Some(&format!("z9hG4bK-{call_id}")))
        .max_forwards(70)
        .header(TypedHeader::Other(
            HeaderName::UserAgent,
            HeaderValue::Raw(product.as_bytes().to_vec()),
        ))
        .build();
    client
        .send_to(&Message::Request(request).to_bytes(), proxy)
        .await?;
    Ok(())
}

async fn status(client: &UdpSocket, call_id: &str) -> Result<StatusCode, Box<dyn Error>> {
    let mut bytes = [0; 4096];
    let (len, _) = timeout(DEADLINE, client.recv_from(&mut bytes)).await??;
    let Message::Response(response) = parse_message(&bytes[..len])? else {
        return Err("expected a SIP response".into());
    };
    assert_eq!(response.call_id().unwrap().as_str(), call_id);
    Ok(response.status())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let engine = policy_engine()?;
    let ingress = IngressPolicy::new(Arc::clone(&engine), LISTENER_ID);
    let bind = LOOPBACK.parse()?;
    let (transport, input) = TransportManager::new(TransportManagerConfig {
        enable_udp: true,
        enable_tcp: false,
        enable_ws: false,
        enable_tls: false,
        bind_addresses: vec![bind],
        ..Default::default()
    })
    .await?;
    let mut transport = transport.with_ingress_policy(TransportType::Udp, bind, ingress.clone());
    transport.initialize().await?;
    let address = transport
        .default_transport()
        .await
        .ok_or("missing UDP transport")?
        .local_addr()?;
    let (transactions, events) =
        TransactionManager::with_transport_manager(transport, input, Some(32)).await?;
    let transactions = Arc::new(transactions);

    // The example binds a local backend and routes only to that provisioned socket.
    let backend = UdpSocket::bind(LOOPBACK).await?;
    let backend_address = backend.local_addr()?;
    let routes = Arc::new(Routes {
        backend: backend_address,
        observations: AtomicUsize::new(0),
    });
    let proxy = StatefulProxy::with_options(
        Arc::clone(&transactions),
        Arc::new(move |_| Some(RouteDecision::to(backend_address))),
        ProxyConfig::default(),
        ProxyRuntimeOptions::default()
            .with_route_policy(ProxyRoutePolicy::new(engine, routes.clone())),
    );
    let task = proxy.run(events);
    let client = UdpSocket::bind(LOOPBACK).await?;

    options(&client, address, "screened", PUBLIC, SCREENED_PRODUCT).await?;
    options(&client, address, "denied", PRIVATE, "ExamplePhone").await?;
    assert_eq!(status(&client, "denied").await?, StatusCode::Forbidden);
    let mut bytes = [0; 4096];
    assert!(timeout(QUIET, backend.recv_from(&mut bytes)).await.is_err());

    options(&client, address, "published", PUBLIC, "ExamplePhone").await?;
    let (len, source) = timeout(DEADLINE, backend.recv_from(&mut bytes)).await??;
    assert_eq!(source, address);
    let Message::Request(request) = parse_message(&bytes[..len])? else {
        return Err("expected a forwarded OPTIONS request".into());
    };
    assert_eq!(request.call_id().unwrap().as_str(), "published");
    let response =
        SimpleResponseBuilder::response_from_request(&request, StatusCode::Ok, None).build();
    backend
        .send_to(&Message::Response(response).to_bytes(), address)
        .await?;
    assert_eq!(status(&client, "published").await?, StatusCode::Ok);
    assert!(timeout(QUIET, client.recv_from(&mut bytes)).await.is_err());

    assert_eq!(ingress.stats().evaluated, 3);
    assert_eq!(ingress.stats().discarded, 1);
    assert_eq!(routes.observations.load(Ordering::Relaxed), 2);
    println!("proxy: one silent discard, one 403, one forwarded OPTIONS and 200");

    transactions.shutdown().await;
    task.abort();
    Ok(())
}
