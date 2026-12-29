//! Real UDP sockets that play phones, and the caller under test.
#![allow(dead_code)]

use rvoip_sip_core::{parse_message, HeaderName, Message, Method, Request};
use rvoip_sip_dialog::{
    api::unified::UnifiedDialogApi,
    config::{unified::HybridConfigBuilder, DialogManagerConfig},
    transaction::{
        transport::{TransportManager, TransportManagerConfig},
        TransactionManager,
    },
    DialogId, DialogState,
};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{net::UdpSocket, time::timeout};

pub const SDP: &str = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\n\
    t=0 0\r\nm=audio 40000 RTP/AVP 0\r\n";
pub const QUIET: Duration = Duration::from_millis(400);

pub struct Phone(pub UdpSocket);

impl Phone {
    pub async fn on(ip: &str) -> Self {
        Self(UdpSocket::bind((ip, 0)).await.unwrap())
    }

    pub fn address(&self) -> SocketAddr {
        self.0.local_addr().unwrap()
    }

    pub async fn next_within(&self, wait: Duration) -> Option<(Message, SocketAddr)> {
        let mut buffer = vec![0; 65536];
        let (length, from) = timeout(wait, self.0.recv_from(&mut buffer))
            .await
            .ok()?
            .unwrap();
        Some((parse_message(&buffer[..length]).unwrap(), from))
    }

    /// The next request with this method; others are passed over.
    pub async fn request(&self, method: Method) -> (Request, SocketAddr) {
        loop {
            let (message, from) = self
                .next_within(Duration::from_secs(5))
                .await
                .unwrap_or_else(|| panic!("no {method} arrived"));
            if let Message::Request(request) = message {
                if request.method() == method {
                    return (request, from);
                }
            }
        }
    }

    pub async fn hears_nothing(&self) {
        if let Some((message, _)) = self.next_within(QUIET).await {
            panic!(
                "an address outside the call got {}",
                String::from_utf8_lossy(&message.to_bytes())
            );
        }
    }

    pub async fn answer(&self, request: &Request, to: SocketAddr, status: &str, more: &[String]) {
        self.0
            .send_to(answer(request, status, "phone", more).as_bytes(), to)
            .await
            .unwrap();
    }
}

pub fn header(request: &Request, name: HeaderName) -> String {
    request
        .headers
        .iter()
        .filter(|header| header.name() == name)
        .map(|header| format!("{header}\r\n"))
        .collect()
}

pub fn answer(request: &Request, status: &str, tag: &str, more: &[String]) -> String {
    let mut to = header(request, HeaderName::To);
    if request.to().unwrap().tag().is_none() {
        to = format!("{};tag={tag}\r\n", to.trim_end());
    }
    let mut text = format!(
        "SIP/2.0 {status}\r\n{}{}{to}{}{}",
        header(request, HeaderName::Via),
        header(request, HeaderName::From),
        header(request, HeaderName::CallId),
        header(request, HeaderName::CSeq),
    );
    for line in more {
        text.push_str(line);
        text.push_str("\r\n");
    }
    text + "Content-Length: 0\r\n\r\n"
}

pub fn contact(address: SocketAddr) -> String {
    format!("Contact: <sip:phone@{address}>")
}

pub struct Caller {
    pub api: UnifiedDialogApi,
    pub transactions: Arc<TransactionManager>,
    pub address: SocketAddr,
}

impl Caller {
    pub async fn start(configure: impl FnOnce(HybridConfigBuilder) -> HybridConfigBuilder) -> Self {
        let (mut transport, events) = TransportManager::new(TransportManagerConfig {
            enable_udp: true,
            enable_tcp: false,
            enable_ws: false,
            enable_tls: false,
            bind_addresses: vec!["127.0.0.1:0".parse().unwrap()],
            ..Default::default()
        })
        .await
        .unwrap();
        transport.initialize().await.unwrap();
        let address = transport
            .default_transport()
            .await
            .unwrap()
            .local_addr()
            .unwrap();
        let (transactions, events) =
            TransactionManager::with_transport_manager(transport, events, Some(32))
                .await
                .unwrap();
        let transactions = Arc::new(transactions);
        let api = UnifiedDialogApi::with_global_events(
            transactions.clone(),
            events,
            configure(
                DialogManagerConfig::hybrid(address)
                    .with_from_uri("sip:connect@127.0.0.1")
                    .with_domain("127.0.0.1"),
            )
            .build(),
        )
        .await
        .unwrap();
        api.start().await.unwrap();
        Self {
            api,
            transactions,
            address,
        }
    }

    /// Dial the phone and give back the INVITE it got.
    pub async fn dial(&self, phone: &Phone) -> (DialogId, Request, SocketAddr) {
        let call = self
            .api
            .make_call(
                "sip:connect@127.0.0.1",
                &format!("sip:phone@{}", phone.address()),
                None,
            )
            .await
            .unwrap();
        let (invite, from) = phone.request(Method::Invite).await;
        (call.dialog().id().clone(), invite, from)
    }

    pub async fn answered(&self, phone: &Phone, target: &Phone) -> (DialogId, Request) {
        let (id, invite, from) = self.dial(phone).await;
        phone
            .answer(&invite, from, "200 OK", &[contact(target.address())])
            .await;
        (id, invite)
    }

    pub async fn confirmed(&self, id: &DialogId) {
        for _ in 0..100 {
            if self.state(id) == Some(DialogState::Confirmed) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the call was never confirmed");
    }

    pub fn state(&self, id: &DialogId) -> Option<DialogState> {
        let manager = self.api.dialog_manager().inner_manager();
        manager.get_dialog(id).ok().map(|dialog| dialog.state)
    }

    pub async fn ask(&self, id: &DialogId, method: Method) {
        let body = (method == Method::Invite).then(|| SDP.into());
        self.api
            .send_request_in_dialog(id, method, body)
            .await
            .unwrap();
    }

    pub async fn stop(self) {
        self.api.stop().await.unwrap();
        self.transactions.shutdown().await;
    }
}
