use std::io::ErrorKind;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use rvoip_sip_dialog::transaction::{TransactionEvent, TransactionManager};
use rvoip_sip_transport::{IngressFailureReason, TcpFlowConfig, TcpTransport, Transport};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

const TIMEOUT: Duration = Duration::from_secs(3);

fn options(id: &str, padding: &str) -> Vec<u8> {
    format!(
        concat!(
            "OPTIONS sip:fixture@example.invalid SIP/2.0\r\n",
            "Via: SIP/2.0/TCP 127.0.0.1:5060;branch=z9hG4bK-bounds-{id}\r\n",
            "From: <sip:fixture@example.invalid>;tag=fixture\r\n",
            "To: <sip:fixture@example.invalid>\r\n",
            "Call-ID: {id}@example.invalid\r\n",
            "CSeq: 1 OPTIONS\r\n",
            "Max-Forwards: 70\r\n",
            "X-Fixture: {padding}\r\n",
            "Content-Length: 0\r\n\r\n",
        ),
        id = id,
        padding = padding,
    )
    .into_bytes()
}

async fn assert_closed_without_reply(peer: &mut TcpStream) {
    let mut byte = [0];
    match timeout(TIMEOUT, peer.read(&mut byte))
        .await
        .expect("rejected peer socket stayed open")
    {
        Ok(0) => {}
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
            ) => {}
        other => panic!("expected socket closure without a reply: {other:?}"),
    }
}

#[tokio::test]
async fn framing_rejections_do_not_allocate_transactions() {
    let flow = TcpFlowConfig::default()
        .with_max_message_bytes(512)
        .with_pending_read_timeout(Duration::from_millis(150));
    let (transport, transport_events) = TcpTransport::bind_with_flow_config(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        None,
        None,
        None,
        flow,
    )
    .await
    .unwrap();
    let destination = transport.local_addr().unwrap();
    let (manager, mut events) =
        TransactionManager::new(Arc::new(transport.clone()), transport_events, Some(16))
            .await
            .unwrap();

    let mut oversized = TcpStream::connect(destination).await.unwrap();
    oversized
        .write_all(&options("oversized", &"x".repeat(512)))
        .await
        .unwrap();
    assert_closed_without_reply(&mut oversized).await;
    assert_eq!(
        transport
            .ingress_failure_stats()
            .count(IngressFailureReason::FrameTooLarge),
        1
    );
    assert_eq!(manager.retention_counts().server_transactions, 0);
    assert!(
        events.try_recv().is_err(),
        "oversized frame reached the transaction user"
    );

    let mut partial = TcpStream::connect(destination).await.unwrap();
    let unfinished = options("expired", "fixture");
    partial
        .write_all(&unfinished[..unfinished.len() - 2])
        .await
        .unwrap();
    assert_closed_without_reply(&mut partial).await;
    assert_eq!(
        transport
            .ingress_failure_stats()
            .count(IngressFailureReason::PendingReadTimeout),
        1
    );
    assert_eq!(manager.retention_counts().server_transactions, 0);
    assert!(
        events.try_recv().is_err(),
        "expired frame reached the transaction user"
    );

    let mut healthy_peer = TcpStream::connect(destination).await.unwrap();
    healthy_peer
        .write_all(&options("accepted", "fixture"))
        .await
        .unwrap();
    let event = timeout(TIMEOUT, events.recv())
        .await
        .expect("valid frame did not reach the transaction user")
        .unwrap();
    let TransactionEvent::NonInviteRequest { request, .. } = event else {
        panic!("expected new OPTIONS transaction, got {event:?}");
    };
    assert_eq!(
        request.call_id().unwrap().to_string(),
        "accepted@example.invalid"
    );
    assert_eq!(manager.retention_counts().server_transactions, 1);
    assert!(
        events.try_recv().is_err(),
        "unexpected additional transaction event"
    );
    manager.shutdown().await;
    transport.close().await.unwrap();
}
