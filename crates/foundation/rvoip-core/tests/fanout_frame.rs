//! v0.x MP3a — `Orchestrator::fanout_frame` primitive.
//!
//! Exercises the multi-party media routing primitive in isolation. A
//! StubAdapter exposes a `StubMediaStream` per ConnectionId so the test
//! can register multiple "subscribers" and observe frame arrival
//! per-subscriber. Adapter datagram-receive integration (the publisher
//! side calling `fanout_frame`) is MP3b — out of scope here.

use bytes::Bytes;
use chrono::Utc;
use rvoip_core::adapter::{
    AdapterEvent, AdapterKind, ConnectionAdapter, ConnectionHandle, EndReason, OriginateRequest,
    RejectReason, SignatureHeaders, TransferTarget,
};
use rvoip_core::capability::{CapabilityDescriptor, CodecInfo, NegotiatedCodecs};
use rvoip_core::config::Config;
use rvoip_core::connection::{Connection, ConnectionState, Direction, Transport, TransportHandle};
use rvoip_core::error::{Result, RvoipError};
use rvoip_core::identity::IdentityAssurance;
use rvoip_core::ids::{ConnectionId, ParticipantId, SessionId, StreamId};
use rvoip_core::message::Message;
use rvoip_core::orchestrator::Orchestrator;
use rvoip_core::stream::{MediaFrame, MediaStream, QualitySnapshot, StreamKind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::Duration;
use tokio::sync::mpsc;

// ---------------------------------------------------------------- StubMediaStream

struct StubMediaStream {
    id: StreamId,
    kind: StreamKind,
    out_tx: mpsc::Sender<MediaFrame>,
    // The matching receiver is held by the test harness, not the stream.
}

impl StubMediaStream {
    fn new(kind: StreamKind) -> (Arc<Self>, mpsc::Receiver<MediaFrame>) {
        let (out_tx, out_rx) = mpsc::channel(16);
        let stream = Arc::new(Self {
            id: StreamId::new(),
            kind,
            out_tx,
        });
        (stream, out_rx)
    }
}

#[async_trait::async_trait]
impl MediaStream for StubMediaStream {
    fn id(&self) -> StreamId {
        self.id.clone()
    }
    fn kind(&self) -> StreamKind {
        self.kind
    }
    fn codec(&self) -> CodecInfo {
        CodecInfo {
            name: "PCMU".into(),
            clock_rate_hz: 8_000,
            channels: 1,
            fmtp: None,
            payload_type: None,
        }
    }
    fn direction(&self) -> Direction {
        Direction::Outbound
    }
    fn frames_in(&self) -> mpsc::Receiver<MediaFrame> {
        // Not exercised by fanout_frame; return a dead channel.
        let (_, rx) = mpsc::channel(1);
        rx
    }
    fn frames_out(&self) -> mpsc::Sender<MediaFrame> {
        self.out_tx.clone()
    }
    fn quality_snapshot(&self) -> QualitySnapshot {
        QualitySnapshot::default()
    }
    async fn close(self: Arc<Self>) -> Result<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------- StubAdapter

struct StubAdapter {
    streams: Arc<dashmap::DashMap<ConnectionId, Vec<Arc<dyn MediaStream>>>>,
    inbound: StdMutex<Option<mpsc::Receiver<AdapterEvent>>>,
    /// How often fan-out asked for a subscriber stream / listed streams.
    allocate_calls: AtomicUsize,
    streams_calls: AtomicUsize,
}

impl StubAdapter {
    fn new() -> (Arc<Self>, mpsc::Sender<AdapterEvent>) {
        let (tx, rx) = mpsc::channel(64);
        let adapter = Arc::new(Self {
            streams: Arc::new(dashmap::DashMap::new()),
            inbound: StdMutex::new(Some(rx)),
            allocate_calls: AtomicUsize::new(0),
            streams_calls: AtomicUsize::new(0),
        });
        (adapter, tx)
    }

    fn add_streams(&self, conn: ConnectionId, streams: Vec<Arc<dyn MediaStream>>) {
        self.streams.insert(conn, streams);
    }
}

#[async_trait::async_trait]
impl ConnectionAdapter for StubAdapter {
    fn transport(&self) -> Transport {
        Transport::Sip
    }
    fn kind(&self) -> AdapterKind {
        AdapterKind::Substrate
    }
    async fn originate(&self, _request: OriginateRequest) -> Result<ConnectionHandle> {
        Err(RvoipError::NotImplemented("stub originate"))
    }
    async fn accept(&self, _: ConnectionId) -> Result<()> {
        Ok(())
    }
    async fn reject(&self, _: ConnectionId, _: RejectReason) -> Result<()> {
        Ok(())
    }
    async fn end(&self, _: ConnectionId, _: EndReason) -> Result<()> {
        Ok(())
    }
    async fn hold(&self, _: ConnectionId) -> Result<()> {
        Ok(())
    }
    async fn resume(&self, _: ConnectionId) -> Result<()> {
        Ok(())
    }
    async fn transfer(&self, _: ConnectionId, _: TransferTarget) -> Result<()> {
        Ok(())
    }
    async fn allocate_subscriber_stream(
        &self,
        _subscriber: ConnectionId,
        _kind: StreamKind,
        _codec: CodecInfo,
    ) -> Result<Arc<dyn MediaStream>> {
        self.allocate_calls.fetch_add(1, Ordering::Relaxed);
        Err(RvoipError::NotImplemented("stub allocate"))
    }
    async fn streams(&self, conn: ConnectionId) -> Result<Vec<Arc<dyn MediaStream>>> {
        self.streams_calls.fetch_add(1, Ordering::Relaxed);
        Ok(self
            .streams
            .get(&conn)
            .map(|e| e.value().clone())
            .unwrap_or_default())
    }
    async fn send_message(&self, _: ConnectionId, _: Message) -> Result<()> {
        Ok(())
    }
    async fn send_dtmf(&self, _: ConnectionId, _: &str, _: u32) -> Result<()> {
        Ok(())
    }
    async fn renegotiate_media(
        &self,
        _: ConnectionId,
        _: CapabilityDescriptor,
    ) -> Result<NegotiatedCodecs> {
        Ok(NegotiatedCodecs::default())
    }
    fn subscribe_events(&self) -> mpsc::Receiver<AdapterEvent> {
        self.inbound
            .lock()
            .unwrap()
            .take()
            .expect("subscribe_events already consumed")
    }
    fn capabilities(&self) -> CapabilityDescriptor {
        CapabilityDescriptor::default()
    }
    async fn verify_request_signature(
        &self,
        _: ConnectionId,
        _: SignatureHeaders,
    ) -> Result<IdentityAssurance> {
        Ok(IdentityAssurance::Anonymous)
    }
}

// ---------------------------------------------------------------- helpers

fn fake_inbound(connid: ConnectionId) -> Connection {
    Connection {
        id: connid,
        session_id: SessionId::new(),
        participant_id: ParticipantId::new(),
        transport: Transport::Sip,
        direction: Direction::Inbound,
        state: ConnectionState::Connecting,
        capabilities: CapabilityDescriptor::default(),
        negotiated_codecs: NegotiatedCodecs::default(),
        streams: vec![],
        messaging_enabled: false,
        transport_handle: TransportHandle(Arc::new(())),
        opened_at: Utc::now(),
        closed_at: None,
    }
}

fn frame(kind: StreamKind, body: &[u8]) -> MediaFrame {
    MediaFrame {
        stream_id: StreamId::new(),
        kind,
        payload: Bytes::copy_from_slice(body),
        timestamp_rtp: 0,
        captured_at: Utc::now(),
        payload_type: None,
    }
}

/// Register a Connection with the orchestrator by emitting an
/// `InboundConnection` AdapterEvent and waiting for the normalization
/// loop to track it. Returns once the orchestrator can resolve the
/// ConnectionId to its adapter (i.e. `subscribers_for`-adjacent
/// machinery works).
async fn register_connection(events_tx: &mpsc::Sender<AdapterEvent>, connection: Connection) {
    events_tx
        .send(AdapterEvent::InboundConnection { connection })
        .await
        .unwrap();
    // Brief yield so the orchestrator's per-adapter event normalizer
    // processes the event and tracks the connection.
    tokio::time::sleep(Duration::from_millis(20)).await;
}

// ---------------------------------------------------------------- tests

#[tokio::test]
async fn fanout_frame_delivers_to_all_subscribers() {
    let orch = Orchestrator::new(Config::default());
    let (adapter, events_tx) = StubAdapter::new();
    orch.register(adapter.clone() as Arc<dyn ConnectionAdapter>)
        .unwrap();

    let sid = SessionId::new();
    let publisher_connid = ConnectionId::new();
    let strm_id = StreamId::new();
    let sub_a = ConnectionId::new();
    let sub_b = ConnectionId::new();
    let sub_c = ConnectionId::new();

    // Build stub MediaStreams for the three subscribers.
    let (stream_a, mut rx_a) = StubMediaStream::new(StreamKind::Audio);
    let (stream_b, mut rx_b) = StubMediaStream::new(StreamKind::Audio);
    let (stream_c, mut rx_c) = StubMediaStream::new(StreamKind::Audio);
    adapter.add_streams(sub_a.clone(), vec![stream_a]);
    adapter.add_streams(sub_b.clone(), vec![stream_b]);
    adapter.add_streams(sub_c.clone(), vec![stream_c]);

    // Register all three Connections via the adapter event bus so the
    // orchestrator's connections map can resolve them.
    register_connection(&events_tx, fake_inbound(sub_a.clone())).await;
    register_connection(&events_tx, fake_inbound(sub_b.clone())).await;
    register_connection(&events_tx, fake_inbound(sub_c.clone())).await;

    // Wire all three as subscribers of (sid, publisher, strm_id).
    orch.add_subscription(
        sid.clone(),
        sub_a,
        publisher_connid.clone(),
        strm_id.clone(),
    );
    orch.add_subscription(
        sid.clone(),
        sub_b,
        publisher_connid.clone(),
        strm_id.clone(),
    );
    orch.add_subscription(
        sid.clone(),
        sub_c,
        publisher_connid.clone(),
        strm_id.clone(),
    );

    // Fanout.
    let f = frame(StreamKind::Audio, b"hello-multi-party");
    let delivered = orch
        .fanout_frame(&sid, &publisher_connid, &strm_id, f.clone())
        .await;
    assert_eq!(delivered, 3, "expected all 3 subscribers to receive");

    // Every subscriber's frames_out side should have received the frame.
    for rx in [&mut rx_a, &mut rx_b, &mut rx_c] {
        let got = tokio::time::timeout(Duration::from_millis(200), rx.recv())
            .await
            .expect("frame arrives within deadline")
            .expect("channel still open");
        assert_eq!(&got.payload[..], b"hello-multi-party");
        assert_eq!(got.kind, StreamKind::Audio);
    }
}

#[tokio::test]
async fn fanout_frame_is_cross_session_isolated() {
    let orch = Orchestrator::new(Config::default());
    let (adapter, events_tx) = StubAdapter::new();
    orch.register(adapter.clone() as Arc<dyn ConnectionAdapter>)
        .unwrap();

    let sid_alpha = SessionId::new();
    let sid_beta = SessionId::new();
    let publisher_connid = ConnectionId::new();
    let strm_id = StreamId::new();
    let sub_alpha = ConnectionId::new();
    let sub_beta = ConnectionId::new();

    let (stream_alpha, mut rx_alpha) = StubMediaStream::new(StreamKind::Audio);
    let (stream_beta, mut rx_beta) = StubMediaStream::new(StreamKind::Audio);
    adapter.add_streams(sub_alpha.clone(), vec![stream_alpha]);
    adapter.add_streams(sub_beta.clone(), vec![stream_beta]);
    register_connection(&events_tx, fake_inbound(sub_alpha.clone())).await;
    register_connection(&events_tx, fake_inbound(sub_beta.clone())).await;

    // sub_alpha subscribes in sid_alpha only; sub_beta in sid_beta only.
    orch.add_subscription(
        sid_alpha.clone(),
        sub_alpha,
        publisher_connid.clone(),
        strm_id.clone(),
    );
    orch.add_subscription(
        sid_beta.clone(),
        sub_beta,
        publisher_connid.clone(),
        strm_id.clone(),
    );

    let delivered = orch
        .fanout_frame(
            &sid_alpha,
            &publisher_connid,
            &strm_id,
            frame(StreamKind::Audio, b"alpha-only"),
        )
        .await;
    assert_eq!(delivered, 1, "only sid_alpha subscriber should receive");

    // sub_alpha got it.
    let _ = tokio::time::timeout(Duration::from_millis(200), rx_alpha.recv())
        .await
        .expect("alpha subscriber receives")
        .unwrap();
    // sub_beta did not.
    assert!(
        tokio::time::timeout(Duration::from_millis(60), rx_beta.recv())
            .await
            .is_err(),
        "beta subscriber must NOT receive a frame fanned out in sid_alpha"
    );
}

#[tokio::test]
async fn fanout_frame_with_no_subscribers_returns_zero() {
    let orch = Orchestrator::new(Config::default());
    let delivered = orch
        .fanout_frame(
            &SessionId::new(),
            &ConnectionId::new(),
            &StreamId::new(),
            frame(StreamKind::Audio, b"into-the-void"),
        )
        .await;
    assert_eq!(delivered, 0);
}

#[tokio::test]
async fn fanout_frame_skips_subscribers_without_matching_stream_kind() {
    let orch = Orchestrator::new(Config::default());
    let (adapter, events_tx) = StubAdapter::new();
    orch.register(adapter.clone() as Arc<dyn ConnectionAdapter>)
        .unwrap();

    let sid = SessionId::new();
    let publisher_connid = ConnectionId::new();
    let strm_id = StreamId::new();
    let sub_with_audio = ConnectionId::new();
    let sub_video_only = ConnectionId::new();

    let (audio_stream, mut audio_rx) = StubMediaStream::new(StreamKind::Audio);
    let (video_stream, mut video_rx) = StubMediaStream::new(StreamKind::Video);
    adapter.add_streams(sub_with_audio.clone(), vec![audio_stream]);
    adapter.add_streams(sub_video_only.clone(), vec![video_stream]);
    register_connection(&events_tx, fake_inbound(sub_with_audio.clone())).await;
    register_connection(&events_tx, fake_inbound(sub_video_only.clone())).await;

    orch.add_subscription(
        sid.clone(),
        sub_with_audio,
        publisher_connid.clone(),
        strm_id.clone(),
    );
    orch.add_subscription(
        sid.clone(),
        sub_video_only,
        publisher_connid.clone(),
        strm_id.clone(),
    );

    let delivered = orch
        .fanout_frame(
            &sid,
            &publisher_connid,
            &strm_id,
            frame(StreamKind::Audio, b"audio-only-fanout"),
        )
        .await;
    assert_eq!(
        delivered, 1,
        "only the audio-having subscriber should receive an Audio frame"
    );
    let _ = tokio::time::timeout(Duration::from_millis(200), audio_rx.recv())
        .await
        .expect("audio sub got it")
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(60), video_rx.recv())
            .await
            .is_err(),
        "video-only subscriber must not receive an Audio frame"
    );
}

