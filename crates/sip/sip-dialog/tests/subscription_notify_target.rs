//! NOTIFY requests follow the subscription dialog's remote target and route
//! set (RFC 6665 §4.1.2, RFC 3261 §12.1.1).
//!
//! Raw UDP sockets play the subscriber and a record-routing proxy against a
//! real `UnifiedDialogApi` on an OS-assigned localhost port:
//!
//! - a SUBSCRIBE whose From URI differs from its Contact gets its NOTIFY at
//!   the Contact, and a re-SUBSCRIBE with a new Contact moves later NOTIFYs;
//! - Record-Route on the SUBSCRIBE becomes the NOTIFY's Route, so the NOTIFY
//!   goes to the first proxy with the Contact as Request-URI.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use rvoip_sip_dialog::api::unified::{NotifyRequestOptions, UnifiedDialogApi};
use rvoip_sip_dialog::config::DialogManagerConfig;
use rvoip_sip_dialog::subscription::SubscriptionPolicy;
use rvoip_sip_dialog::transaction::transport::{TransportManager, TransportManagerConfig};
use rvoip_sip_dialog::transaction::TransactionManager;
use rvoip_sip_dialog::DialogId;
use tokio::net::UdpSocket;

/// A notifier accepting `presence` subscriptions on an OS-assigned port.
async fn notifier() -> (Arc<UnifiedDialogApi>, SocketAddr) {
    let transport_config = TransportManagerConfig {
        enable_udp: true,
        enable_tcp: false,
        enable_ws: false,
        enable_tls: false,
        bind_addresses: vec!["127.0.0.1:0".parse().unwrap()],
        ..Default::default()
    };
    let (mut transport, transport_rx) = TransportManager::new(transport_config)
        .await
        .expect("create transport");
    transport.initialize().await.expect("initialize transport");
    let bound = transport
        .default_transport()
        .await
        .expect("default transport")
        .local_addr()
        .expect("bound address");
    let (transaction_manager, global_rx) =
        TransactionManager::with_transport_manager_shared(transport, transport_rx, Some(100))
            .await
            .expect("create transaction manager");
    let policy = SubscriptionPolicy::default().accept_event_packages(["presence"]);
    let config = DialogManagerConfig::hybrid(bound)
        .with_from_uri(&format!("sip:notifier@{bound}"))
        .with_dialog_config(move |dialog| dialog.with_subscription_policy(policy.clone()))
        .build();
    let api = UnifiedDialogApi::with_shared_global_events(
        Arc::new(transaction_manager),
        global_rx,
        config,
    )
    .await
    .expect("create dialog api");
    api.start().await.expect("start dialog api");
    (Arc::new(api), bound)
}

/// One SUBSCRIBE on the wire. `via` is where responses go; `from` and
/// `contact` are deliberately independent.
struct Subscribe<'a> {
    notifier: SocketAddr,
    via: SocketAddr,
    from: SocketAddr,
    contact: SocketAddr,
    record_route: Option<&'a str>,
    call_id: &'a str,
    to_tag: Option<&'a str>,
    cseq: u32,
}

impl Subscribe<'_> {
    fn wire(&self) -> String {
        let Subscribe {
            notifier,
            via,
            from,
            contact,
            record_route,
            call_id,
            to_tag,
            cseq,
        } = self;
        let to_tag = to_tag.map(|tag| format!(";tag={tag}")).unwrap_or_default();
        let record_route = record_route
            .map(|routes| format!("Record-Route: {routes}\r\n"))
            .unwrap_or_default();
        format!(
            "SUBSCRIBE sip:presentity@{notifier} SIP/2.0\r\n\
             Via: SIP/2.0/UDP {via};branch=z9hG4bK-{call_id}-{cseq};rport\r\n\
             {record_route}\
             From: <sip:watcher@{from}>;tag=watcher-{call_id}\r\n\
             To: <sip:presentity@{notifier}>{to_tag}\r\n\
             Call-ID: {call_id}@watcher\r\n\
             CSeq: {cseq} SUBSCRIBE\r\n\
             Max-Forwards: 70\r\n\
             Contact: <sip:watcher@{contact}>\r\n\
             Event: presence\r\n\
             Expires: 600\r\n\
             Content-Length: 0\r\n\r\n"
        )
    }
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

fn header<'a>(message: &'a str, name: &str) -> Option<&'a str> {
    headers(message, name).into_iter().next()
}

fn headers<'a>(message: &'a str, name: &str) -> Vec<&'a str> {
    message
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case(name)
                .then_some(value.trim())
        })
        .collect()
}

fn to_tag(message: &str) -> String {
    let to = header(message, "To").expect("To header");
    to.split(";tag=")
        .nth(1)
        .map(|tag| tag.split(';').next().unwrap().to_string())
        .expect("To tag")
}

async fn subscribe(socket: &UdpSocket, notifier: SocketAddr, request: &Subscribe<'_>) -> String {
    socket
        .send_to(request.wire().as_bytes(), notifier)
        .await
        .unwrap();
    let cseq = format!("{} SUBSCRIBE", request.cseq);
    let response = recv_matching(socket, Duration::from_secs(5), |m| {
        m.starts_with("SIP/2.0") && header(m, "CSeq") == Some(cseq.as_str())
    })
    .await
    .expect("SUBSCRIBE response");
    assert!(response.starts_with("SIP/2.0 200 OK"), "{response}");
    response
}

