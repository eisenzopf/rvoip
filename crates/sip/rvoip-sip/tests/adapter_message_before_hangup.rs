//! What a SIP peer sends just before its BYE is delivered before the call ends.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use rvoip_core::adapter::{ConnectionAdapter, OriginateRequest, TransferStatus, TransferTarget};
use rvoip_core::capability::CapabilityDescriptor;
use rvoip_core::config::Config as CoreConfig;
use rvoip_core::connection::{Direction, Transport};
use rvoip_core::conversation::ConversationPolicy;
use rvoip_core::error::Result;
use rvoip_core::events::Event;
use rvoip_core::ids::{ConnectionId, ConversationId, MessageId, ParticipantId, TenantId};
use rvoip_core::message::Message as StoredMessage;
use rvoip_core::orchestrator::Orchestrator;
use rvoip_core::session::SessionMedium;
use rvoip_core::{MemoryMessageStore, MessageFilter, MessagePage, MessageStore, PageCursor};
use rvoip_sip::api::unified::{Config as SipConfig, UnifiedCoordinator};
use rvoip_sip::SipAdapter;
use rvoip_sip_core::parser::parse_message;
use rvoip_sip_core::prelude::*;
use rvoip_sip_core::types::header::HeaderName;
use rvoip_sip_core::types::headers::HeaderAccess;
use rvoip_sip_dialog::transaction::utils::response_builders::create_response;
use tokio::net::UdpSocket;
use tokio::sync::{broadcast, mpsc, Semaphore};

/// A message store whose first write waits until the test lets it finish. Core
/// handles one adapter event at a time, so it stays behind for as long.
struct SlowStore {
    inner: MemoryMessageStore,
    first: AtomicBool,
    entered: Semaphore,
    proceed: Semaphore,
}

impl SlowStore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: MemoryMessageStore::new(),
            first: AtomicBool::new(true),
            entered: Semaphore::new(0),
            proceed: Semaphore::new(0),
        })
    }
}

#[async_trait::async_trait]
impl MessageStore for SlowStore {
    async fn put(&self, message: StoredMessage) -> Result<()> {
        if self.first.swap(false, Ordering::SeqCst) {
            self.entered.add_permits(1);
            self.proceed.acquire().await.unwrap().forget();
        }
        self.inner.put(message).await
    }
    async fn get(&self, id: &MessageId) -> Result<Option<StoredMessage>> {
        self.inner.get(id).await
    }
    async fn list(
        &self,
        conversation_id: &ConversationId,
        filter: MessageFilter,
        cursor: Option<PageCursor>,
    ) -> Result<MessagePage> {
        self.inner.list(conversation_id, filter, cursor).await
    }
    async fn mark_read(&self, id: &MessageId, by: &ParticipantId) -> Result<()> {
        self.inner.mark_read(id, by).await
    }
}

async fn within<T>(what: &str, future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), future)
        .await
        .unwrap_or_else(|_| panic!("timed out: {what}"))
}

struct Dialog {
    peer: SocketAddr,
    call_id: String,
    local_from: String,
    remote_to: String,
}

/// A SIP phone that answers everything and can send requests of its own.
struct Phone {
    socket: Arc<UdpSocket>,
    address: SocketAddr,
    dialog: Dialog,
    cseq: u32,
    responses: mpsc::UnboundedReceiver<(Method, u16)>,
    _media: UdpSocket,
    task: tokio::task::JoinHandle<()>,
}

impl Phone {
    /// Send one in-dialog request and wait until it is accepted.
    async fn send(&mut self, method: Method, headers: &str, body: &str) {
        self.cseq += 1;
        let (address, cseq, dialog) = (self.address, self.cseq, &self.dialog);
        let wire = format!(
            "{method} sip:uac@{} SIP/2.0\r\n\
             Via: SIP/2.0/UDP {address};branch=z9hG4bK-hangup-{cseq};rport\r\n\
             From: {}\r\n\
             To: {}\r\n\
             Call-ID: {}\r\n\
             CSeq: {cseq} {method}\r\n\
             Max-Forwards: 70\r\n\
             Contact: <sip:phone@{address}>\r\n\
             {headers}Content-Length: {}\r\n\r\n{body}",
            dialog.peer,
            dialog.remote_to,
            dialog.local_from,
            dialog.call_id,
            body.len(),
        );
        self.socket
            .send_to(wire.as_bytes(), dialog.peer)
            .await
            .expect("send request");
        let status = within("a response to the phone", async {
            loop {
                let (answered, status) = self.responses.recv().await.expect("phone is running");
                if answered == method && status >= 200 {
                    return status;
                }
            }
        })
        .await;
        assert_eq!(status, 200, "{method}");
    }