#[tokio::test]
async fn remove_subscription_stops_fanout() {
    let orch = Orchestrator::new(Config::default());
    let (adapter, events_tx) = StubAdapter::new();
    orch.register(adapter.clone() as Arc<dyn ConnectionAdapter>)
        .unwrap();

    let sid = SessionId::new();
    let publisher_connid = ConnectionId::new();
    let strm_id = StreamId::new();
    let sub = ConnectionId::new();

    let (stream, mut rx) = StubMediaStream::new(StreamKind::Audio);
    adapter.add_streams(sub.clone(), vec![stream]);
    register_connection(&events_tx, fake_inbound(sub.clone())).await;

    orch.add_subscription(
        sid.clone(),
        sub.clone(),
        publisher_connid.clone(),
        strm_id.clone(),
    );

    // First fanout — subscribed → delivers.
    assert_eq!(
        orch.fanout_frame(
            &sid,
            &publisher_connid,
            &strm_id,
            frame(StreamKind::Audio, b"frame-1"),
        )
        .await,
        1
    );
    let _ = tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .unwrap()
        .unwrap();

    // Unsubscribe.
    orch.remove_subscription(&sid, &sub, &publisher_connid, &strm_id);

    // Second fanout — no subscribers, no delivery.
    assert_eq!(
        orch.fanout_frame(
            &sid,
            &publisher_connid,
            &strm_id,
            frame(StreamKind::Audio, b"frame-2"),
        )
        .await,
        0
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(60), rx.recv())
            .await
            .is_err(),
        "unsubscribed connection must not receive further frames"
    );
}

