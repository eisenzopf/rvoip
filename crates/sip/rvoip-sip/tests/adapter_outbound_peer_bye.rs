//! A peer BYE on an answered outbound SIP call reaches the Orchestrator as
//! `Event::ConnectionEnded` with a normal end, whether or not the call went
//! through early media (`183 Session Progress` with SDP) before its `200 OK`,
//! and while the call is bridged to another connection.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use rvoip_core::adapter::{EndReason, OriginateRequest};
use rvoip_core::{
    CapabilityDescriptor, Config as CoreConfig, ConnectionId, ConversationPolicy, Direction, Event,
    Orchestrator, ParticipantId, SessionMedium, TenantId, Transport,
};
use rvoip_sip::api::unified::{Config as SipConfig, UnifiedCoordinator};
use rvoip_sip::SipAdapter;
use rvoip_sip_core::parser::parse_message;
use rvoip_sip_core::prelude::*;
use rvoip_sip_core::types::headers::HeaderAccess;
use rvoip_sip_dialog::transaction::utils::response_builders::create_response;
use tokio::net::UdpSocket;
use tokio::sync::{broadcast, mpsc};

const UAS_TAG: &str = "peer-bye-uas";

/// A response to `request` that carries the UAS tag, a Contact and a PCMU
/// answer on plain RTP/AVP.
fn answer(request: &Request, status: StatusCode, uas: SocketAddr, media_port: u16) -> Response {
    let mut response = create_response(request, status);
    if let Some(TypedHeader::To(to)) = response
        .headers
        .iter_mut()
        .find(|header| matches!(header, TypedHeader::To(_)))
    {
        to.set_tag(UAS_TAG);
    }
    response.headers.push(TypedHeader::Contact(
        Contact::from_str(&format!("<sip:uas@{uas}>")).expect("Contact"),
    ));
    response.headers.push(TypedHeader::ContentType(
        rvoip_sip_core::types::ContentType::sdp(),
    ));
    response.body = bytes::Bytes::from(format!(
        "v=0\r\no=uas 1 1 IN IP4 127.0.0.1\r\ns=peer-bye\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio {media_port} RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n"
    ));
    response
        .headers
        .retain(|header| !matches!(header, TypedHeader::ContentLength(_)));
    response.headers.push(TypedHeader::ContentLength(
        rvoip_sip_core::types::ContentLength::new(response.body.len() as u32),
    ));
    response
}

/// The BYE the UAS sends to end the dialog `invite` created.
fn peer_bye(invite: &Request, uas: SocketAddr, uac: SocketAddr, branch: u32) -> Vec<u8> {
    let from = invite
        .raw_header_value(&HeaderName::From)
        .expect("INVITE From");
    let to = invite.raw_header_value(&HeaderName::To).expect("INVITE To");
    let call_id = invite
        .raw_header_value(&HeaderName::CallId)
        .expect("INVITE Call-ID");
    format!(
        "BYE sip:uac@{uac} SIP/2.0\r\n\
         Via: SIP/2.0/UDP {uas};branch=z9hG4bK-peer-bye-{branch};rport\r\n\
         From: {to};tag={UAS_TAG}\r\n\
         To: {from}\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: 1 BYE\r\n\
         Max-Forwards: 70\r\n\
         Content-Length: 0\r\n\r\n"
    )
    .into_bytes()
}