    async fn say(&mut self, text: &str) {
        self.send(
            Method::Message,
            "Content-Type: text/plain\r\nX-Bridgefu-Data-Label: rvoip-messages\r\n",
            text,
        )
        .await;
    }
}

async fn answering_phone() -> (SocketAddr, tokio::task::JoinHandle<Phone>) {
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("bind"));
    let address = socket.local_addr().expect("address");
    let media = UdpSocket::bind("127.0.0.1:0").await.expect("bind media");
    let media_port = media.local_addr().expect("media address").port();
    let (response_tx, responses) = mpsc::unbounded_channel();
    let (dialog_tx, mut dialogs) = mpsc::unbounded_channel();
    let phone_socket = Arc::clone(&socket);
    let task = tokio::spawn(async move {
        let mut packet = vec![0u8; 65_536];
        loop {
            let (bytes, peer) = socket.recv_from(&mut packet).await.expect("receive");
            let request = match parse_message(&packet[..bytes]).expect("parse") {
                Message::Request(request) => request,
                Message::Response(response) => {
                    if let Some(cseq) = response.cseq() {
                        let _ = response_tx.send((cseq.method.clone(), response.status().as_u16()));
                    }
                    continue;
                }
            };
            let mut response = match request.method() {
                Method::Ack => {
                    let _ = dialog_tx.send(Dialog {
                        peer,
                        call_id: request.call_id().expect("Call-ID").value(),
                        local_from: request.raw_header_value(&HeaderName::From).expect("From"),
                        remote_to: request.raw_header_value(&HeaderName::To).expect("To"),
                    });
                    continue;
                }
                Method::Refer => create_response(&request, StatusCode::Accepted),
                _ => create_response(&request, StatusCode::Ok),
            };
            if request.method() == Method::Invite {
                for header in &mut response.headers {
                    if let TypedHeader::To(to) = header {
                        to.set_tag("phone");
                    }
                }
                response.headers.push(TypedHeader::Contact(
                    Contact::from_str(&format!("<sip:phone@{address}>")).expect("Contact"),
                ));
                response.headers.push(TypedHeader::ContentType(
                    rvoip_sip_core::types::ContentType::sdp(),
                ));
                response.body = Bytes::from(format!(
                    "v=0\r\no=phone 1 1 IN IP4 127.0.0.1\r\ns=phone\r\nc=IN IP4 127.0.0.1\r\n\
                     t=0 0\r\nm=audio {media_port} RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n\
                     a=sendrecv\r\n"
                ));
                response
                    .headers
                    .retain(|header| !matches!(header, TypedHeader::ContentLength(_)));
                response.headers.push(TypedHeader::ContentLength(
                    rvoip_sip_core::types::ContentLength::new(response.body.len() as u32),
                ));
            }
            socket
                .send_to(&Message::Response(response).to_bytes(), peer)
                .await
                .expect("respond");
        }
    });
    let phone = tokio::spawn(async move {
        Phone {
            dialog: dialogs.recv().await.expect("ACK"),
            socket: phone_socket,
            address,
            cseq: 10,
            responses,
            _media: media,
            task,
        }
    });
    (address, phone)
}

struct Call {
    orchestrator: Arc<Orchestrator>,
    coordinator: Arc<UnifiedCoordinator>,
    adapter: Arc<SipAdapter>,
    store: Arc<SlowStore>,
    events: broadcast::Receiver<Event>,
    conversation: ConversationId,
    connection: ConnectionId,
    phone: Phone,
}