#[tokio::test]
async fn authenticated_adapter_event_emits_connection_authenticated_event() {
    // A3 regression: the orchestrator must translate
    // `AdapterEvent::Authenticated` into a top-level
    // `Event::ConnectionAuthenticated` on its event bus so external
    // consumers (admission controllers, SIP-bridge routers) can react
    // to auth completion without subscribing to adapter internals.
    use rvoip_core::events::Event;
    use rvoip_core::identity::{AuthenticatedPrincipal, AuthenticationMethod, IdentityAssurance};

    let orch = Orchestrator::new(Config::default());
    let (adapter, events_tx) = StubAdapter::new();
    orch.register(adapter.clone() as Arc<dyn ConnectionAdapter>)
        .unwrap();
    let mut events = orch.subscribe_events();

    let connid = ConnectionId::new();
    let principal = AuthenticatedPrincipal {
        subject: "id_test_42".into(),
        tenant: Some("tenant-a".into()),
        scopes: vec!["calls:read".into()],
        issuer: Some("https://issuer.example".into()),
        expires_at: Some(chrono::Utc::now() + chrono::Duration::minutes(5)),
        method: AuthenticationMethod::Jwt,
        assurance: IdentityAssurance::Anonymous,
        trusted_network: None,
    };

    // Authentication is projected only for a tracked, publicly visible
    // route; untracked auth events are intentionally fail-closed.
    events_tx
        .send(AdapterEvent::InboundConnection {
            connection: fake_inbound(connid.clone()),
        })
        .await
        .expect("send inbound");
    assert!(matches!(
        tokio::time::timeout(Duration::from_millis(500), events.recv())
            .await
            .expect("inbound timeout")
            .expect("event bus closed"),
        Event::ConnectionInbound { connection_id, .. } if connection_id == connid
    ));

    // Adapter emits Authenticated for the tracked Connection.
    events_tx
        .send(AdapterEvent::PrincipalAuthenticated {
            connection_id: connid.clone(),
            participant_id: "part_alice".into(),
            principal: principal.clone(),
        })
        .await
        .expect("send");

    // Orchestrator should publish a typed ConnectionAuthenticated event
    // — not a generic Native passthrough.
    let event = loop {
        let ev = tokio::time::timeout(Duration::from_millis(500), events.recv())
            .await
            .expect("event timeout")
            .expect("event bus closed");
        // Skip any unrelated events from the orchestrator's
        // adapter-registration bookkeeping.
        if matches!(&ev, Event::ConnectionAuthenticated { .. }) {
            break ev;
        }
    };

    match event {
        Event::ConnectionAuthenticated {
            connection_id,
            identity_id,
            participant_id,
            assurance,
            ..
        } => {
            assert_eq!(connection_id, connid);
            assert_eq!(identity_id, "id_test_42");
            assert_eq!(participant_id, "part_alice");
            assert!(matches!(assurance, IdentityAssurance::Anonymous));
        }
        other => panic!("expected ConnectionAuthenticated, got {:?}", other),
    }

    let rich_event = loop {
        let ev = tokio::time::timeout(Duration::from_millis(500), events.recv())
            .await
            .expect("event timeout")
            .expect("event bus closed");
        if matches!(&ev, Event::ConnectionPrincipalAuthenticated { .. }) {
            break ev;
        }
    };
    match rich_event {
        Event::ConnectionPrincipalAuthenticated {
            connection_id,
            principal: event_principal,
            ..
        } => {
            assert_eq!(connection_id, connid);
            assert_eq!(event_principal.ownership_key(), principal.ownership_key());
            assert_eq!(
                orch.connection_principal(&connid)
                    .expect("principal retained on route")
                    .ownership_key(),
                principal.ownership_key()
            );
        }
        other => panic!("expected ConnectionPrincipalAuthenticated, got {other:?}"),
    }
}

