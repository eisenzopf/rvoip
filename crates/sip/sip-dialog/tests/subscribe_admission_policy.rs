//! Inbound SUBSCRIBE admission, limits and cleanup on a live dialog stack.
//!
//! A raw UDP socket plays an untrusted subscriber against a real
//! `UnifiedDialogApi` bound to localhost:
//!
//! - with the default configuration no anonymous SUBSCRIBE is accepted and no
//!   subscription state is kept;
//! - with an opted-in event package the SUBSCRIBE gets `200 OK` with a clamped
//!   `Expires`, a NOTIFY reaches the subscriber, and an unsubscribe frees the
//!   subscription;
//! - beyond the per-source cap the answer is `503` with `Retry-After`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use rvoip_sip_dialog::api::unified::{NotifyRequestOptions, UnifiedDialogApi};
use rvoip_sip_dialog::config::DialogManagerConfig;
use rvoip_sip_dialog::subscription::SubscriptionPolicy;
use tokio::net::UdpSocket;

async fn dialog_api(port: u16, policy: Option<SubscriptionPolicy>) -> Arc<UnifiedDialogApi> {
    let bind: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut builder =
        DialogManagerConfig::hybrid(bind).with_from_uri(&format!("sip:notifier@127.0.0.1:{port}"));
    if let Some(policy) = policy {
        builder = builder
            .with_dialog_config(move |dialog| dialog.with_subscription_policy(policy.clone()));
    }
    let api = UnifiedDialogApi::create(builder.build())
        .await
        .expect("create dialog api");
    api.start().await.expect("start dialog api");
    Arc::new(api)
}

fn subscribe_wire(
    port: u16,
    me: SocketAddr,
    index: usize,
    event: &str,
    expires: u32,
    to_tag: Option<&str>,
    cseq: u32,
) -> String {
    let to_tag = to_tag.map(|tag| format!(";tag={tag}")).unwrap_or_default();
    format!(
        "SUBSCRIBE sip:victim@127.0.0.1:{port} SIP/2.0\r\n\
         Via: SIP/2.0/UDP {me};branch=z9hG4bK-sub{index}-{cseq};rport\r\n\
         From: <sip:anon@{me}>;tag=t{index}\r\n\
         To: <sip:victim@127.0.0.1:{port}>{to_tag}\r\n\
         Call-ID: admission-{index}@evil\r\n\
         CSeq: {cseq} SUBSCRIBE\r\n\
         Max-Forwards: 70\r\n\
         Contact: <sip:anon@{me}>\r\n\
         Event: {event}\r\n\
         Expires: {expires}\r\n\
         Content-Length: 0\r\n\r\n"
    )
}

/// Receive datagrams until one satisfies `want` or the deadline passes.
async fn recv_matching(
    socket: &UdpSocket,
    deadline: Duration,
    mut want: impl FnMut(&str) -> bool,
) -> Option<String> {
    let mut buf = vec![0u8; 8192];
    let until = tokio::time::Instant::now() + deadline;
    loop {
        match tokio::time::timeout_at(until, socket.recv_from(&mut buf)).await {
            Ok(Ok((len, _))) => {
                let text = String::from_utf8_lossy(&buf[..len]).to_string();
                if want(&text) {
                    return Some(text);
                }
            }
            _ => return None,
        }
    }
}

fn status_line(message: &str) -> &str {
    message.lines().next().unwrap_or("")
}

fn header<'a>(message: &'a str, name: &str) -> Option<&'a str> {
    message.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then_some(value.trim())
    })
}