impl Call {
    async fn connect() -> Self {
        let (address, phone) = answering_phone().await;
        let coordinator = UnifiedCoordinator::new(SipConfig::local("uac", 0))
            .await
            .expect("coordinator");
        let adapter = SipAdapter::new(Arc::clone(&coordinator))
            .await
            .expect("adapter");
        let store = SlowStore::new();
        let mut config = CoreConfig::default();
        config.message_store = store.clone();
        let orchestrator = Orchestrator::new(config);
        orchestrator
            .register(adapter.clone() as Arc<dyn ConnectionAdapter>)
            .expect("register");
        let mut events = orchestrator.subscribe_events();
        let conversation = orchestrator
            .open_conversation(
                TenantId::new(),
                ConversationPolicy::default(),
                HashMap::new(),
            )
            .await
            .unwrap();
        let session_id = orchestrator
            .start_session(conversation.clone(), SessionMedium::Mixed, vec![])
            .await
            .unwrap();
        let connection = orchestrator
            .originate_connection(
                OriginateRequest::new(
                    session_id,
                    ParticipantId::new(),
                    format!("sip:phone@{address}"),
                    Direction::Outbound,
                    CapabilityDescriptor::default(),
                )
                .with_transport(Transport::Sip),
            )
            .await
            .expect("originate")
            .connection
            .id
            .clone();
        within("the call connects", async {
            while !matches!(
                events.recv().await.unwrap(),
                Event::ConnectionConnected { connection_id, .. } if connection_id == connection
            ) {}
        })
        .await;
        let phone = within("the dialog", phone).await.expect("phone");
        Self {
            orchestrator,
            coordinator,
            adapter,
            store,
            events,
            conversation,
            connection,
            phone,
        }
    }

    /// Keep core busy with a message until [`Self::hang_up`].
    async fn hold_core(&mut self) {
        self.phone.say("first").await;
        within(
            "core stores the first message",
            self.store.entered.acquire(),
        )
        .await
        .unwrap()
        .forget();
    }

    /// The phone hangs up. Core goes on only after the adapter has ended its
    /// route. Returns what core reported for the connection up to its end.
    async fn hang_up(&mut self) -> Vec<Event> {
        self.phone.send(Method::Bye, "", "").await;
        within("the adapter ends the route", async {
            while self.adapter.is_connection_live(&self.connection) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        self.store.proceed.add_permits(1);
        within("the end of the call", async {
            let mut seen = Vec::new();
            loop {
                let event = self.events.recv().await.unwrap();
                let ended = matches!(
                    &event,
                    Event::ConnectionEnded { connection_id, .. }
                        if *connection_id == self.connection
                );
                seen.push(event);
                if ended {
                    return seen;
                }
            }
        })
        .await
    }

    async fn close(self) {
        self.adapter.drain().await.expect("adapter drain");
        self.coordinator
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("coordinator shutdown");
        self.phone.task.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_sent_just_before_the_bye_is_delivered() {
    let mut call = Call::connect().await;
    call.hold_core().await;
    call.phone.say("last").await;
    call.hang_up().await;

    let stored = call
        .orchestrator
        .list_messages(call.conversation.clone(), MessageFilter::default(), None)
        .await
        .unwrap();
    let bodies: Vec<_> = stored.messages.iter().map(|m| m.body.as_ref()).collect();
    assert_eq!(bodies, [b"first".as_slice(), b"last".as_slice()]);
    call.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_transfer_result_sent_just_before_the_bye_is_delivered() {
    let mut call = Call::connect().await;
    call.orchestrator
        .transfer_connection(
            call.connection.clone(),
            TransferTarget::Uri("sip:target@example.test".into()),
        )
        .await
        .expect("REFER is accepted");
    call.hold_core().await;
    call.phone
        .send(
            Method::Notify,
            "Event: refer\r\nSubscription-State: terminated;reason=noresource\r\n\
             Content-Type: message/sipfrag\r\n",
            "SIP/2.0 200 OK\r\n",
        )
        .await;
    let seen = call.hang_up().await;

    assert!(
        seen.iter().any(|event| matches!(
            event,
            Event::ConnectionTransferStatus {
                connection_id,
                status: TransferStatus::Completed { status_code: 200, .. },
                ..
            } if *connection_id == call.connection
        )),
        "{seen:?}"
    );
    call.close().await;
}