#[tokio::test]
async fn ended_connection_clears_publisher_registry_rows() {
    // A2 regression: `Orchestrator::forget_connection` must mirror the
    // cleanup into `PublisherRegistry`. Without this, a publisher that
    // hangs up leaves `(sid, strm_id) -> connid` and
    // `(sid, participant) -> [strm_id]` rows pointing at a dead
    // Connection, so a later `from_participant` subscribe resolves to
    // a stale row.
    use rvoip_core::subscriptions::PublisherEntry;

    let orch = Orchestrator::new(Config::default());
    let (adapter, events_tx) = StubAdapter::new();
    orch.register(adapter.clone() as Arc<dyn ConnectionAdapter>)
        .unwrap();

    let sid = SessionId::new();
    let publisher_connid = ConnectionId::new();
    let other_publisher = ConnectionId::new();

    // Register the publishing Connection with the orchestrator so
    // `forget_connection` runs against a known entry.
    register_connection(&events_tx, fake_inbound(publisher_connid.clone())).await;

    let registry = orch.publisher_registry();
    registry.register(
        sid.clone(),
        "strm_audio".to_string(),
        PublisherEntry {
            connection: publisher_connid.clone(),
            participant: "alice".to_string(),
            kind: "audio".to_string(),
            codec: None,
        },
    );
    // A second publisher on a different Connection in the same Session
    // — must survive the cleanup, since only the ending connection's
    // rows should go.
    registry.register(
        sid.clone(),
        "strm_alt".to_string(),
        PublisherEntry {
            connection: other_publisher.clone(),
            participant: "bob".to_string(),
            kind: "audio".to_string(),
            codec: None,
        },
    );
    assert!(registry.entry(&sid, "strm_audio").is_some());

    // Trigger forget_connection by ending the publisher's Connection.
    events_tx
        .send(AdapterEvent::Ended {
            connection_id: publisher_connid.clone(),
            reason: EndReason::Normal,
        })
        .await
        .unwrap();
    // Yield so the orchestrator's normalizer processes the event.
    tokio::time::sleep(Duration::from_millis(20)).await;

    assert!(
        registry.entry(&sid, "strm_audio").is_none(),
        "publisher row for the ended Connection must be dropped"
    );
    assert!(
        registry.streams_for_participant(&sid, "alice").is_empty(),
        "the by_participant index must drop alongside the primary row"
    );
    // Bob's row is on a different Connection and must survive.
    assert!(
        registry.entry(&sid, "strm_alt").is_some(),
        "publisher rows for unrelated Connections must not be affected"
    );
}

