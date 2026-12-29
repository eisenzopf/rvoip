//! RFC 3261 section 12.2: where the requests of a running call go, seen from
//! the side that was called.

use std::net::SocketAddr;
use std::time::Duration;

use rvoip_media_core::types::AudioFrame;
use rvoip_sip::{Config, DialogPeerPolicy, SessionHandle, StreamPeer};
use tokio::net::UdpSocket;

/// A phone on a plain UDP socket that calls the peer under test.
struct Caller {
    sip: UdpSocket,
    server: SocketAddr,
    to: String,
    sequence: u32,
    /// Where its SDP asks for audio.
    audio: &'static str,
    /// An SDP for the next ACK, as the answer to an INVITE that had none.
    answer: Option<Vec<u8>>,
    /// The last final answer.
    last: String,
}

impl Caller {
    async fn new(server: SocketAddr) -> Self {
        Self {
            sip: UdpSocket::bind("127.0.0.1:0").await.unwrap(),
            server,
            to: "<sip:alice@127.0.0.1>".into(),
            sequence: 0,
            audio: "127.0.0.1",
            answer: None,
            last: String::new(),
        }
    }

    fn address(&self) -> SocketAddr {
        self.sip.local_addr().unwrap()
    }

    async fn send(&mut self, method: &str, contact: SocketAddr) {
        if method != "ACK" {
            self.sequence += 1;
        }
        let (own, server, sequence) = (self.address(), self.server, self.sequence);
        let body = match (method, self.answer.take()) {
            ("ACK", Some(answer)) => answer,
            ("INVITE", None) => sdp(sequence, self.audio, own.port()).into_bytes(),
            // An INVITE that leaves the offer to the other side.
            ("INVITE", Some(_)) => Vec::new(),
            _ => Vec::new(),
        };
        let kind = if body.is_empty() {
            ""
        } else {
            "Content-Type: application/sdp\r\n"
        };
        let request = format!(
            "{method} sip:alice@{server} SIP/2.0\r\n\
             Via: SIP/2.0/UDP {own};branch=z9hG4bK{method}{sequence}\r\nMax-Forwards: 70\r\n\
             From: <sip:bob@127.0.0.1>;tag=caller\r\nTo: {}\r\nCall-ID: target-{own}\r\n\
             CSeq: {sequence} {method}\r\nContact: <sip:bob@{contact}>\r\n{kind}\
             Content-Length: {}\r\n\r\n",
            self.to,
            body.len()
        );
        let request = [request.as_bytes(), &body].concat();
        self.sip.send_to(&request, server).await.unwrap();
    }

    /// The status of the final answer to the last request.
    async fn status(&mut self) -> u16 {
        loop {
            let answer = receive(&self.sip).await;
            let status: u16 = answer.split(' ').nth(1).unwrap().parse().unwrap();
            let current = format!("CSeq: {} ", self.sequence);
            if status >= 200 && answer.contains(&current) {
                let to = answer.lines().find(|line| line.starts_with("To: "));
                self.to = to.unwrap()["To: ".len()..].to_owned();
                self.last = answer;
                return status;
            }
        }
    }

    /// Call the peer, which accepts.
    async fn call(&mut self, peer: &mut StreamPeer) -> SessionHandle {
        let contact = self.address();
        self.send("INVITE", contact).await;
        let incoming = tokio::time::timeout(Duration::from_secs(5), peer.wait_for_incoming())
            .await
            .expect("the call must arrive")
            .unwrap();
        let (call, status) = tokio::join!(incoming.accept(), self.status());
        assert_eq!(status, 200);
        self.send("ACK", contact).await;
        // The peer takes the ACK before it takes a further request.
        tokio::time::sleep(Duration::from_millis(300)).await;
        call.unwrap()
    }
}

fn sdp(version: u32, address: &str, port: u16) -> String {
    format!(
        "v=0\r\no=bob 1 {version} IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 {address}\r\n\
         t=0 0\r\nm=audio {port} RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n"
    )
}

async fn receive(socket: &UdpSocket) -> String {
    let mut packet = vec![0; 65_535];
    let read = tokio::time::timeout(Duration::from_secs(5), socket.recv_from(&mut packet));
    let (length, _) = read.await.expect("a SIP message must arrive").unwrap();
    String::from_utf8_lossy(&packet[..length]).into_owned()
}

/// Hang up and return where the BYE arrived.
async fn hang_up_reaches(call: SessionHandle, expected: &UdpSocket) {
    let address = expected.local_addr().unwrap();
    let hang_up = tokio::spawn(async move { call.hangup().await });
    let bye = receive(expected).await;
    assert!(
        bye.starts_with(&format!("BYE sip:bob@{address} ")),
        "{address} got {bye}"
    );
    hang_up.abort();
}

