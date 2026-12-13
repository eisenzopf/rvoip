//! Multi-party fan-out at scale over real QUIC and WebTransport, and
//! per-subscriber layers. Every test runs once per substrate.
//!
//! `scale_publishers_by_subscribers` connects N publishers and M subscribers
//! to one canonical Session. Every subscriber subscribes to every publisher
//! with `stream.subscribe`; each must then receive each publisher's media on
//! its own subscriber-side handle, with no cross-talk. Datagrams are
//! unreliable, so each publisher may lose at most one frame in ten once the
//! routes are up.
//!
//! `layered_source_follows_each_subscribers_layer_choice` has one publisher
//! send a source as two Streams (low and high), registered as layers with
//! `Orchestrator::set_publisher_stream_layer`. Two subscribers pick different
//! layers with `Orchestrator::set_subscriber_layer`, then one switches. Each
//! receives only its layer, and a switch keeps the same subscriber handle.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use chrono::Utc;
use rvoip_auth_core::bearer_stub;
use rvoip_core::adapter::ConnectionAdapter;
use rvoip_core::events::Event;
use rvoip_core::ids::{ConnectionId, SessionId, StreamId};
use rvoip_core::stream::{MediaFrame, MediaStream, StreamKind};
use rvoip_core::subscriptions::MediaLayer;
use rvoip_core::{Config, Orchestrator};
use rvoip_quic::{
    spawn_datagram_reader as quic_spawn_datagram_reader, QuicDatagramMediaStream, UctpQuicAdapter,
    UctpQuicClient, UctpQuicConfig,
};
use rvoip_uctp::envelope::UctpEnvelope;
use rvoip_uctp::payloads::{auth, session::SessionInvite, stream};
use rvoip_uctp::state::{
    OrchestratorSubscriptionHandler, ResourceBindingError, SessionBindingResolver,
};
use rvoip_uctp::substrate::{dev_client_config_trusting, dispatch_by_alpn, self_signed_for_dev};
use rvoip_uctp::types::MessageType;
use rvoip_webtransport::{
    spawn_datagram_reader as wt_spawn_datagram_reader, UctpWtAdapter, UctpWtClient, UctpWtConfig,
    WebTransportDatagramMediaStream,
};
use tokio::sync::{broadcast, mpsc};

const ALPN_UCTP: &[u8] = b"uctp/1";
#[derive(Clone, Copy, Debug)]
enum Transport {
    Quic,
    WebTransport,
}

impl Transport {
    fn alpn(self) -> &'static [u8] {
        match self {
            Transport::Quic => ALPN_UCTP,
            Transport::WebTransport => rvoip_uctp::UCTP_WEBTRANSPORT_ALPN_BYTES,
        }
    }

    fn substrate(self) -> &'static str {
        match self {
            Transport::Quic => "quic",
            Transport::WebTransport => "webtransport",
        }
    }
}

const PRIME: &[u8] = &[0x00, 0x00, 0x00, 0x00, 0xFF];

fn default_codec() -> rvoip_core::capability::CodecInfo {
    rvoip_core::capability::CodecInfo {
        name: "opus".into(),
        clock_rate_hz: 48_000,
        channels: 1,
        fmtp: None,
        payload_type: None,
    }
}

struct Server {
    orchestrator: Arc<Orchestrator>,
    adapter: Arc<dyn ConnectionAdapter>,
    transport: Transport,
    events: broadcast::Receiver<Event>,
    addr: std::net::SocketAddr,
    client_config: rustls::ClientConfig,
    session: SessionId,
}

