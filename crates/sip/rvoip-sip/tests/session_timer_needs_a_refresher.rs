//! RFC 4028 section 9: a 2xx with `Session-Expires` names the refresher. When
//! the caller offered no timer and nobody is named, nothing was agreed, so the
//! caller must not refresh the session or end it.

// Second-scale session timers need the `test-hooks` feature; every rvoip-sip CI
// lane enables it.
#![cfg(feature = "test-hooks")]

use std::net::SocketAddr;
use std::time::Duration;

use rvoip_sip::{Config, StreamPeer};
use tokio::net::UdpSocket;

struct Peer {
    sip: UdpSocket,
    media: UdpSocket,
}

impl Peer {
    async fn bind() -> Self {
        Self {
            sip: UdpSocket::bind("127.0.0.1:0").await.expect("bind SIP"),
            media: UdpSocket::bind("127.0.0.1:0").await.expect("bind RTP"),
        }
    }

    /// The next message, or `None` when nothing arrives in time.
    async fn next(&self, within: Duration) -> Option<(String, SocketAddr)> {
        let mut packet = vec![0; 65_535];
        let read = tokio::time::timeout(within, self.sip.recv_from(&mut packet)).await;
        let (length, from) = read.ok()?.expect("receive SIP");
        Some((
            String::from_utf8_lossy(&packet[..length]).into_owned(),
            from,
        ))
    }

    /// Accept the INVITE with a session time and no refresher.
    async fn accept(&self, invite: &str, to: SocketAddr) {
        let mut response = String::from("SIP/2.0 200 OK\r\n");
        for line in invite.lines().take_while(|line| !line.is_empty()) {
            match line.split(':').next().unwrap_or_default() {
                "Via" | "From" | "Call-ID" | "CSeq" => response += &format!("{line}\r\n"),
                "To" => response += &format!("{line};tag=peer\r\n"),
                _ => {}
            }
        }
        let body = format!(
            "v=0\r\no=bob 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
             m=audio {} RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n",
            self.media.local_addr().expect("RTP address").port()
        );
        response += &format!(
            "Contact: <sip:bob@{}>\r\nSession-Expires: 4\r\nContent-Type: application/sdp\r\n\
             Content-Length: {}\r\n\r\n{body}",
            self.sip.local_addr().expect("SIP address"),
            body.len()
        );
        self.sip
            .send_to(response.as_bytes(), to)
            .await
            .expect("send SIP");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_caller_without_timers_never_takes_itself_for_the_refresher() {
    let peer = Peer::bind().await;
    let mut config = Config::local("alice", 35_475);
    config.session_timer_allow_short_intervals_for_testing = true;
    let mut caller = StreamPeer::with_config(config).await.expect("start caller");
    let uri = format!("sip:bob@{}", peer.sip.local_addr().expect("SIP address"));
    let call = caller.invite(uri).send().await.expect("call");
    loop {
        let (message, from) = peer.next(Duration::from_secs(5)).await.expect("the call");
        if message.starts_with("INVITE ") {
            peer.accept(&message, from).await;
        } else if message.starts_with("ACK ") {
            break;
        }
    }
    caller.wait_for_answered(&call).await.expect("answered");

    while let Some((message, _)) = peer.next(Duration::from_secs(5)).await {
        let method = message.split(' ').next().unwrap_or_default();
        assert!(
            !["UPDATE", "INVITE", "BYE"].contains(&method),
            "nothing was agreed, yet the caller sent {method}"
        );
    }
}
