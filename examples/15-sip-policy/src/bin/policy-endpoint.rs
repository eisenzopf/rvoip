use std::error::Error;
use std::net::SocketAddr;
use std::time::Duration;

use rvoip_sip::{Endpoint, EndpointConfig, IngressPolicy};
use rvoip_sip_core::builder::SimpleRequestBuilder;
use rvoip_sip_core::{parse_message, Message, Method, StatusCode, TypedHeader};
use sip_policy_examples::{policy_engine, LISTENER_ID, SCREENED_PRODUCT};
use tokio::net::UdpSocket;
use tokio::time::timeout;

const LOOPBACK: &str = "127.0.0.1:0";

async fn send_options(
    client: &UdpSocket,
    endpoint: SocketAddr,
    call_id: &str,
    product: &str,
) -> Result<(), Box<dyn Error>> {
    let target = format!("sip:endpoint@{endpoint}");
    let request = SimpleRequestBuilder::new(Method::Options, &target)?
        .from(
            "Caller",
            "sip:caller@example.invalid",
            Some("endpoint-example"),
        )
        .to("Endpoint", &target, None)
        .call_id(call_id)
        .cseq(1)
        .via_socket_addr(
            client.local_addr()?,
            "UDP",
            Some(&format!("z9hG4bK-{call_id}")),
        )
        .max_forwards(70)
        .header(TypedHeader::UserAgent(vec![product.to_owned()]))
        .build();
    client
        .send_to(&Message::Request(request).to_bytes(), endpoint)
        .await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let ingress = IngressPolicy::new(policy_engine()?, LISTENER_ID);
    let client = UdpSocket::bind(LOOPBACK).await?;
    let address = std::net::UdpSocket::bind(LOOPBACK)?.local_addr()?;

    // The programmatic handle survives applying the serializable endpoint profile.
    let endpoint = Endpoint::builder()
        .with_sip_ingress_policy(ingress.clone())
        .config(EndpointConfig {
            bind: Some(address),
            ..EndpointConfig::default()
        })?
        .signaling_only_media(4000)
        .build()
        .await?;

    let mut bytes = [0; 4096];
    send_options(&client, address, "allowed-endpoint", "ExampleClient/1").await?;
    let (len, source) = timeout(Duration::from_secs(3), client.recv_from(&mut bytes)).await??;
    let Message::Response(response) = parse_message(&bytes[..len])? else {
        return Err("expected a SIP response".into());
    };
    assert_eq!(source, address);
    assert_eq!(response.status(), StatusCode::Ok);
    assert_eq!(response.call_id().unwrap().as_str(), "allowed-endpoint");

    send_options(&client, address, "screened-endpoint", SCREENED_PRODUCT).await?;
    assert!(
        timeout(Duration::from_millis(100), client.recv_from(&mut bytes))
            .await
            .is_err(),
        "the screened request produced a response"
    );
    let stats = ingress.stats();
    assert_eq!(stats.evaluated, 2);
    assert_eq!(stats.discarded, 1);
    assert_eq!(stats.would_discard, 0);

    endpoint.shutdown().await?;
    println!("The endpoint answered one OPTIONS request and discarded one signature match.");
    Ok(())
}