async fn start_server(transport: Transport) -> Server {
    let _ = tracing_subscriber::fmt::try_init();
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (cert_der, key_der) = self_signed_for_dev(&["localhost".into()]).expect("self_signed");
    let mut tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der.clone()], key_der)
        .expect("server tls");
    tls.alpn_protocols = vec![transport.alpn().to_vec()];
    let endpoint = Arc::new(
        rvoip_uctp::substrate::make_server_endpoint(
            "127.0.0.1:0".parse().unwrap(),
            Arc::new(tls),
            quinn::TransportConfig::default(),
        )
        .expect("endpoint"),
    );
    let addr = endpoint.local_addr().expect("local_addr");
    let mut routes =
        dispatch_by_alpn(Arc::clone(&endpoint), &[transport.alpn()]).expect("dispatcher");
    let accept_rx = routes.take(transport.alpn()).expect("accept channel");

    let orchestrator = Orchestrator::new(Config::default());
    let handler = OrchestratorSubscriptionHandler::new(
        Arc::clone(&orchestrator),
        orchestrator.publisher_registry(),
    );
    let session = SessionId::new();
    let resolver: Arc<dyn SessionBindingResolver> = Arc::new({
        let session = session.clone();
        move |_: &rvoip_core::identity::AuthenticatedPrincipal,
              _: &SessionId|
              -> Result<SessionId, ResourceBindingError> { Ok(session.clone()) }
    });
    let adapter: Arc<dyn ConnectionAdapter> = match transport {
        Transport::Quic => UctpQuicAdapter::new(
            UctpQuicConfig::new(Arc::clone(&endpoint), accept_rx, bearer_stub())
                .with_subscription_handler(handler)
                .with_session_binding_resolver(resolver)
                .with_orchestrator(Arc::clone(&orchestrator)),
        )
        .await
        .expect("quic adapter"),
        Transport::WebTransport => UctpWtAdapter::new(
            UctpWtConfig::new(Arc::clone(&endpoint), accept_rx, bearer_stub())
                .with_subscription_handler(handler)
                .with_session_binding_resolver(resolver)
                .with_orchestrator(Arc::clone(&orchestrator)),
        )
        .await
        .expect("webtransport adapter"),
    };
    orchestrator
        .register(Arc::clone(&adapter))
        .expect("register");
    let events = orchestrator.subscribe_events();
    Server {
        orchestrator,
        adapter,
        transport,
        events,
        addr,
        client_config: dev_client_config_trusting(&cert_der).expect("client cfg"),
        session,
    }
}

enum Client {
    Quic(Arc<UctpQuicClient>),
    WebTransport(Arc<UctpWtClient>),
}

impl Client {
    async fn connect(server: &Server) -> Self {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
        let endpoint = quinn::Endpoint::new(
            quinn::EndpointConfig::default(),
            None,
            socket,
            Arc::new(quinn::TokioRuntime),
        )
        .expect("client endpoint");
        let config = Arc::new(server.client_config.clone());
        match server.transport {
            Transport::Quic => Client::Quic(
                UctpQuicClient::connect(&endpoint, server.addr, "localhost", config)
                    .await
                    .expect("quic connect"),
            ),
            Transport::WebTransport => {
                let url =
                    url::Url::parse(&format!("https://localhost:{}/uctp", server.addr.port()))
                        .expect("url");
                Client::WebTransport(
                    UctpWtClient::connect(&endpoint, server.addr, &url, config)
                        .await
                        .expect("webtransport connect"),
                )
            }
        }
    }

    fn take_inbound(&self) -> mpsc::Receiver<UctpEnvelope> {
        match self {
            Client::Quic(client) => client.take_inbound(),
            Client::WebTransport(client) => client.take_inbound(),
        }
        .expect("take_inbound")
    }

    async fn send(&self, env: UctpEnvelope) {
        match self {
            Client::Quic(client) => client.send(env).await.expect("send envelope"),
            Client::WebTransport(client) => client.send(env).await.expect("send envelope"),
        }
    }

    /// Client-side media streams for `infos`. Inbound streams also get a
    /// datagram reader that routes by `stream_local_id`.
    fn streams(
        &self,
        infos: &[stream::StreamInfo],
        direction: rvoip_core::connection::Direction,
    ) -> Vec<Arc<dyn MediaStream>> {
        let inbound = direction == rvoip_core::connection::Direction::Inbound;
        match self {
            Client::Quic(client) => {
                let streams: Vec<_> = infos
                    .iter()
                    .map(|info| {
                        QuicDatagramMediaStream::start(
                            StreamId::from_string(info.strm_id.clone()),
                            StreamKind::Audio,
                            default_codec(),
                            direction,
                            info.stream_local_id,
                            client.connection.clone(),
                        )
                    })
                    .collect();
                if inbound {
                    quic_spawn_datagram_reader(
                        client.connection.clone(),
                        Arc::new(parking_lot::RwLock::new(streams.clone())),
                        None,
                    );
                }
                streams
                    .into_iter()
                    .map(|stream| stream as Arc<dyn MediaStream>)
                    .collect()
            }
            Client::WebTransport(client) => {
                let streams: Vec<_> = infos
                    .iter()
                    .map(|info| {
                        WebTransportDatagramMediaStream::start(
                            StreamId::from_string(info.strm_id.clone()),
                            StreamKind::Audio,
                            default_codec(),
                            direction,
                            info.stream_local_id,
                            client.session.clone(),
                        )
                    })
                    .collect();
                if inbound {
                    wt_spawn_datagram_reader(
                        client.session.clone(),
                        Arc::new(parking_lot::RwLock::new(streams.clone())),
                        None,
                    );
                }
                streams
                    .into_iter()
                    .map(|stream| stream as Arc<dyn MediaStream>)
                    .collect()
            }
        }
    }
}