#[tokio::test]
async fn steady_state_fanout_to_a_non_allocating_adapter_skips_the_adapter() {
    let orch = Orchestrator::new(Config::default());
    let (adapter, events_tx) = StubAdapter::new();
    orch.register(adapter.clone() as Arc<dyn ConnectionAdapter>)
        .unwrap();

    let sid = SessionId::new();
    let publisher = ConnectionId::new();
    let strm_id = StreamId::new();
    let mut receivers = Vec::new();
    for _ in 0..3 {
        let subscriber = ConnectionId::new();
        let (stream, rx) = StubMediaStream::new(StreamKind::Audio);
        adapter.add_streams(subscriber.clone(), vec![stream]);
        register_connection(&events_tx, fake_inbound(subscriber.clone())).await;
        orch.add_subscription(sid.clone(), subscriber, publisher.clone(), strm_id.clone());
        receivers.push(rx);
    }

    const FRAMES: usize = 10;
    for _ in 0..FRAMES {
        let delivered = orch
            .fanout_frame(&sid, &publisher, &strm_id, frame(StreamKind::Audio, b"x"))
            .await;
        assert_eq!(delivered, 3);
        for rx in &mut receivers {
            rx.recv().await.expect("frame");
        }
    }
    // The adapter is consulted once per subscriber route, on the first
    // frame; every later frame reuses the resolved stream.
    assert_eq!(adapter.allocate_calls.load(Ordering::Relaxed), 3);
    assert_eq!(adapter.streams_calls.load(Ordering::Relaxed), 3);
}

