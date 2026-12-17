//! A chat message that arrives just before the caller hangs up is delivered.

#![cfg(feature = "signaling-ws")]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use rvoip_core::adapter::ConnectionAdapter;
use rvoip_core::commands::InboundAction;
use rvoip_core::config::Config;
use rvoip_core::conversation::ConversationPolicy;
use rvoip_core::error::Result;
use rvoip_core::events::Event;
use rvoip_core::ids::{ConnectionId, ConversationId, MessageId, ParticipantId, TenantId};
use rvoip_core::message::Message as StoredMessage;
use rvoip_core::orchestrator::Orchestrator;
use rvoip_core::session::SessionMedium;
use rvoip_core::{
    DataMessage, DataReliability, MemoryMessageStore, MessageFilter, MessagePage, MessageStore,
    PageCursor,
};
use rvoip_webrtc::data_message::{
    encode_data_message, options_for_reliability, EncodedDataMessage,
};
use rvoip_webrtc::peer::{PeerRole, RvoipPeerConnection};
use rvoip_webrtc::signaling::websocket::SignalingMessage;
use rvoip_webrtc::{WebRtcConfig, WebRtcServerBuilder};
use tokio::sync::Semaphore;
use tokio_tungstenite::tungstenite::Message as WsFrame;

const CHAT: &str = "rvoip-messages";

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

fn signal(msg_type: &str, sdp: String, connection_id: String) -> WsFrame {
    let message = SignalingMessage {
        msg_type: msg_type.into(),
        sdp,
        connection_id,
        candidate: String::new(),
        request_id: String::new(),
    };
    WsFrame::Text(serde_json::to_string(&message).unwrap().into())
}

fn chat(text: &str) -> String {
    let message = DataMessage::reliable(CHAT, "text/plain", text.as_bytes().to_vec());
    match encode_data_message(&message).expect("encode chat") {
        EncodedDataMessage::Text(frame) => frame,
        EncodedDataMessage::Binary(_) => panic!("text is sent as a string frame"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_sent_just_before_the_hangup_is_delivered() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let server = WebRtcServerBuilder::new(WebRtcConfig::loopback())
        .with_ws("127.0.0.1:0")
        .build()
        .await
        .expect("server");
    let adapter = server.adapter().clone();
    let store = SlowStore::new();
    let mut config = Config::default();
    config.message_store = store.clone();
    let orchestrator = Orchestrator::new(config);
    orchestrator
        .register(adapter.clone() as Arc<dyn ConnectionAdapter>)
        .expect("register");
    let mut events = orchestrator.subscribe_events();

    let caller = RvoipPeerConnection::new(&WebRtcConfig::loopback(), PeerRole::Offerer)
        .await
        .expect("caller");
    let channel = caller
        .create_data_channel(
            CHAT,
            options_for_reliability(&DataReliability::ReliableOrdered).expect("options"),
        )
        .await
        .expect("chat channel");
    let offer = caller.create_offer_and_gather().await.expect("offer");
    let url = format!("ws://{}", server.ws_addr().expect("ws"));
    let (mut ws, _) = tokio_tungstenite::connect_async(url)
        .await
        .expect("connect");
    ws.send(signal("offer", offer, String::new()))
        .await
        .expect("send offer");
    let answer: SignalingMessage = within("answer", async {
        loop {
            let frame = ws.next().await.expect("socket open").expect("frame");
            let Ok(text) = frame.to_text() else { continue };
            let message: SignalingMessage = serde_json::from_str(text).expect("json");
            if message.msg_type == "answer" {
                return message;
            }
        }
    })
    .await;
    caller
        .set_remote_answer(&answer.sdp)
        .await
        .expect("set answer");

    let connection: ConnectionId = within("inbound", async {
        loop {
            if let Event::ConnectionInbound { connection_id, .. } = events.recv().await.unwrap() {
                return connection_id;
            }
        }
    })
    .await;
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
    orchestrator
        .route_inbound_connection(
            connection.clone(),
            InboundAction::Accept {
                session_id,
                participant_id: ParticipantId::new(),
            },
        )
        .await
        .expect("accept");
    RvoipPeerConnection::wait_data_channel_open(&channel, Duration::from_secs(10))
        .await
        .expect("chat opens");

    // Core is still storing the first message when the second one arrives and
    // the caller hangs up.
    channel.send_text(&chat("first")).await.expect("send");
    within("core stores the first message", store.entered.acquire())
        .await
        .unwrap()
        .forget();
    channel.send_text(&chat("last")).await.expect("send");
    // Nothing outside the adapter shows that it has read "last" while core is
    // held, so give it ample time on loopback. If it were too short, this test
    // would fail rather than pass by luck. Closing the channel is no signal:
    // the close discards data the peer has not sent yet.
    tokio::time::sleep(Duration::from_secs(1)).await;
    ws.send(signal("bye", String::new(), answer.connection_id))
        .await
        .expect("send bye");
    within("the adapter ends the route", async {
        while adapter.is_connection_live(&connection) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    store.proceed.add_permits(1);

    within("the end of the call", async {
        loop {
            match events.recv().await.unwrap() {
                Event::ConnectionEnded { connection_id, .. } if connection_id == connection => {
                    break
                }
                _ => {}
            }
        }
    })
    .await;
    let stored = orchestrator
        .list_messages(conversation, MessageFilter::default(), None)
        .await
        .unwrap();
    let bodies: Vec<_> = stored.messages.iter().map(|m| m.body.as_ref()).collect();
    assert_eq!(bodies, [b"first".as_slice(), b"last".as_slice()]);
    server.shutdown().await;
}
