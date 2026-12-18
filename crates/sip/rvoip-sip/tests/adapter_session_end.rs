//! `Orchestrator::end_session` on the real SIP wire: the BYE or CANCEL the far
//! end sees for an answered, held, ringing, transferring or silent call.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use rvoip_core::adapter::{EndReason, OriginateRequest, TransferTarget};
use rvoip_core::events::Event;
use rvoip_core::ids::{ConnectionId, SessionId};
use rvoip_core::session::{ConnectionShutdownOutcome, SessionShutdownReport, SessionState};
use rvoip_core::{
    CapabilityDescriptor, Config as CoreConfig, ConversationPolicy, Direction, Orchestrator,
    ParticipantId, SessionMedium, TenantId, Transport,
};
use rvoip_sip::api::unified::{Config as SipConfig, UnifiedCoordinator};
use rvoip_sip::SipAdapter;
use rvoip_sip_core::parser::parse_message;
use rvoip_sip_core::prelude::*;
use rvoip_sip_dialog::transaction::utils::response_builders::create_response;
use tokio::net::UdpSocket;
use tokio::sync::{broadcast, mpsc};

const UAS_TAG: &str = "session-end-uas";
const DEADLINE: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, PartialEq)]
enum Callee {
    Answers,
    Rings,
    /// Answers the call but never the BYE.
    IgnoresBye,
}

struct Uas {
    addr: std::net::SocketAddr,
    /// Every request but ACK, retransmissions included.
    requests: mpsc::UnboundedReceiver<Method>,
    task: tokio::task::JoinHandle<()>,
    _media: UdpSocket,
}

impl Drop for Uas {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Uas {
    async fn wait_for(&mut self, method: Method) {
        tokio::time::timeout(DEADLINE, async {
            while self.requests.recv().await.expect("UAS runs") != method {}
        })
        .await
        .unwrap_or_else(|_| panic!("no {method} arrived"));
    }
}

fn answer(request: &Request, addr: std::net::SocketAddr, media_port: u16) -> Response {
    let mut response = create_response(request, StatusCode::Ok);
    tag(&mut response);
    response.headers.push(TypedHeader::Contact(
        Contact::from_str(&format!("<sip:callee@{addr}>")).expect("Contact"),
    ));
    response.headers.push(TypedHeader::ContentType(
        rvoip_sip_core::types::ContentType::sdp(),
    ));
    let held = String::from_utf8_lossy(&request.body).contains("a=sendonly");
    let direction = if held { "recvonly" } else { "sendrecv" };
    let version = request.cseq().map(|cseq| cseq.sequence()).unwrap_or(1);
    response.body = Bytes::from(format!(
        "v=0\r\no=callee 1 {version} IN IP4 127.0.0.1\r\ns=end\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio {media_port} RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na={direction}\r\n"
    ));
    response
        .headers
        .retain(|header| !matches!(header, TypedHeader::ContentLength(_)));
    response.headers.push(TypedHeader::ContentLength(
        rvoip_sip_core::types::ContentLength::new(response.body.len() as u32),
    ));
    response
}

fn tag(response: &mut Response) {
    if let Some(TypedHeader::To(to)) = response
        .headers
        .iter_mut()
        .find(|header| matches!(header, TypedHeader::To(_)))
    {
        to.set_tag(UAS_TAG);
    }
}

async fn boot(callee: Callee) -> Uas {
    let socket = UdpSocket::bind("127.0.0.1:0").await.expect("UAS bind");
    let addr = socket.local_addr().expect("UAS address");
    let media = UdpSocket::bind("127.0.0.1:0").await.expect("media bind");
    let media_port = media.local_addr().expect("media address").port();
    let (seen, requests) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        let mut packet = vec![0u8; 65_536];
        let mut ringing = None;
        loop {
            let (bytes, peer) = socket.recv_from(&mut packet).await.expect("UAS receive");
            let Ok(Message::Request(request)) = parse_message(&packet[..bytes]) else {
                continue;
            };
            let method = request.method();
            let mut responses = Vec::new();
            match method {
                Method::Ack => continue,
                Method::Invite if callee == Callee::Rings => {
                    let mut response = create_response(&request, StatusCode::Ringing);
                    tag(&mut response);
                    responses.push(response);
                    ringing = Some(request.clone());
                }
                Method::Invite => responses.push(answer(&request, addr, media_port)),
                Method::Refer => responses.push(create_response(&request, StatusCode::Accepted)),
                Method::Cancel => {
                    responses.push(create_response(&request, StatusCode::Ok));
                    if let Some(invite) = ringing.as_ref() {
                        let mut response = create_response(invite, StatusCode::RequestTerminated);
                        tag(&mut response);
                        responses.push(response);
                    }
                }
                Method::Bye if callee == Callee::IgnoresBye => {}
                _ => responses.push(create_response(&request, StatusCode::Ok)),
            }
            for response in responses {
                socket
                    .send_to(&Message::Response(response).to_bytes(), peer)
                    .await
                    .expect("send response");
            }
            let _ = seen.send(method);
        }
    });
    Uas {
        addr,
        requests,
        task,
        _media: media,
    }
}