struct Peer {
    client: Client,
    inbound: mpsc::Receiver<UctpEnvelope>,
    connection: ConnectionId,
    sid: String,
    wire_connid: String,
    participant: String,
    /// The Streams this peer offered, as the server announced them.
    opened: Vec<stream::StreamInfo>,
}

async fn recv(inbound: &mut mpsc::Receiver<UctpEnvelope>) -> UctpEnvelope {
    tokio::time::timeout(Duration::from_secs(5), inbound.recv())
        .await
        .expect("envelope timeout")
        .expect("inbound closed")
}

async fn next_stream_opened(inbound: &mut mpsc::Receiver<UctpEnvelope>) -> stream::StreamInfo {
    for _ in 0..50 {
        let env = recv(inbound).await;
        if env.msg_type == MessageType::StreamOpened {
            let payload: stream::StreamOpened = env.decode_payload().expect("stream.opened");
            return payload.stream;
        }
    }
    panic!("no stream.opened envelope arrived");
}

async fn next_ack(inbound: &mut mpsc::Receiver<UctpEnvelope>) {
    for _ in 0..50 {
        let env = recv(inbound).await;
        match env.msg_type {
            MessageType::Ack => return,
            MessageType::Error => panic!("request rejected: {env:?}"),
            _ => {}
        }
    }
    panic!("no ack arrived");
}

/// How long one peer may take to connect, authenticate, invite and offer.
const JOIN_DEADLINE: Duration = Duration::from_secs(15);

/// Connect, authenticate, invite, and offer `streams` audio Streams.
async fn join(server: &mut Server, name: &str, streams: usize) -> Peer {
    tokio::time::timeout(JOIN_DEADLINE, join_unbounded(server, name, streams))
        .await
        .unwrap_or_else(|_| panic!("{name} did not join within {JOIN_DEADLINE:?}"))
}