fn to_tag(message: &str) -> String {
    let to = header(message, "To").expect("To header");
    to.split(";tag=")
        .nth(1)
        .map(|tag| tag.split(';').next().unwrap().to_string())
        .expect("To tag")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_config_rejects_anonymous_subscribe_flood_without_state() {
    let port = 17_941;
    let api = dialog_api(port, None).await;
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let me = socket.local_addr().unwrap();

    let n = 30;
    for i in 0..n {
        let event = ["dialog", "presence", "message-summary", "refer"][i % 4];
        let message = subscribe_wire(port, me, i, event, 86400, None, 1);
        socket
            .send_to(message.as_bytes(), ("127.0.0.1", port))
            .await
            .unwrap();
    }

    let mut codes = std::collections::BTreeMap::<String, usize>::new();
    let mut buf = vec![0u8; 8192];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while codes.values().sum::<usize>() < n {
        match tokio::time::timeout_at(deadline, socket.recv_from(&mut buf)).await {
            Ok(Ok((len, _))) => {
                let text = String::from_utf8_lossy(&buf[..len]).to_string();
                *codes.entry(status_line(&text).to_string()).or_default() += 1;
            }
            _ => break,
        }
    }
    assert_eq!(
        codes.get("SIP/2.0 403 Forbidden").copied(),
        Some(n),
        "every anonymous SUBSCRIBE must be refused: {codes:?}"
    );
    assert!(
        !codes.keys().any(|line| line.contains(" 200 ")),
        "no anonymous SUBSCRIBE may be accepted: {codes:?}"
    );
    let manager = api.subscription_manager().expect("subscription manager");
    assert_eq!(manager.active_subscription_count(), 0);
    api.stop().await.ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opted_in_subscription_gets_200_notify_and_unsubscribe_frees_it() {
    let port = 17_943;
    let api = dialog_api(
        port,
        Some(SubscriptionPolicy::default().accept_event_packages(["presence"])),
    )
    .await;
    let manager = api
        .subscription_manager()
        .expect("subscription manager")
        .clone();
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let me = socket.local_addr().unwrap();

    // A package the application did not enable is still refused.
    socket
        .send_to(
            subscribe_wire(port, me, 1, "dialog", 600, None, 1).as_bytes(),
            ("127.0.0.1", port),
        )
        .await
        .unwrap();
    let refused = recv_matching(&socket, Duration::from_secs(5), |m| {
        m.starts_with("SIP/2.0")
    })
    .await
    .expect("response to dialog SUBSCRIBE");
    assert_eq!(status_line(&refused), "SIP/2.0 403 Forbidden");

    // The enabled package is accepted, with Expires clamped to 3600.
    socket
        .send_to(
            subscribe_wire(port, me, 2, "presence", 86400, None, 1).as_bytes(),
            ("127.0.0.1", port),
        )
        .await
        .unwrap();
    let ok = recv_matching(&socket, Duration::from_secs(5), |m| {
        m.starts_with("SIP/2.0")
    })
    .await
    .expect("response to presence SUBSCRIBE");
    assert_eq!(status_line(&ok), "SIP/2.0 200 OK", "{ok}");
    assert_eq!(header(&ok, "Expires"), Some("3600"));
    let local_tag = to_tag(&ok);

    let subscriptions = manager.active_subscriptions();
    assert_eq!(subscriptions.len(), 1);
    let dialog_id = subscriptions[0].clone();
    manager.activate_subscription(&dialog_id).await.unwrap();

    // The notifier can NOTIFY the accepted subscriber.
    api.send_notify_with_options(
        &dialog_id,
        NotifyRequestOptions {
            event: "presence".to_string(),
            subscription_state: "active;expires=3600".to_string(),
            content_type: Some("application/pidf+xml".to_string()),
            body: Some(Bytes::from_static(b"<presence/>")),
            subscription_id: None,
            extra_headers: Vec::new(),
        },
    )
    .await
    .expect("send NOTIFY");
    let notify = recv_matching(&socket, Duration::from_secs(5), |m| {
        m.starts_with("NOTIFY ")
    })
    .await
    .expect("NOTIFY reaches the subscriber");
    assert!(header(&notify, "Event").is_some_and(|e| e.starts_with("presence")));
    assert!(notify.contains(&format!("tag={local_tag}")), "{notify}");
    // Acknowledge the NOTIFY so its transaction completes.
    let mut ack = String::from("SIP/2.0 200 OK\r\n");
    for name in ["Via", "From", "To", "Call-ID", "CSeq"] {
        if let Some(value) = header(&notify, name) {
            ack.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    ack.push_str("Content-Length: 0\r\n\r\n");
    socket
        .send_to(ack.as_bytes(), ("127.0.0.1", port))
        .await
        .unwrap();

    // Unsubscribe inside the subscription frees it.
    socket
        .send_to(
            subscribe_wire(port, me, 2, "presence", 0, Some(&local_tag), 2).as_bytes(),
            ("127.0.0.1", port),
        )
        .await
        .unwrap();
    let unsubscribed = recv_matching(&socket, Duration::from_secs(5), |m| {
        m.starts_with("SIP/2.0") && header(m, "CSeq") == Some("2 SUBSCRIBE")
    })
    .await
    .expect("response to unsubscribe");
    assert_eq!(status_line(&unsubscribed), "SIP/2.0 200 OK");
    assert_eq!(header(&unsubscribed, "Expires"), Some("0"));
    assert_eq!(manager.active_subscription_count(), 0);
    api.stop().await.ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscriptions_beyond_the_per_source_cap_get_503() {
    let port = 17_945;
    let api = dialog_api(
        port,
        Some(SubscriptionPolicy::accept_all().with_max_subscriptions_per_source(2)),
    )
    .await;
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let me = socket.local_addr().unwrap();

    let mut statuses = Vec::new();
    for i in 0..3 {
        socket
            .send_to(
                subscribe_wire(port, me, 10 + i, "presence", 600, None, 1).as_bytes(),
                ("127.0.0.1", port),
            )
            .await
            .unwrap();
        let response = recv_matching(&socket, Duration::from_secs(5), |m| {
            m.starts_with("SIP/2.0")
        })
        .await
        .expect("SUBSCRIBE response");
        statuses.push(response);
    }
    assert_eq!(status_line(&statuses[0]), "SIP/2.0 200 OK");
    assert_eq!(status_line(&statuses[1]), "SIP/2.0 200 OK");
    assert_eq!(status_line(&statuses[2]), "SIP/2.0 503 Service Unavailable");
    assert!(header(&statuses[2], "Retry-After").is_some());
    let manager = api.subscription_manager().expect("subscription manager");
    assert_eq!(manager.active_subscription_count(), 2);
    api.stop().await.ok();
}
