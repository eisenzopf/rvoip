//! A phone may answer long after we cancelled its dial, because the CANCEL is
//! still on its way or got lost. That answer must get its ACK and then a BYE
//! (RFC 3261 sections 9.1 and 13.2.2.4), or the person who picked up hears
//! silence until the phone gives up.
use std::{net::SocketAddr, sync::Arc, time::Duration};

use rvoip_core::{
    adapter::{ConnectionAdapter, EndReason, OriginateRequest},
    capability::CapabilityDescriptor,
    connection::Direction,
    ids::{ParticipantId, SessionId},
};
use rvoip_sip::{
    api::unified::{Config, UnifiedCoordinator},
    SipAdapter,
};
use tokio::{net::UdpSocket, sync::Mutex, time::sleep};

/// How long the phone waits with its answer. The adapter releases a cancelled
/// dial after two seconds.
const ANSWERS_AFTER: Duration = Duration::from_secs(4);

fn header<'a>(message: &'a str, name: &str) -> &'a str {
    message
        .lines()
        .find(|line| line.starts_with(name))
        .unwrap_or_else(|| panic!("{name} in {message}"))
}

/// A response to `request`. The phone names itself in every one but 100.
fn response(request: &str, status: &str, address: SocketAddr) -> String {
    let tag = if status.starts_with("100") {
        ""
    } else {
        ";tag=phone"
    };
    let body = if status.starts_with("200") && request.starts_with("INVITE ") {
        "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
         m=audio 40000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n"
    } else {
        ""
    };
    format!(
        "SIP/2.0 {status}\r\n{}\r\n{}\r\n{}{tag}\r\n{}\r\n{}\r\nContact: <sip:phone@{address}>\r\n\
         Content-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{body}",
        header(request, "Via: "),
        header(request, "From: "),
        header(request, "To: "),
        header(request, "Call-ID: "),
        header(request, "CSeq: "),
        body.len(),
    )
}

/// Rings `rings_after` the INVITE and answers later, without any notice of the
/// CANCEL. Returns the first line of each different request, in order.
async fn phone(socket: Arc<UdpSocket>, rings_after: Duration, seen: Arc<Mutex<Vec<String>>>) {
    let address = socket.local_addr().expect("address");
    let mut packet = vec![0; 65_535];
    loop {
        let (length, from) = socket.recv_from(&mut packet).await.expect("receive");
        let request = String::from_utf8_lossy(&packet[..length]).into_owned();
        let method = request.split(' ').next().unwrap_or_default().to_owned();
        let known = seen.lock().await.contains(&method);
        if !known {
            seen.lock().await.push(method.clone());
        }
        let send = |status: &'static str| {
            let reply = response(&request, status, address);
            let socket = socket.clone();
            async move { socket.send_to(reply.as_bytes(), from).await.expect("send") }
        };
        match method.as_str() {
            "INVITE" if !known => {
                send("100 Trying").await;
                let (ringing, answer) =
                    (send("180 Ringing"), response(&request, "200 OK", address));
                let (socket, seen) = (socket.clone(), seen.clone());
                tokio::spawn(async move {
                    sleep(rings_after).await;
                    ringing.await;
                    sleep(ANSWERS_AFTER).await;
                    // A phone repeats its answer until the ACK arrives.
                    for _ in 0..8 {
                        if seen.lock().await.iter().any(|method| method == "ACK") {
                            break;
                        }
                        socket.send_to(answer.as_bytes(), from).await.expect("send");
                        sleep(Duration::from_millis(500)).await;
                    }
                });
            }
            "CANCEL" | "BYE" => {
                send("200 OK").await;
            }
            _ => {}
        }
    }
}

/// Dials a phone and gives up after `gives_up_after`.
async fn abandoned_dial(rings_after: Duration, gives_up_after: Duration) -> Vec<String> {
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("bind"));
    let address = socket.local_addr().expect("address");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let phone = tokio::spawn(phone(socket, rings_after, seen.clone()));
    let coordinator = UnifiedCoordinator::new(Config::local("late-answer", 0))
        .await
        .expect("coordinator");
    let adapter = SipAdapter::new(coordinator.clone()).await.expect("adapter");
    let dial = adapter
        .originate(OriginateRequest::new(
            SessionId::new(),
            ParticipantId::new(),
            format!("sip:phone@{address}"),
            Direction::Outbound,
            CapabilityDescriptor::default(),
        ))
        .await
        .expect("originate")
        .connection
        .id
        .clone();
    let activation = {
        let (adapter, dial) = (adapter.clone(), dial.clone());
        tokio::spawn(async move { adapter.activate_outbound(dial).await })
    };
    sleep(gives_up_after).await;
    // The phone has not confirmed the end, so the result may be an error.
    let _ = adapter.end(dial, EndReason::Normal).await;
    assert!(activation.await.expect("join").is_err());

    sleep(rings_after + ANSWERS_AFTER + Duration::from_secs(2)).await;
    phone.abort();
    let _ = coordinator
        .shutdown_gracefully(Some(Duration::from_secs(1)))
        .await;
    let seen = seen.lock().await.clone();
    seen
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_answer_after_cancel_is_acknowledged_and_ended() {
    let seen = abandoned_dial(Duration::from_millis(100), Duration::from_millis(500)).await;
    assert_eq!(seen, ["INVITE", "CANCEL", "ACK", "BYE"]);
}

/// The dial is over before the phone rings. A 100 already allows the CANCEL.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_phone_that_starts_to_ring_after_we_gave_up_is_cancelled() {
    let seen = abandoned_dial(Duration::from_secs(4), Duration::from_millis(500)).await;
    assert_eq!(seen, ["INVITE", "CANCEL", "ACK", "BYE"]);
}