async fn peer(config: Config) -> (StreamPeer, SocketAddr) {
    let port = config.sip_port;
    let peer = StreamPeer::with_config(config).await.expect("start peer");
    (peer, SocketAddr::from(([127, 0, 0, 1], port)))
}

/// Only the address that the call comes from counts. It is listed because
/// it is an internal one.
fn guarded(port: u16) -> Config {
    let mut config = Config::local("alice", port);
    let caller = "127.0.0.1".parse().unwrap();
    config.dialog_peers = Some(DialogPeerPolicy::new(vec![caller]));
    config
}

/// A refused change moves nothing, and the call goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_to_a_foreign_contact_is_refused_and_the_call_goes_on() {
    for (port, method) in [(35_485, "UPDATE"), (35_487, "INVITE")] {
        let (mut alice, server) = peer(guarded(port)).await;
        let mut caller = Caller::new(server).await;
        let call = caller.call(&mut alice).await;

        let foreign = UdpSocket::bind("127.0.0.2:0").await.unwrap();
        caller.send(method, foreign.local_addr().unwrap()).await;
        assert_eq!(caller.status().await, 403, "{method}");
        if method == "INVITE" {
            let contact = caller.address();
            caller.send("ACK", contact).await;
        }
        hang_up_reaches(call, &caller.sip).await;
        let mut packet = [0; 64];
        assert!(foreign.try_recv(&mut packet).is_err(), "{method}");
    }
}

/// A call whose own Contact is foreign never rings.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_with_a_foreign_contact_never_rings() {
    let (mut alice, server) = peer(guarded(35_489)).await;
    let mut caller = Caller::new(server).await;
    let foreign = UdpSocket::bind("127.0.0.2:0").await.unwrap();
    caller.send("INVITE", foreign.local_addr().unwrap()).await;
    assert_eq!(caller.status().await, 403);
    let rings = tokio::time::timeout(Duration::from_millis(500), alice.wait_for_incoming());
    assert!(rings.await.is_err());
}

/// The media address is held to the same policy, but a refusal is about the
/// offer alone: the call keeps its old audio.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_offer_with_foreign_audio_is_refused_and_a_listed_network_is_not() {
    for (port, networks, expected) in [
        (35_491, &["127.0.0.1"][..], 488),
        (35_493, &["127.0.0.1", "127.0.0.2"][..], 200),
    ] {
        let mut config = guarded(port);
        let networks = networks.iter().map(|text| text.parse().unwrap());
        config.dialog_peers = Some(DialogPeerPolicy::new(networks.collect()));
        let (mut alice, server) = peer(config).await;
        let mut caller = Caller::new(server).await;
        let call = caller.call(&mut alice).await;
        caller.audio = "127.0.0.2";
        let contact = caller.address();
        caller.send("INVITE", contact).await;
        assert_eq!(caller.status().await, expected);
        caller.send("ACK", contact).await;
        hang_up_reaches(call, &caller.sip).await;
    }
}

/// An INVITE without an SDP gets our offer, and its ACK brings the answer
/// (RFC 3264 section 5). The audio address in an ACK is held to the policy
/// like any other, also when a wrong byte stands in the SDP.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audio_follows_the_sdp_of_an_ack_only_to_an_allowed_machine() {
    for (port, machine, hidden, used) in [
        (35_497, "127.0.0.1", false, true),
        (35_499, "127.0.0.2", false, false),
        (35_501, "127.0.0.2", true, false),
    ] {
        let (mut alice, server) = peer(guarded(port)).await;
        let mut caller = Caller::new(server).await;
        let audio = UdpSocket::bind((machine, 0)).await.unwrap();
        let mut answer = sdp(1, machine, audio.local_addr().unwrap().port()).into_bytes();
        if hidden {
            let name = answer.windows(3).position(|part| part == b"s=-").unwrap();
            answer[name + 2] = 0xff;
        }

        let contact = caller.address();
        caller.answer = Some(Vec::new());
        caller.send("INVITE", contact).await;
        let incoming = tokio::time::timeout(Duration::from_secs(5), alice.wait_for_incoming())
            .await
            .expect("the call must arrive")
            .unwrap();
        let (call, status) = tokio::join!(incoming.accept(), caller.status());
        assert_eq!(status, 200);
        assert!(caller.last.contains("m=audio "), "{}", caller.last);
        caller.answer = Some(answer);
        caller.send("ACK", contact).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let call = call.unwrap();

        let (speak, _listen) = call.audio().await.unwrap().split();
        for frame in 0..25u32 {
            let samples = vec![1000; 160];
            let _ = speak
                .send(AudioFrame::new(samples, 8000, 1, frame * 160))
                .await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let mut packet = [0; 2048];
        let heard = tokio::time::timeout(Duration::from_millis(500), audio.recv(&mut packet));
        assert_eq!(heard.await.is_ok(), used, "{machine} hidden={hidden}");
        hang_up_reaches(call, &caller.sip).await;
    }
}