#[tokio::test]
async fn a_closed_fallback_stream_is_resolved_again() {
    let orch = Orchestrator::new(Config::default());
    let (adapter, events_tx) = StubAdapter::new();
    orch.register(adapter.clone() as Arc<dyn ConnectionAdapter>)
        .unwrap();

    let sid = SessionId::new();
    let publisher = ConnectionId::new();
    let strm_id = StreamId::new();
    let subscriber = ConnectionId::new();
    let (first, first_rx) = StubMediaStream::new(StreamKind::Audio);
    adapter.add_streams(subscriber.clone(), vec![first]);
    register_connection(&events_tx, fake_inbound(subscriber.clone())).await;
    orch.add_subscription(
        sid.clone(),
        subscriber.clone(),
        publisher.clone(),
        strm_id.clone(),
    );
    assert_eq!(
        orch.fanout_frame(&sid, &publisher, &strm_id, frame(StreamKind::Audio, b"a"))
            .await,
        1
    );

    // The subscriber's stream goes away and a new one replaces it.
    drop(first_rx);
    let (second, mut second_rx) = StubMediaStream::new(StreamKind::Audio);
    adapter.add_streams(subscriber.clone(), vec![second]);
    // The frame that finds the cached stream closed evicts it ...
    assert_eq!(
        orch.fanout_frame(&sid, &publisher, &strm_id, frame(StreamKind::Audio, b"b"))
            .await,
        0
    );
    // ... and the next one resolves the new stream.
    assert_eq!(
        orch.fanout_frame(&sid, &publisher, &strm_id, frame(StreamKind::Audio, b"c"))
            .await,
        1
    );
    assert_eq!(&second_rx.recv().await.expect("frame").payload[..], b"c");
}

#[tokio::test]
async fn layered_source_sends_each_subscriber_its_chosen_layer() {
    use rvoip_core::subscriptions::MediaLayer;

    let orch = Orchestrator::new(Config::default());
    let (adapter, events_tx) = StubAdapter::new();
    orch.register(adapter.clone() as Arc<dyn ConnectionAdapter>)
        .unwrap();

    let sid = SessionId::new();
    let publisher = ConnectionId::new();
    let source = StreamId::new();
    let low = StreamId::new();
    let high = StreamId::new();
    let subscribers = [
        ConnectionId::new(),
        ConnectionId::new(),
        ConnectionId::new(),
    ];
    register_connection(&events_tx, fake_inbound(publisher.clone())).await;
    let mut receivers = Vec::new();
    for subscriber in &subscribers {
        let (stream, rx) = StubMediaStream::new(StreamKind::Video);
        adapter.add_streams(subscriber.clone(), vec![stream]);
        register_connection(&events_tx, fake_inbound(subscriber.clone())).await;
        // Subscribing to any one layer subscribes to the source.
        orch.add_subscription(
            sid.clone(),
            subscriber.clone(),
            publisher.clone(),
            low.clone(),
        );
        receivers.push(rx);
    }
    orch.set_publisher_stream_layer(&sid, &publisher, &source, &low, MediaLayer::LOW)
        .expect("low layer");
    orch.set_publisher_stream_layer(&sid, &publisher, &source, &high, MediaLayer::HIGH)
        .expect("high layer");

    // Subscriber 0 makes no choice (highest), 1 asks for low, 2 asks for a
    // layer the source lacks and gets the closest lower one.
    orch.set_subscriber_layer(&subscribers[1], MediaLayer::LOW)
        .expect("choice");
    orch.set_subscriber_layer(&subscribers[2], MediaLayer::MEDIUM)
        .expect("choice");
    assert_eq!(orch.subscriber_layer(&subscribers[0]), None);
    assert_eq!(
        orch.subscriber_layer(&subscribers[2]),
        Some(MediaLayer::MEDIUM)
    );

    async fn expect(rx: &mut mpsc::Receiver<MediaFrame>, body: Option<&[u8]>) {
        let got = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await;
        match body {
            Some(body) => assert_eq!(&got.expect("frame").expect("open").payload[..], body),
            None => assert!(got.is_err(), "unexpected frame"),
        }
    }

    let delivered = orch
        .fanout_frame(&sid, &publisher, &high, frame(StreamKind::Video, b"high"))
        .await;
    assert_eq!(delivered, 1);
    let delivered = orch
        .fanout_frame(&sid, &publisher, &low, frame(StreamKind::Video, b"low"))
        .await;
    assert_eq!(delivered, 2);
    expect(&mut receivers[0], Some(b"high")).await;
    expect(&mut receivers[0], None).await;
    expect(&mut receivers[1], Some(b"low")).await;
    expect(&mut receivers[2], Some(b"low")).await;

    // Switching layers takes effect on the next frame.
    orch.set_subscriber_layer(&subscribers[0], MediaLayer::LOW)
        .expect("choice");
    orch.clear_subscriber_layer(&subscribers[1]);
    assert_eq!(
        orch.fanout_frame(&sid, &publisher, &high, frame(StreamKind::Video, b"high"))
            .await,
        1
    );
    assert_eq!(
        orch.fanout_frame(&sid, &publisher, &low, frame(StreamKind::Video, b"low"))
            .await,
        2
    );
    expect(&mut receivers[0], Some(b"low")).await;
    expect(&mut receivers[1], Some(b"high")).await;
    expect(&mut receivers[2], Some(b"low")).await;

    // Without layer registrations the Streams fan out as plain Streams:
    // only the subscribed one reaches subscribers, and to all of them.
    orch.clear_publisher_stream_layer(&sid, &publisher, &low);
    orch.clear_publisher_stream_layer(&sid, &publisher, &high);
    assert_eq!(
        orch.fanout_frame(&sid, &publisher, &high, frame(StreamKind::Video, b"high"))
            .await,
        0
    );
    assert_eq!(
        orch.fanout_frame(&sid, &publisher, &low, frame(StreamKind::Video, b"low"))
            .await,
        3
    );

    // Forgetting a subscriber also forgets its choice.
    orch.drop_connection_subscriptions(&subscribers[0]);
    assert_eq!(orch.subscriber_layer(&subscribers[0]), None);
}

