//! Inbound SUBSCRIBE admission through the public `Config`.
//!
//! An untrusted party sends SUBSCRIBE requests from a raw UDP socket to a
//! `UnifiedCoordinator`. With the default `Config` none is accepted (and none
//! is granted a long `Expires`); with `Config::sip_subscription_policy`
//! opting in to one event package, that package is accepted with `Expires`
//! clamped to the policy maximum while the others stay refused.

use std::collections::BTreeMap;
use std::time::Duration;

use rvoip_sip::{Config, SubscriptionPolicy, UnifiedCoordinator};
use tokio::net::UdpSocket;

fn subscribe_wire(port: u16, me: std::net::SocketAddr, index: usize, event: &str) -> String {
    format!(
        "SUBSCRIBE sip:victim@127.0.0.1:{port} SIP/2.0\r\n\
         Via: SIP/2.0/UDP {me};branch=z9hG4bK-sub{index};rport\r\n\
         From: <sip:anon@evil.example>;tag=t{index}\r\n\
         To: <sip:victim@127.0.0.1>\r\n\
         Call-ID: flood-{index}@evil\r\n\
         CSeq: 1 SUBSCRIBE\r\n\
         Max-Forwards: 70\r\n\
         Contact: <sip:anon@{me}>\r\n\
         Event: {event}\r\n\
         Expires: 86400\r\n\
         Content-Length: 0\r\n\r\n"
    )
}

/// Send one SUBSCRIBE per event in `events` and collect each response by
/// Call-ID index: (status line, Expires header).
async fn subscribe_all(port: u16, events: &[&str]) -> BTreeMap<usize, (String, Option<String>)> {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let me = socket.local_addr().unwrap();
    for (index, event) in events.iter().enumerate() {
        socket
            .send_to(
                subscribe_wire(port, me, index, event).as_bytes(),
                ("127.0.0.1", port),
            )
            .await
            .unwrap();
        if index % 10 == 9 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    let mut responses = BTreeMap::new();
    let mut buf = vec![0u8; 8192];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while responses.len() < events.len() {
        let Ok(Ok((len, _))) = tokio::time::timeout_at(deadline, socket.recv_from(&mut buf)).await
        else {
            break;
        };
        let text = String::from_utf8_lossy(&buf[..len]).to_string();
        let status = text.lines().next().unwrap_or("").to_string();
        let mut index = None;
        let mut expires = None;
        for line in text.lines() {
            if let Some(value) = line.strip_prefix("Call-ID:") {
                index = value
                    .trim()
                    .strip_prefix("flood-")
                    .and_then(|rest| rest.split('@').next())
                    .and_then(|n| n.parse::<usize>().ok());
            }
            if let Some(value) = line.strip_prefix("Expires:") {
                expires = Some(value.trim().to_string());
            }
        }
        if let Some(index) = index {
            responses.insert(index, (status, expires));
        }
    }
    responses
}

fn config(name: &str, port: u16, media_start: u16) -> Config {
    let mut config = Config::local(name, port);
    config.media_port_start = media_start;
    config.media_port_end = media_start + 100;
    config
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn default_config_does_not_accept_anonymous_subscribe_flood() {
    let port = 17_951;
    let _coordinator = UnifiedCoordinator::new(config("victim", port, 28_300))
        .await
        .expect("coordinator");
    tokio::time::sleep(Duration::from_millis(300)).await;

    let events: Vec<&str> = (0..30)
        .map(|i| ["dialog", "presence", "message-summary", "refer"][i % 4])
        .collect();
    let responses = subscribe_all(port, &events).await;

    assert_eq!(
        responses.len(),
        events.len(),
        "every SUBSCRIBE gets a final response: {responses:?}"
    );
    for (index, (status, expires)) in &responses {
        assert_eq!(
            status, "SIP/2.0 403 Forbidden",
            "SUBSCRIBE {index} ({}) must be refused",
            events[*index]
        );
        assert!(expires.is_none(), "a refusal grants no Expires");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn opted_in_package_is_accepted_with_clamped_expires() {
    let port = 17_953;
    let config = config("notifier", port, 28_500).with_sip_subscription_policy(
        SubscriptionPolicy::default().accept_event_packages(["presence"]),
    );
    let _coordinator = UnifiedCoordinator::new(config).await.expect("coordinator");
    tokio::time::sleep(Duration::from_millis(300)).await;

    let events = ["presence", "dialog", "presence", "message-summary"];
    let responses = subscribe_all(port, &events).await;
    assert_eq!(responses.len(), events.len(), "{responses:?}");
    for (index, (status, expires)) in &responses {
        if events[*index] == "presence" {
            assert_eq!(status, "SIP/2.0 200 OK");
            assert_eq!(expires.as_deref(), Some("3600"), "Expires is clamped");
        } else {
            assert_eq!(status, "SIP/2.0 403 Forbidden", "{}", events[*index]);
        }
    }
}

#[test]
fn default_config_carries_the_safe_subscription_policy() {
    let config = Config::local("policy", 5060);
    assert_eq!(
        config.sip_subscription_policy,
        SubscriptionPolicy::default()
    );
    assert!(!config.sip_subscription_policy.admission.admits("presence"));
    assert_eq!(config.sip_subscription_policy.max_expires_secs, 3600);
    let legacy = config.with_sip_subscription_policy(SubscriptionPolicy::accept_all());
    assert!(legacy.sip_subscription_policy.admission.admits("dialog"));
}
