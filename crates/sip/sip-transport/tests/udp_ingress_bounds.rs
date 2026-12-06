use std::net::SocketAddr;
use std::time::Duration;

use rvoip_sip_transport::transport::udp::{UdpListener, UDP_SAFE_MAX_BYTES};
use rvoip_sip_transport::{
    IngressFailureReason, Transport, TransportEvent, UdpSocketOptions, UdpTransport,
};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::time::{timeout, Instant};

const DATAGRAM_LIMIT: usize = 512;
const TEST_TIMEOUT: Duration = Duration::from_secs(3);

fn loopback() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 0))
}

fn options(sequence: u8, body: &str) -> Vec<u8> {
    format!(
        concat!(
            "OPTIONS sip:service@example.invalid SIP/2.0\r\n",
            "Via: SIP/2.0/UDP 127.0.0.1:5060;branch=z9hG4bK-udp-boundary-{sequence}\r\n",
            "From: <sip:fixture@example.invalid>;tag=fixture\r\n",
            "To: <sip:service@example.invalid>\r\n",
            "Call-ID: udp-boundary-{sequence}@example.invalid\r\n",
            "CSeq: {sequence} OPTIONS\r\n",
            "Max-Forwards: 70\r\n",
            "Content-Type: text/plain\r\n",
            "Content-Length: {body_len:04}\r\n\r\n{body}",
        ),
        sequence = sequence,
        body_len = body.len(),
        body = body,
    )
    .into_bytes()
}

fn message_with_size(sequence: u8, size: usize) -> Vec<u8> {
    let body = "x".repeat(size - options(sequence, "").len());
    let bytes = options(sequence, &body);
    assert_eq!(bytes.len(), size);
    bytes
}

async fn bind_bounded() -> (UdpTransport, mpsc::Receiver<TransportEvent>) {
    UdpTransport::bind_with_datagram_limit(
        loopback(),
        Some(8),
        UDP_SAFE_MAX_BYTES,
        UdpSocketOptions::default(),
        None,
        DATAGRAM_LIMIT,
    )
    .await
    .unwrap()
}

async fn assert_received_once(events: &mut mpsc::Receiver<TransportEvent>, expected: &[u8]) {
    let event = timeout(TEST_TIMEOUT, events.recv())
        .await
        .expect("SIP message not delivered")
        .unwrap();
    let TransportEvent::MessageReceived {
        raw_bytes: Some(bytes),
        ..
    } = event
    else {
        panic!("expected a decoded UDP message, got {event:?}");
    };
    assert_eq!(bytes.as_ref(), expected);
}

async fn wait_for_count(transport: &UdpTransport, reason: IngressFailureReason, expected: u64) {
    let deadline = Instant::now() + TEST_TIMEOUT;
    loop {
        let value = Transport::ingress_failure_stats(transport)
            .unwrap()
            .count(reason);
        if value >= expected {
            assert_eq!(value, expected, "{reason:?}");
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{reason:?} count stayed at {value}"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

#[tokio::test]
async fn datagram_limit_accepts_neighbors_and_counts_rejection_without_sip_delivery() {
    let (receiver, mut events) = bind_bounded().await;
    let sender = UdpSocket::bind(loopback()).await.unwrap();
    let addr = receiver.local_addr().unwrap();
    assert_eq!(receiver.max_safe_message_size(), UDP_SAFE_MAX_BYTES);

    for (sequence, size) in [(1, DATAGRAM_LIMIT - 1), (2, DATAGRAM_LIMIT)] {
        let packet = message_with_size(sequence, size);
        sender.send_to(&packet, addr).await.unwrap();
        assert_received_once(&mut events, &packet).await;
    }

    let over_limit = message_with_size(3, DATAGRAM_LIMIT + 1);
    sender.send_to(&over_limit, addr).await.unwrap();
    wait_for_count(&receiver, IngressFailureReason::DatagramTooLarge, 1).await;

    let next = options(4, "");
    sender.send_to(&next, addr).await.unwrap();
    assert_received_once(&mut events, &next).await;
    assert!(
        events.try_recv().is_err(),
        "duplicate or rejected datagram delivered"
    );
    receiver.close().await.unwrap();
}

#[tokio::test]
async fn datagram_boundaries_and_parse_errors_are_counted_before_transactions() {
    let (receiver, mut events) = bind_bounded().await;
    let sender = UdpSocket::bind(loopback()).await.unwrap();
    let addr = receiver.local_addr().unwrap();

    let message = options(1, "fixture");
    sender
        .send_to(&message[..message.len() - 2], addr)
        .await
        .unwrap();
    wait_for_count(&receiver, IngressFailureReason::IncompleteFrame, 1).await;
    assert!(matches!(
        timeout(TEST_TIMEOUT, events.recv()).await.unwrap(),
        Some(TransportEvent::MalformedRequest { .. } | TransportEvent::Error { .. })
    ));

    sender
        .send_to(b"fixture\r\nContent-Length: 0\r\n\r\n", addr)
        .await
        .unwrap();
    wait_for_count(&receiver, IngressFailureReason::Parse, 1).await;
    assert!(matches!(
        timeout(TEST_TIMEOUT, events.recv()).await.unwrap(),
        Some(TransportEvent::Error { .. })
    ));

    let mut datagram = message.clone();
    datagram.extend_from_slice(b"\r\n");
    sender.send_to(&datagram, addr).await.unwrap();
    assert_received_once(&mut events, &message).await;
    assert!(
        events.try_recv().is_err(),
        "UDP suffix produced another event"
    );
    receiver.close().await.unwrap();
}

#[tokio::test]
async fn raw_listener_drain_rejects_an_oversized_datagram_then_returns_the_next() {
    let listener =
        UdpListener::bind_with_datagram_limit(loopback(), UdpSocketOptions::default(), 4)
            .await
            .unwrap();
    let sender = UdpSocket::bind(loopback()).await.unwrap();
    let addr = listener.local_addr().unwrap();
    sender.send_to(b"hello", addr).await.unwrap();
    sender.send_to(b"test", addr).await.unwrap();
    timeout(TEST_TIMEOUT, listener.socket().readable())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        listener.try_receive(),
        Err(rvoip_sip_transport::Error::MessageTooLarge(5))
    ));
    let (received, _, _) = timeout(TEST_TIMEOUT, listener.receive())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(received.as_ref(), b"test");
}
