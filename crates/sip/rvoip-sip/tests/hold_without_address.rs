//! RFC 3264 section 8.4: older equipment holds a call with the connection
//! address 0.0.0.0 instead of a media direction. Such an offer asks for
//! silence, so the answer is `recvonly`, and the next offer that names an
//! address again ends the hold. An ICE peer means something else by it: its
//! address is not known yet (RFC 8839 section 4.2.5), and the call has audio
//! both ways.

use std::net::SocketAddr;
use std::time::Duration;

use rvoip_sip::{Config, SipIcePolicy, StreamPeer};
use rvoip_sip_core::builder::SimpleRequestBuilder;
use rvoip_sip_core::parser::parse_message;
use rvoip_sip_core::prelude::*;
use tokio::net::UdpSocket;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(10);

#[path = "support/free_port.rs"]
mod free_port;

/// A caller on a raw socket, so that its SDP can say anything.
struct Caller {
    socket: UdpSocket,
    media: UdpSocket,
    server: SocketAddr,
    to_tag: Option<String>,
}

impl Caller {
    async fn send(&self, method: Method, cseq: u32, body: Option<String>) {
        let me = self.socket.local_addr().unwrap().to_string();
        let target = format!("sip:bob@{}", self.server);
        let from = format!("sip:alice@{me}");
        let branch = format!("z9hG4bK-hold-{method}-{cseq}");
        let mut request = SimpleRequestBuilder::new(method, &target)
            .unwrap()
            .from("Alice", &from, Some("alice-tag"))
            .to("Bob", &target, self.to_tag.as_deref())
            .call_id(&format!("hold-{me}"))
            .cseq(cseq)
            .via(&me, "UDP", Some(&branch))
            .max_forwards(70)
            .contact(&from, None);
        if let Some(body) = body {
            request = request
                .content_type("application/sdp")
                .body(body.into_bytes());
        }
        let wire = Message::Request(request.build()).to_bytes();
        self.socket.send_to(&wire, self.server).await.unwrap();
    }

    async fn offer(&self, cseq: u32, address: &str) {
        let port = self.media.local_addr().unwrap().port();
        self.offer_with(cseq, address, port, "").await;
    }

    async fn offer_with(&self, cseq: u32, address: &str, port: u16, attributes: &str) {
        let sdp = format!(
            "v=0\r\no=- 1 {cseq} IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 {address}\r\nt=0 0\r\n\
             m=audio {port} RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n{attributes}"
        );
        self.send(Method::Invite, cseq, Some(sdp)).await;
    }

    /// The SDP of the 200 to our latest INVITE, which is acknowledged.
    async fn answer(&mut self, cseq: u32) -> String {
        let mut packet = vec![0; 16_384];
        let response = timeout(WAIT, async {
            loop {
                let (length, _) = self.socket.recv_from(&mut packet).await.unwrap();
                match parse_message(&packet[..length]) {
                    Ok(Message::Response(response))
                        if response.status_code() >= 200
                            && response.cseq().is_some_and(|seen| seen.sequence() == cseq) =>
                    {
                        return response
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("a final answer");
        assert_eq!(response.status_code(), 200);
        self.to_tag = response.to().and_then(|to| to.tag().map(str::to_owned));
        self.send(Method::Ack, cseq, None).await;
        String::from_utf8_lossy(&response.body).into_owned()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_offer_without_an_address_holds_the_call_until_the_next_one() {
    let (mut bob, port) = free_port::on_free_udp_port("bob", |port| {
        let mut config = Config::local("bob", port);
        config.media_port_start = 48_000;
        config.media_port_end = 48_100;
        StreamPeer::with_config(config)
    })
    .await;
    let mut caller = Caller {
        socket: UdpSocket::bind("127.0.0.1:0").await.unwrap(),
        media: UdpSocket::bind("127.0.0.1:0").await.unwrap(),
        server: format!("127.0.0.1:{port}").parse().unwrap(),
        to_tag: None,
    };

    caller.offer(1, "127.0.0.1").await;
    let incoming = timeout(WAIT, bob.wait_for_incoming())
        .await
        .expect("a call in time")
        .expect("a call");
    let call = incoming.accept().await.expect("accept");
    caller.answer(1).await;

    for (cseq, address, direction) in [(2, "0.0.0.0", "a=recvonly"), (3, "127.0.0.1", "a=sendrecv")]
    {
        // The ACK has to settle the previous offer first.
        tokio::time::sleep(Duration::from_millis(300)).await;
        caller.offer(cseq, address).await;
        let answer = caller.answer(cseq).await;
        assert!(answer.contains(direction), "{address}: {answer}");
    }
    assert!(call.is_active().await, "the call goes on");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ice_offer_without_an_address_yet_is_not_a_hold() {
    let (mut bob, port) = free_port::on_free_udp_port("bob", |port| {
        let mut config = Config::local("bob", port);
        config.media_port_start = 48_200;
        config.media_port_end = 48_300;
        config.ice = SipIcePolicy::Full;
        StreamPeer::with_config(config)
    })
    .await;
    let mut caller = Caller {
        socket: UdpSocket::bind("127.0.0.1:0").await.unwrap(),
        media: UdpSocket::bind("127.0.0.1:0").await.unwrap(),
        server: format!("127.0.0.1:{port}").parse().unwrap(),
        to_tag: None,
    };

    let media = caller.media.local_addr().unwrap().port();
    let attributes = format!(
        "a=ice-ufrag:8hhY\r\na=ice-pwd:asd88fgpdd777uzjYhagZg1x\r\n\
         a=candidate:1 1 UDP 2130706431 127.0.0.1 {media} typ host\r\n"
    );
    caller.offer_with(1, "0.0.0.0", 9, &attributes).await;
    let incoming = timeout(WAIT, bob.wait_for_incoming())
        .await
        .expect("a call in time")
        .expect("a call");
    let _call = incoming.accept().await.expect("accept");
    let answer = caller.answer(1).await;
    assert!(answer.contains("a=sendrecv"), "{answer}");
    assert!(answer.contains("a=ice-ufrag:"), "ICE goes on: {answer}");
}