async fn join_unbounded(server: &mut Server, name: &str, streams: usize) -> Peer {
    let client = Client::connect(server).await;
    let mut inbound = client.take_inbound();

    client
        .send(UctpEnvelope::new(
            MessageType::AuthHello,
            serde_json::to_value(auth::AuthHello {
                device: auth::Device {
                    id: format!("dev_{name}"),
                    kind: "desktop".into(),
                    platform: "test".into(),
                    sdk_version: "scale/0.1".into(),
                },
                auth_methods: vec!["bearer".into()],
                capabilities: serde_json::Value::Object(Default::default()),
            })
            .unwrap(),
        ))
        .await;
    let challenge = recv(&mut inbound).await;
    assert_eq!(challenge.msg_type, MessageType::AuthChallenge);
    client
        .send(
            UctpEnvelope::new(
                MessageType::AuthResponse,
                serde_json::to_value(auth::AuthResponse {
                    method: "bearer".into(),
                    credential: "test-token".into(),
                    actor_token: None,
                })
                .unwrap(),
            )
            .with_in_reply_to(challenge.id),
        )
        .await;
    assert_eq!(recv(&mut inbound).await.msg_type, MessageType::AuthSession);

    let sid = format!("sess_{name}");
    let participant = format!("part_{name}");
    let wire_connid = format!("conn_{name}");
    client
        .send(UctpEnvelope {
            v: 1,
            msg_type: MessageType::SessionInvite,
            id: format!("env_{sid}"),
            ts: Utc::now(),
            cid: Some(format!("conv_{sid}")),
            sid: Some(sid.clone()),
            connid: None,
            in_reply_to: None,
            payload: serde_json::to_value(SessionInvite {
                from: participant.clone(),
                to: vec!["part_server".into()],
                medium: "voice".into(),
                intent: "synchronous-engagement".into(),
                capabilities_offer: serde_json::Value::Object(Default::default()),
            })
            .unwrap(),
            signature: None,
        })
        .await;
    let connection = loop {
        match tokio::time::timeout(Duration::from_secs(5), server.events.recv()).await {
            Ok(Ok(Event::ConnectionInbound { connection_id, .. })) => break connection_id,
            Ok(Ok(_)) => continue,
            Ok(Err(error)) => panic!("server events failed while {name} joined: {error}"),
            Err(_) => panic!("no ConnectionInbound for {name}"),
        }
    };
    let offered: Vec<serde_json::Value> = (0..streams)
        .map(|index| {
            serde_json::json!({
                "id": format!("strm_{name}_{index}"),
                "kind": "audio",
                "direction": "sendrecv",
                "codec_preferences": ["opus"]
            })
        })
        .collect();
    client
        .send(
            UctpEnvelope::new(
                MessageType::ConnectionOffer,
                serde_json::json!({
                    "by_participant": participant,
                    "substrate": server.transport.substrate(),
                    "capabilities": {},
                    "streams_offered": offered,
                    "substrate_setup": null
                }),
            )
            .with_sid(sid.as_str())
            .with_connid(wire_connid.as_str()),
        )
        .await;
    client
        .send(
            UctpEnvelope::new(MessageType::ConnectionReady, serde_json::json!({}))
                .with_sid(sid.as_str())
                .with_connid(wire_connid.as_str()),
        )
        .await;
    let mut opened = Vec::new();
    for _ in 0..streams {
        opened.push(next_stream_opened(&mut inbound).await);
    }
    opened.sort_by(|a, b| a.strm_id.cmp(&b.strm_id));
    Peer {
        client,
        inbound,
        connection,
        sid,
        wire_connid,
        participant,
        opened,
    }
}

async fn subscribe(peer: &mut Peer, strm_id: &str) {
    peer.client
        .send(
            UctpEnvelope::new(
                MessageType::StreamSubscribe,
                serde_json::to_value(stream::StreamSubscribe {
                    by_participant: peer.participant.clone(),
                    subscriptions: vec![stream::StreamSubscription {
                        strm_id: Some(strm_id.into()),
                        ..Default::default()
                    }],
                })
                .unwrap(),
            )
            .with_sid(peer.sid.as_str())
            .with_connid(peer.wire_connid.as_str()),
        )
        .await;
    next_ack(&mut peer.inbound).await;
}

/// Client-side sender for one of `peer`'s offered Streams.
fn publish(peer: &Peer, index: usize) -> Arc<dyn MediaStream> {
    peer.client
        .streams(
            &peer.opened[index..=index],
            rvoip_core::connection::Direction::Outbound,
        )
        .remove(0)
}

async fn send(stream: &Arc<dyn MediaStream>, payload: Vec<u8>) {
    stream
        .frames_out()
        .send(MediaFrame {
            stream_id: stream.id(),
            kind: StreamKind::Audio,
            payload: Bytes::from(payload),
            timestamp_rtp: 0,
            captured_at: Utc::now(),
            payload_type: None,
        })
        .await
        .expect("send frame");
}