#[tokio::test]
async fn ending_the_layer_named_as_source_keeps_viewers_on_the_other_layers() {
    use rvoip_core::subscriptions::MediaLayer;

    let orch = Orchestrator::new(Config::default());
    let (adapter, events_tx) = StubAdapter::new();
    orch.register(adapter.clone() as Arc<dyn ConnectionAdapter>)
        .unwrap();
    let sid = SessionId::new();
    let publisher = ConnectionId::new();
    register_connection(&events_tx, fake_inbound(publisher.clone())).await;
    let low = StreamId::new();
    let high = StreamId::new();
    // Viewer 0 subscribed to the high layer, viewer 1 to the low one; the
    // source is named after the high layer.
    let viewers = [ConnectionId::new(), ConnectionId::new()];
    let mut receivers = Vec::new();
    for (viewer, layer_stream) in viewers.iter().zip([&high, &low]) {
        let (stream, rx) = StubMediaStream::new(StreamKind::Video);
        adapter.add_streams(viewer.clone(), vec![stream]);
        register_connection(&events_tx, fake_inbound(viewer.clone())).await;
        orch.add_subscription(
            sid.clone(),
            viewer.clone(),
            publisher.clone(),
            layer_stream.clone(),
        );
        orch.set_subscriber_layer(viewer, MediaLayer::HIGH)
            .expect("choice");
        receivers.push(rx);
    }
    orch.set_publisher_stream_layer(&sid, &publisher, &high, &low, MediaLayer::LOW)
        .expect("low layer");
    orch.set_publisher_stream_layer(&sid, &publisher, &high, &high, MediaLayer::HIGH)
        .expect("high layer");
    assert_eq!(
        orch.fanout_frame(&sid, &publisher, &high, frame(StreamKind::Video, b"high"))
            .await,
        2
    );
    let resolved = adapter.allocate_calls.load(Ordering::Relaxed);
    assert_eq!(resolved, 2);

    // The high layer ends; low goes on and is now the best layer.
    orch.drop_publisher_stream_subscriptions(&sid, &publisher, &high);
    assert_eq!(
        orch.fanout_frame(&sid, &publisher, &low, frame(StreamKind::Video, b"low"))
            .await,
        2,
        "both viewers stay with the source"
    );
    for rx in &mut receivers {
        assert_eq!(&rx.recv().await.expect("high").payload[..], b"high");
        assert_eq!(&rx.recv().await.expect("low").payload[..], b"low");
    }
    // Neither viewer needed a new subscriber-side stream.
    assert_eq!(adapter.allocate_calls.load(Ordering::Relaxed), resolved);

    // The last layer ends: the source and its viewers' routes go.
    orch.drop_publisher_stream_subscriptions(&sid, &publisher, &low);
    assert_eq!(
        orch.fanout_frame(&sid, &publisher, &low, frame(StreamKind::Video, b"low"))
            .await,
        0
    );
    assert!(orch.subscribers_for(&sid, &publisher, &high).is_empty());
    assert!(orch.subscribers_for(&sid, &publisher, &low).is_empty());
}