struct Lab {
    core: Arc<Orchestrator>,
    adapter: Arc<SipAdapter>,
    session: SessionId,
    events: broadcast::Receiver<Event>,
}

impl Lab {
    async fn new() -> Self {
        let coordinator = UnifiedCoordinator::new(SipConfig::local("session-end", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(coordinator).await.expect("adapter");
        let core = Orchestrator::new(CoreConfig::default());
        core.register(adapter.clone()).expect("register");
        let conversation = core
            .open_conversation(
                TenantId::new(),
                ConversationPolicy::default(),
                HashMap::new(),
            )
            .await
            .expect("conversation");
        let session = core
            .start_session(conversation, SessionMedium::Voice, vec![])
            .await
            .expect("session");
        let events = core.subscribe_events();
        Self {
            core,
            adapter,
            session,
            events,
        }
    }

    fn dial(&self, uas: &Uas) -> tokio::task::JoinHandle<Option<ConnectionId>> {
        let core = Arc::clone(&self.core);
        let request = OriginateRequest::new(
            self.session.clone(),
            ParticipantId::new(),
            format!("sip:callee@{}", uas.addr),
            Direction::Outbound,
            CapabilityDescriptor::default(),
        )
        .with_transport(Transport::Sip);
        tokio::spawn(async move {
            core.originate_connection(request)
                .await
                .ok()
                .map(|handle| handle.connection.id.clone())
        })
    }

    async fn answered(&mut self, uas: &Uas) -> ConnectionId {
        let id = self.dial(uas).await.unwrap().expect("dial");
        tokio::time::timeout(DEADLINE, async {
            loop {
                if let Event::ConnectionConnected { connection_id, .. } =
                    self.events.recv().await.expect("events")
                {
                    if connection_id == id {
                        return;
                    }
                }
            }
        })
        .await
        .expect("the call is answered");
        id
    }

    async fn end(&self) -> SessionShutdownReport {
        self.core
            .end_session(self.session.clone(), EndReason::Normal)
            .await
            .expect("end session")
    }

    /// Exactly one end per call and one for the Session, and nothing left.
    async fn assert_ended_once(&mut self, calls: usize) {
        let (mut ended, mut sessions) = (0, 0);
        tokio::time::timeout(DEADLINE, async {
            while ended < calls || sessions < 1 {
                match self.events.recv().await.expect("events") {
                    Event::ConnectionEnded { .. } | Event::ConnectionFailed { .. } => ended += 1,
                    Event::SessionEnded { .. } => sessions += 1,
                    _ => {}
                }
            }
        })
        .await
        .expect("every end is reported");
        tokio::time::sleep(Duration::from_millis(200)).await;
        while let Ok(event) = self.events.try_recv() {
            assert!(
                !matches!(
                    event,
                    Event::ConnectionEnded { .. }
                        | Event::ConnectionFailed { .. }
                        | Event::SessionEnded { .. }
                ),
                "reported twice: {event:?}"
            );
        }
        let session = self.core.session(&self.session).expect("kept");
        assert_eq!(session.read().unwrap().state, SessionState::Ended);
    }

    async fn close(self) {
        self.adapter.drain().await.expect("drain");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn answered_and_held_calls_get_a_bye() {
    let (mut talking, mut held) = (boot(Callee::Answers).await, boot(Callee::Answers).await);
    let mut lab = Lab::new().await;
    lab.answered(&talking).await;
    let on_hold = lab.answered(&held).await;
    lab.core.hold(on_hold).await.expect("hold");

    let report = lab.end().await;
    assert!(
        report.finalized && report.all_connections_ended(),
        "{report:?}"
    );
    assert_eq!(report.connections.len(), 2);
    talking.wait_for(Method::Bye).await;
    held.wait_for(Method::Bye).await;
    lab.assert_ended_once(2).await;
    lab.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_ringing_call_is_cancelled() {
    let mut uas = boot(Callee::Rings).await;
    let lab = Lab::new().await;
    let dialling = lab.dial(&uas);
    uas.wait_for(Method::Invite).await;
    // Let the 180 arrive; a CANCEL has to wait for it.
    tokio::time::sleep(Duration::from_millis(200)).await;

    let report = lab.end().await;
    assert_eq!(report.connections.len(), 1);
    assert!(report.all_connections_ended(), "{report:?}");
    uas.wait_for(Method::Cancel).await;
    let _ = dialling.await;
    while let Ok(method) = uas.requests.try_recv() {
        assert_ne!(method, Method::Bye, "never answered, so nothing to BYE");
    }
    let session = lab.core.session(&lab.session).expect("kept");
    assert_eq!(session.read().unwrap().state, SessionState::Ended);
    lab.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_transfer_in_progress_does_not_hold_up_the_bye() {
    let mut uas = boot(Callee::Answers).await;
    let mut lab = Lab::new().await;
    let call = lab.answered(&uas).await;
    lab.core
        .transfer_connection(
            call,
            TransferTarget::Uri("sip:elsewhere@example.invalid".into()),
        )
        .await
        .expect("transfer");
    uas.wait_for(Method::Refer).await;
    // The callee never reports how the transfer went.
    let started = Instant::now();
    let report = lab.end().await;
    assert!(report.all_connections_ended(), "{report:?}");
    assert!(started.elapsed() < Duration::from_secs(2));
    uas.wait_for(Method::Bye).await;
    lab.assert_ended_once(1).await;
    lab.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_callee_that_ignores_the_bye_does_not_hold_up_the_session() {
    let mut silent = boot(Callee::IgnoresBye).await;
    let mut polite = boot(Callee::Answers).await;
    let mut lab = Lab::new().await;
    let stuck = lab.answered(&silent).await;
    lab.answered(&polite).await;

    let started = Instant::now();
    let report = lab.end().await;
    assert!(
        started.elapsed() < Duration::from_secs(7),
        "{:?}",
        started.elapsed()
    );
    assert!(report.finalized);
    let unanswered: Vec<_> = report
        .connections
        .iter()
        .filter(|(_, outcome)| *outcome != ConnectionShutdownOutcome::Ended)
        .map(|(id, _)| id.clone())
        .collect();
    assert_eq!(unanswered, vec![stuck], "{report:?}");
    silent.wait_for(Method::Bye).await;
    polite.wait_for(Method::Bye).await;
    lab.assert_ended_once(2).await;
    lab.close().await;
}

/// How applications ended calls before: one by one, then the Session.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ending_calls_one_by_one_first_still_works() {
    let mut uas = [boot(Callee::Answers).await, boot(Callee::Answers).await];
    let mut lab = Lab::new().await;
    let mut calls = Vec::new();
    for callee in &uas {
        calls.push(lab.answered(callee).await);
    }
    for call in calls {
        lab.core
            .end_connection(call, EndReason::Normal)
            .await
            .expect("end connection");
    }
    let started = Instant::now();
    let report = lab.end().await;
    assert!(report.all_connections_ended(), "{report:?}");
    assert!(started.elapsed() < Duration::from_millis(500));
    lab.assert_ended_once(2).await;
    for callee in &mut uas {
        callee.wait_for(Method::Bye).await;
        while let Ok(method) = callee.requests.try_recv() {
            assert_ne!(method, Method::Bye, "one BYE per call");
        }
    }
    lab.close().await;
}