/// Receiver side for the subscriber handles announced to `peer`.
fn receive(
    peer: &Peer,
    announced: &[stream::StreamInfo],
) -> Vec<(u16, mpsc::Receiver<MediaFrame>)> {
    let streams = peer
        .client
        .streams(announced, rvoip_core::connection::Direction::Inbound);
    announced
        .iter()
        .zip(streams)
        .map(|(info, stream)| {
            (
                info.stream_local_id,
                stream.try_frames_in().expect("subscriber receiver"),
            )
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scale_publishers_by_subscribers_over_quic() {
    scale_publishers_by_subscribers(Transport::Quic).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scale_publishers_by_subscribers_over_webtransport() {
    scale_publishers_by_subscribers(Transport::WebTransport).await;
}

async fn scale_publishers_by_subscribers(transport: Transport) {
    const PUBLISHERS: usize = 4;
    const SUBSCRIBERS: usize = 4;
    const FRAMES: u8 = 20;

    let mut server = start_server(transport).await;
    let mut publishers = Vec::new();
    for index in 0..PUBLISHERS {
        publishers.push(join(&mut server, &format!("pub{index}"), 1).await);
    }
    let mut subscribers = Vec::new();
    for index in 0..SUBSCRIBERS {
        let mut peer = join(&mut server, &format!("sub{index}"), 1).await;
        for publisher in &publishers {
            subscribe(&mut peer, &publisher.opened[0].strm_id).await;
        }
        subscribers.push(peer);
    }

    let senders: Vec<_> = publishers.iter().map(|peer| publish(peer, 0)).collect();

    // One priming frame per publisher makes every subscriber's adapter
    // allocate one handle per publisher and announce it.
    for sender in &senders {
        send(sender, PRIME.to_vec()).await;
    }
    let mut receivers = Vec::new();
    for subscriber in &mut subscribers {
        let mut announced = Vec::new();
        for _ in 0..PUBLISHERS {
            announced.push(next_stream_opened(&mut subscriber.inbound).await);
        }
        let handles: HashSet<u16> = announced.iter().map(|info| info.stream_local_id).collect();
        assert_eq!(handles.len(), PUBLISHERS, "duplicate subscriber handles");
        assert!(!handles.contains(&subscriber.opened[0].stream_local_id));
        receivers.push(receive(subscriber, &announced));
    }
    // Let the subscriber readers settle before the measured frames.
    tokio::time::sleep(Duration::from_millis(100)).await;

    for seq in 0..FRAMES {
        for (index, sender) in senders.iter().enumerate() {
            send(sender, vec![0xA0 + index as u8, seq]).await;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }

    // One deadline for every subscriber handle of this transport.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    for (subscriber, handles) in receivers.iter_mut().enumerate() {
        // Each handle must carry exactly one publisher, and together the
        // handles must carry every publisher.
        let mut publisher_of_handle: HashMap<u16, u8> = HashMap::new();
        let mut counts: HashMap<u8, usize> = HashMap::new();
        for (handle, rx) in handles.iter_mut() {
            let mut seen = 0usize;
            while seen < FRAMES as usize {
                let frame = match tokio::time::timeout_at(deadline, rx.recv()).await {
                    Ok(Some(frame)) => frame,
                    _ => break,
                };
                if frame.payload.as_ref() == PRIME {
                    continue;
                }
                let marker = frame.payload[0];
                let owner = *publisher_of_handle.entry(*handle).or_insert(marker);
                assert_eq!(
                    owner, marker,
                    "subscriber {subscriber} handle {handle} mixed publishers"
                );
                *counts.entry(marker).or_default() += 1;
                seen += 1;
            }
        }
        let owners: HashSet<u8> = publisher_of_handle.values().copied().collect();
        assert_eq!(
            owners.len(),
            PUBLISHERS,
            "subscriber {subscriber} saw publishers {owners:?}"
        );
        // Datagrams are unreliable by design; allow a little loss but no
        // more than one frame in ten.
        for (marker, count) in counts {
            assert!(
                count * 10 >= FRAMES as usize * 9,
                "subscriber {subscriber} got {count}/{FRAMES} frames from publisher {marker:#x}"
            );
        }
    }
    assert_eq!(
        server
            .orchestrator
            .subscribers_for(
                &server.session,
                &publishers[0].connection,
                &StreamId::from_string(publishers[0].opened[0].strm_id.clone()),
            )
            .len(),
        SUBSCRIBERS
    );
    drop(server.adapter);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn layered_source_follows_each_subscribers_layer_choice_over_quic() {
    layered_source_follows_each_subscribers_layer_choice(Transport::Quic).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn layered_source_follows_each_subscribers_layer_choice_over_webtransport() {
    layered_source_follows_each_subscribers_layer_choice(Transport::WebTransport).await;
}

async fn layered_source_follows_each_subscribers_layer_choice(transport: Transport) {
    let mut server = start_server(transport).await;
    // The publisher offers two Streams: index 0 is the low layer, index 1
    // the high layer of the same source.
    let publisher = join(&mut server, "layered", 2).await;
    let low = StreamId::from_string(publisher.opened[0].strm_id.clone());
    let high = StreamId::from_string(publisher.opened[1].strm_id.clone());
    server
        .orchestrator
        .set_publisher_stream_layer(
            &server.session,
            &publisher.connection,
            &high,
            &low,
            MediaLayer::LOW,
        )
        .expect("register layer");
    server
        .orchestrator
        .set_publisher_stream_layer(
            &server.session,
            &publisher.connection,
            &high,
            &high,
            MediaLayer::HIGH,
        )
        .expect("register layer");

    // Subscribing to one layer subscribes to the source.
    let mut wants_high = join(&mut server, "viewer_high", 1).await;
    subscribe(&mut wants_high, low.as_str()).await;
    let mut wants_low = join(&mut server, "viewer_low", 1).await;
    subscribe(&mut wants_low, low.as_str()).await;
    server
        .orchestrator
        .set_subscriber_layer(&wants_low.connection, MediaLayer::LOW)
        .expect("layer choice");

    let send_low = publish(&publisher, 0);
    let send_high = publish(&publisher, 1);

    send(&send_low, PRIME.to_vec()).await;
    send(&send_high, PRIME.to_vec()).await;
    let high_announced = next_stream_opened(&mut wants_high.inbound).await;
    let low_announced = next_stream_opened(&mut wants_low.inbound).await;
    let mut high_rx = receive(&wants_high, &[high_announced]);
    let mut low_rx = receive(&wants_low, &[low_announced]);
    tokio::time::sleep(Duration::from_millis(100)).await;

    async fn markers(rx: &mut mpsc::Receiver<MediaFrame>, want: usize) -> Vec<u8> {
        let mut seen = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while seen.len() < want {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(frame)) if frame.payload.as_ref() != PRIME => seen.push(frame.payload[0]),
                Ok(Some(_)) => {}
                _ => break,
            }
        }
        seen
    }
    async fn round(low: &Arc<dyn MediaStream>, high: &Arc<dyn MediaStream>) {
        for seq in 0..10u8 {
            send(low, vec![0x10, seq]).await;
            send(high, vec![0x20, seq]).await;
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    fn only(seen: &[u8], marker: u8) {
        assert!(seen.len() >= 8, "too few frames: {seen:?}");
        assert!(seen.iter().all(|m| *m == marker), "wrong layer: {seen:?}");
    }

    round(&send_low, &send_high).await;
    only(&markers(&mut high_rx[0].1, 10).await, 0x20);
    only(&markers(&mut low_rx[0].1, 10).await, 0x10);

    // The high viewer drops to the low layer. Media keeps arriving on the
    // handle it already has; no new handle is announced.
    server
        .orchestrator
        .set_subscriber_layer(&wants_high.connection, MediaLayer::LOW)
        .expect("layer choice");
    round(&send_low, &send_high).await;
    only(&markers(&mut high_rx[0].1, 10).await, 0x10);
    only(&markers(&mut low_rx[0].1, 10).await, 0x10);
    assert_no_stream_opened(&mut wants_high, "a layer switch").await;

    // The high layer ends while low goes on. The source is named after the
    // high layer, yet both viewers stay on their handles with no new
    // stream.opened, and receive the low layer.
    server
        .orchestrator
        .set_subscriber_layer(&wants_high.connection, MediaLayer::HIGH)
        .expect("layer choice");
    server.orchestrator.drop_publisher_stream_subscriptions(
        &server.session,
        &publisher.connection,
        &high,
    );
    for seq in 0..10u8 {
        send(&send_low, vec![0x10, seq]).await;
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    only(&markers(&mut high_rx[0].1, 10).await, 0x10);
    only(&markers(&mut low_rx[0].1, 10).await, 0x10);
    assert_no_stream_opened(&mut wants_high, "the high layer ending").await;
    assert_no_stream_opened(&mut wants_low, "the high layer ending").await;
    drop(server.adapter);
}

async fn assert_no_stream_opened(peer: &mut Peer, after: &str) {
    let opened = tokio::time::timeout(Duration::from_millis(200), async {
        loop {
            match peer.inbound.recv().await {
                Some(env) if env.msg_type == MessageType::StreamOpened => return env,
                Some(_) => continue,
                None => std::future::pending().await,
            }
        }
    })
    .await;
    assert!(
        opened.is_err(),
        "{after} must not open a new subscriber stream"
    );
}