async fn send_notify(api: &UnifiedDialogApi, dialog_id: &DialogId) {
    api.send_notify_with_options(
        dialog_id,
        NotifyRequestOptions {
            event: "presence".to_string(),
            subscription_state: "active;expires=600".to_string(),
            content_type: Some("application/pidf+xml".to_string()),
            body: Some(Bytes::from_static(b"<presence/>")),
            subscription_id: None,
            extra_headers: Vec::new(),
        },
    )
    .await
    .expect("send NOTIFY");
}

/// Answer a NOTIFY with `200 OK` so its transaction completes.
async fn answer_notify(socket: &UdpSocket, notify: &str, notifier: SocketAddr) {
    let mut ok = String::from("SIP/2.0 200 OK\r\n");
    for name in ["Via", "From", "To", "Call-ID", "CSeq"] {
        if let Some(value) = header(notify, name) {
            ok.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    ok.push_str("Content-Length: 0\r\n\r\n");
    socket.send_to(ok.as_bytes(), notifier).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notify_goes_to_the_subscribe_contact_not_the_from_uri() {
    let (api, notifier) = notifier().await;
    let manager = api
        .subscription_manager()
        .expect("subscription manager")
        .clone();
    // The From URI names a live socket too, so a NOTIFY aimed at it would be
    // seen rather than lost.
    let from = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let contact = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let from_addr = from.local_addr().unwrap();
    let contact_addr = contact.local_addr().unwrap();

    let ok = subscribe(
        &from,
        notifier,
        &Subscribe {
            notifier,
            via: from_addr,
            from: from_addr,
            contact: contact_addr,
            record_route: None,
            call_id: "contact-target",
            to_tag: None,
            cseq: 1,
        },
    )
    .await;
    let local_tag = to_tag(&ok);
    let subscriptions = manager.active_subscriptions();
    assert_eq!(subscriptions.len(), 1);
    let dialog_id = subscriptions[0].clone();
    manager.activate_subscription(&dialog_id).await.unwrap();

    send_notify(&api, &dialog_id).await;
    let notify = recv_matching(&contact, Duration::from_secs(5), |m| {
        m.starts_with("NOTIFY ")
    })
    .await
    .expect("NOTIFY reaches the SUBSCRIBE's Contact");
    assert!(
        notify.starts_with(&format!("NOTIFY sip:watcher@{contact_addr} SIP/2.0")),
        "{notify}"
    );
    assert!(header(&notify, "Route").is_none(), "{notify}");
    answer_notify(&contact, &notify, notifier).await;
    assert!(
        recv_matching(&from, Duration::from_millis(300), |m| m
            .starts_with("NOTIFY "))
        .await
        .is_none(),
        "no NOTIFY may go to the From URI"
    );

    // A re-SUBSCRIBE is a target refresh: later NOTIFYs follow its Contact.
    let moved = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let moved_addr = moved.local_addr().unwrap();
    subscribe(
        &from,
        notifier,
        &Subscribe {
            notifier,
            via: from_addr,
            from: from_addr,
            contact: moved_addr,
            record_route: None,
            call_id: "contact-target",
            to_tag: Some(&local_tag),
            cseq: 2,
        },
    )
    .await;
    send_notify(&api, &dialog_id).await;
    let notify = recv_matching(&moved, Duration::from_secs(5), |m| m.starts_with("NOTIFY "))
        .await
        .expect("NOTIFY reaches the refreshed Contact");
    assert!(
        notify.starts_with(&format!("NOTIFY sip:watcher@{moved_addr} SIP/2.0")),
        "{notify}"
    );
    answer_notify(&moved, &notify, notifier).await;
    api.stop().await.ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn record_route_on_subscribe_becomes_route_on_notify() {
    let (api, notifier) = notifier().await;
    let manager = api
        .subscription_manager()
        .expect("subscription manager")
        .clone();
    let subscriber = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let proxy = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let subscriber_addr = subscriber.local_addr().unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    let record_route = format!("<sip:{proxy_addr};lr>, <sip:edge.invalid;lr>");

    subscribe(
        &subscriber,
        notifier,
        &Subscribe {
            notifier,
            via: subscriber_addr,
            from: subscriber_addr,
            contact: subscriber_addr,
            record_route: Some(&record_route),
            call_id: "record-route",
            to_tag: None,
            cseq: 1,
        },
    )
    .await;
    let subscriptions = manager.active_subscriptions();
    assert_eq!(subscriptions.len(), 1);
    let dialog_id = subscriptions[0].clone();
    manager.activate_subscription(&dialog_id).await.unwrap();

    send_notify(&api, &dialog_id).await;
    // Loose routing: the first Route is the next hop and the Request-URI
    // stays the subscriber's Contact.
    let notify = recv_matching(&proxy, Duration::from_secs(5), |m| m.starts_with("NOTIFY "))
        .await
        .expect("NOTIFY reaches the first record-routing proxy");
    assert!(
        notify.starts_with(&format!("NOTIFY sip:watcher@{subscriber_addr} SIP/2.0")),
        "{notify}"
    );
    let route = headers(&notify, "Route").join(", ");
    let first = route
        .find(&format!("sip:{proxy_addr};lr"))
        .unwrap_or_else(|| panic!("Route names the proxy: {notify}"));
    let second = route
        .find("sip:edge.invalid;lr")
        .unwrap_or_else(|| panic!("Route names the second proxy: {notify}"));
    assert!(first < second, "Route keeps Record-Route order: {notify}");
    answer_notify(&proxy, &notify, notifier).await;
    assert!(
        recv_matching(&subscriber, Duration::from_millis(300), |m| m
            .starts_with("NOTIFY "))
        .await
        .is_none(),
        "the NOTIFY must go through the proxy"
    );
    api.stop().await.ok();
}