#[tokio::test]
async fn layer_settings_for_a_connection_that_is_gone_are_refused() {
    use rvoip_core::subscriptions::MediaLayer;

    let orch = Orchestrator::new(Config::default());
    let gone = ConnectionId::new();
    let stream = StreamId::new();
    assert!(matches!(
        orch.set_subscriber_layer(&gone, MediaLayer::LOW),
        Err(RvoipError::ConnectionNotFound(_))
    ));
    assert_eq!(orch.subscriber_layer(&gone), None);
    assert!(matches!(
        orch.set_publisher_stream_layer(
            &SessionId::new(),
            &gone,
            &stream,
            &stream,
            MediaLayer::LOW
        ),
        Err(RvoipError::ConnectionNotFound(_))
    ));
}

#[tokio::test]
async fn remove_subscription_releases_the_cached_subscriber_stream() {
    let orch = Orchestrator::new(Config::default());
    let (adapter, events_tx) = StubAdapter::new();
    orch.register(adapter.clone() as Arc<dyn ConnectionAdapter>)
        .unwrap();
    let sid = SessionId::new();
    let publisher = ConnectionId::new();
    let strm_id = StreamId::new();
    let sub = ConnectionId::new();
    let (stream, _rx) = StubMediaStream::new(StreamKind::Audio);
    adapter.add_streams(sub.clone(), vec![stream]);
    register_connection(&events_tx, fake_inbound(sub.clone())).await;

    orch.add_subscription(sid.clone(), sub.clone(), publisher.clone(), strm_id.clone());
    orch.fanout_frame(&sid, &publisher, &strm_id, frame(StreamKind::Audio, b"1"))
        .await;
    assert_eq!(adapter.allocate_calls.load(Ordering::Relaxed), 1);

    // Unsubscribing releases the cached stream, so subscribing again
    // resolves a fresh one.
    orch.remove_subscription(&sid, &sub, &publisher, &strm_id);
    orch.add_subscription(sid.clone(), sub.clone(), publisher.clone(), strm_id.clone());
    orch.fanout_frame(&sid, &publisher, &strm_id, frame(StreamKind::Audio, b"2"))
        .await;
    assert_eq!(adapter.allocate_calls.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn unsubscribing_one_layer_keeps_the_stream_while_another_is_followed() {
    use rvoip_core::subscriptions::MediaLayer;

    let orch = Orchestrator::new(Config::default());
    let (adapter, events_tx) = StubAdapter::new();
    orch.register(adapter.clone() as Arc<dyn ConnectionAdapter>)
        .unwrap();
    let sid = SessionId::new();
    let publisher = ConnectionId::new();
    register_connection(&events_tx, fake_inbound(publisher.clone())).await;
    let low = StreamId::new();
    let high = StreamId::new();
    let viewer = ConnectionId::new();
    let (stream, mut rx) = StubMediaStream::new(StreamKind::Video);
    adapter.add_streams(viewer.clone(), vec![stream]);
    register_connection(&events_tx, fake_inbound(viewer.clone())).await;
    for layer_stream in [&low, &high] {
        orch.add_subscription(
            sid.clone(),
            viewer.clone(),
            publisher.clone(),
            layer_stream.clone(),
        );
    }
    orch.set_publisher_stream_layer(&sid, &publisher, &high, &low, MediaLayer::LOW)
        .expect("low layer");
    orch.set_publisher_stream_layer(&sid, &publisher, &high, &high, MediaLayer::HIGH)
        .expect("high layer");
    orch.set_subscriber_layer(&viewer, MediaLayer::LOW)
        .expect("choice");
    orch.fanout_frame(&sid, &publisher, &low, frame(StreamKind::Video, b"a"))
        .await;
    assert_eq!(adapter.allocate_calls.load(Ordering::Relaxed), 1);

    // Still following low: the source-keyed stream stays.
    orch.remove_subscription(&sid, &viewer, &publisher, &high);
    orch.fanout_frame(&sid, &publisher, &low, frame(StreamKind::Video, b"b"))
        .await;
    assert_eq!(adapter.allocate_calls.load(Ordering::Relaxed), 1);
    assert_eq!(&rx.recv().await.unwrap().payload[..], b"a");
    assert_eq!(&rx.recv().await.unwrap().payload[..], b"b");

    // Following nothing: the stream is released and no frame arrives.
    orch.remove_subscription(&sid, &viewer, &publisher, &low);
    assert_eq!(
        orch.fanout_frame(&sid, &publisher, &low, frame(StreamKind::Video, b"c"))
            .await,
        0
    );
    orch.add_subscription(sid.clone(), viewer.clone(), publisher.clone(), low.clone());
    orch.fanout_frame(&sid, &publisher, &low, frame(StreamKind::Video, b"d"))
        .await;
    assert_eq!(adapter.allocate_calls.load(Ordering::Relaxed), 2);
}