/// A UAS that answers every INVITE with `100 Trying` and `200 OK` (PCMU).
/// A callee whose user part starts with `early` first gets
/// `183 Session Progress` with the same SDP. Sending a user part on the
/// returned channel makes the UAS hang that call up with a BYE.
async fn answering_uas() -> (
    SocketAddr,
    mpsc::UnboundedSender<String>,
    UdpSocket,
    tokio::task::JoinHandle<()>,
) {
    let socket = UdpSocket::bind("127.0.0.1:0").await.expect("UAS bind");
    let addr = socket.local_addr().expect("UAS address");
    // A separate RTP sink keeps media out of the SIP parser.
    let media = UdpSocket::bind("127.0.0.1:0").await.expect("media bind");
    let media_port = media.local_addr().expect("media address").port();
    let (hang_up_tx, mut hang_up_rx) = mpsc::unbounded_channel::<String>();
    let task = tokio::spawn(async move {
        let mut packet = vec![0u8; 16_384];
        let mut dialogs: HashMap<String, (Vec<u8>, SocketAddr)> = HashMap::new();
        let mut branch = 0u32;
        loop {
            tokio::select! {
                user = hang_up_rx.recv() => {
                    let Some(user) = user else { return };
                    let (bye, uac) = dialogs.get(&user).expect("hang up an answered call");
                    let _ = socket.send_to(bye, uac).await;
                }
                received = socket.recv_from(&mut packet) => {
                    let Ok((bytes, peer)) = received else { return };
                    let Ok(Message::Request(request)) = parse_message(&packet[..bytes]) else {
                        continue;
                    };
                    match request.method() {
                        Method::Invite => {
                            let user = request
                                .to()
                                .and_then(|to| to.uri().username().map(str::to_owned))
                                .unwrap_or_default();
                            let trying = create_response(&request, StatusCode::Trying);
                            let _ = socket
                                .send_to(&Message::Response(trying).to_bytes(), peer)
                                .await;
                            if user.starts_with("early") {
                                let progress =
                                    answer(&request, StatusCode::SessionProgress, addr, media_port);
                                let _ = socket
                                    .send_to(&Message::Response(progress).to_bytes(), peer)
                                    .await;
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                            let ok = answer(&request, StatusCode::Ok, addr, media_port);
                            let _ = socket
                                .send_to(&Message::Response(ok).to_bytes(), peer)
                                .await;
                            branch += 1;
                            dialogs.insert(user, (peer_bye(&request, addr, peer, branch), peer));
                        }
                        Method::Bye | Method::Cancel => {
                            let response = create_response(&request, StatusCode::Ok);
                            let _ = socket
                                .send_to(&Message::Response(response).to_bytes(), peer)
                                .await;
                        }
                        _ => {}
                    }
                }
            }
        }
    });
    (addr, hang_up_tx, media, task)
}

struct Fixture {
    orchestrator: Arc<Orchestrator>,
    events: broadcast::Receiver<Event>,
    /// Events already received, so waiting for one connection's event never
    /// loses another connection's.
    seen: Vec<Event>,
    uas: SocketAddr,
    hang_up: mpsc::UnboundedSender<String>,
    _media: UdpSocket,
    uas_task: tokio::task::JoinHandle<()>,
}

impl Fixture {
    async fn new() -> Self {
        let (uas, hang_up, media, uas_task) = answering_uas().await;
        let coordinator = UnifiedCoordinator::new(SipConfig::local("peer-bye-uac", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let orchestrator = Orchestrator::new(CoreConfig::default());
        let events = orchestrator.subscribe_events();
        orchestrator
            .register(adapter)
            .expect("register SIP adapter");
        Self {
            orchestrator,
            events,
            seen: Vec::new(),
            uas,
            hang_up,
            _media: media,
            uas_task,
        }
    }

    async fn call(&self, user: &str) -> ConnectionId {
        let conversation = self
            .orchestrator
            .open_conversation(
                TenantId::new(),
                ConversationPolicy::default(),
                Default::default(),
            )
            .await
            .expect("conversation");
        let session = self
            .orchestrator
            .start_session(conversation, SessionMedium::Voice, vec![])
            .await
            .expect("session");
        tokio::time::timeout(
            Duration::from_secs(10),
            self.orchestrator.originate_connection(
                OriginateRequest::new(
                    session,
                    ParticipantId::new(),
                    format!("sip:{user}@{}", self.uas),
                    Direction::Outbound,
                    CapabilityDescriptor::default(),
                )
                .with_transport(Transport::Sip),
            ),
        )
        .await
        .expect("originate deadline")
        .expect("originate")
        .connection
        .id
        .clone()
    }

    async fn wait_for(&mut self, what: &str, matches: impl Fn(&Event) -> bool) -> Event {
        if let Some(event) = self.seen.iter().find(|event| matches(event)) {
            return event.clone();
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match self.events.recv().await {
                    Ok(event) => {
                        self.seen.push(event.clone());
                        if matches(&event) {
                            return event;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => {
                        panic!("orchestrator event stream closed")
                    }
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no {what} event; saw {:?}", self.seen))
    }

    async fn wait_connected(&mut self, connection: &ConnectionId) {
        self.wait_for("ConnectionConnected", |event| {
            matches!(
                event,
                Event::ConnectionConnected { connection_id, .. } if connection_id == connection
            )
        })
        .await;
    }

    async fn wait_terminal(&mut self, connection: &ConnectionId) -> Event {
        self.wait_for("terminal", |event| match event {
            Event::ConnectionEnded { connection_id, .. }
            | Event::ConnectionFailed { connection_id, .. } => connection_id == connection,
            _ => false,
        })
        .await
    }

    /// Hang up `user`'s call from the UAS and require that the Orchestrator
    /// publishes `ConnectionEnded { reason: Normal }` for `connection`.
    async fn assert_peer_bye_ends(&mut self, user: &str, connection: &ConnectionId) {
        self.hang_up.send(user.to_string()).expect("UAS running");
        match self.wait_terminal(connection).await {
            Event::ConnectionEnded {
                reason: EndReason::Normal,
                ..
            } => {}
            other => panic!("a peer BYE must end the outbound connection normally, got {other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn peer_bye_after_early_media_publishes_connection_ended() {
    let mut fixture = Fixture::new().await;
    let call = fixture.call("early").await;
    fixture.wait_connected(&call).await;
    fixture.assert_peer_bye_ends("early", &call).await;
    fixture.uas_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn peer_bye_without_early_media_publishes_connection_ended() {
    let mut fixture = Fixture::new().await;
    let call = fixture.call("plain").await;
    fixture.wait_connected(&call).await;
    fixture.assert_peer_bye_ends("plain", &call).await;
    fixture.uas_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn peer_bye_on_a_bridged_early_media_call_publishes_connection_ended() {
    let mut fixture = Fixture::new().await;
    let call = fixture.call("early-bridged").await;
    fixture.wait_connected(&call).await;
    let peer = fixture.call("peer").await;
    fixture.wait_connected(&peer).await;
    fixture
        .orchestrator
        .bridge_connections(call.clone(), peer.clone())
        .await
        .expect("bridge the two calls");
    fixture.assert_peer_bye_ends("early-bridged", &call).await;
    let _ = fixture
        .orchestrator
        .end_connection(peer, EndReason::Normal)
        .await;
    fixture.uas_task.abort();
}
