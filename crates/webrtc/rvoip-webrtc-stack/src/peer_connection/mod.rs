//! Async peer connection wrapper

pub(crate) mod driver;
pub(crate) mod ice_gatherer;

mod turn;
pub use turn::TurnOptions;

use log::error;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Instant;

use crate::data_channel::{DataChannel, DataChannelEvent, DataChannelImpl};
use crate::media_stream::{track_local::TrackLocal, track_remote::TrackRemote};
use crate::rtp_transceiver::{RtpReceiver, RtpSender, RtpTransceiver, RtpTransceiverImpl};
use crate::runtime::{JoinHandle, Runtime, default_runtime};
use crate::runtime::{Mutex, Sender, channel};

use driver::{
    DATA_CHANNEL_EVENT_CHANNEL_CAPACITY, PEER_CONNECTION_DRIVER_EVENT_CHANNEL_CAPACITY,
    PeerConnectionDriver,
};
use ice_gatherer::RTCIceGatherOptions;
use ice_gatherer::RTCIceGatherer;

use rtc::data_channel::{RTCDataChannelId, RTCDataChannelInit};
use rtc::peer_connection::RTCPeerConnectionBuilder;
use rtc::peer_connection::configuration::{RTCAnswerOptions, RTCOfferOptions};
use rtc::rtp_transceiver::rtp_sender::RtpCodecKind;
use rtc::rtp_transceiver::{RTCRtpTransceiverId, RTCRtpTransceiverInit};
use rtc::sansio::Protocol;
use rtc::shared::error::{Error, Result};
use rtc::statistics::StatsSelector;
use rtc::statistics::report::RTCStatsReport;

use crate::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
use crate::media_stream::track_remote::TrackRemoteEvent;
use crate::peer_connection::driver::PeerConnectionDriverEvent;
use crate::rtp_transceiver::rtp_sender::RtpSenderImpl;
pub use rtc::interceptor::{Interceptor, NoopInterceptor, Registry};
use rtc::media_stream::MediaStreamTrackId;
pub use rtc::peer_connection::{
    RTCPeerConnection,
    certificate::RTCCertificate,
    configuration::{
        RTCBundlePolicy, RTCConfiguration, RTCConfigurationBuilder, RTCIceServer,
        RTCIceTransportPolicy, RTCRtcpMuxPolicy,
        interceptor_registry::*,
        media_engine::MediaEngine,
        setting_engine::{SettingEngine, SettingEngineBuilder},
    },
    event::{
        RTCDataChannelEvent, RTCPeerConnectionEvent, RTCPeerConnectionIceErrorEvent,
        RTCPeerConnectionIceEvent, RTCTrackEvent,
    },
    sdp::{RTCSdpType, RTCSessionDescription},
    state::{
        RTCIceConnectionState, RTCIceGatheringState, RTCPeerConnectionState, RTCSignalingState,
    },
    transport::{RTCIceCandidate, RTCIceCandidateInit, RTCIceCandidateType, RTCIceProtocol},
};

const INVALID_UDP_PORT_RANGE: &str = "invalid-udp-port-range";
const UDP_PORT_RANGE_EXHAUSTED: &str = "udp-port-range-exhausted";

fn bind_udp_from_range(bind_ip: IpAddr, port_start: u16, port_end: u16) -> Result<UdpSocket> {
    if port_start == 0 || port_start > port_end {
        return Err(Error::OtherPeerConnectionErr(INVALID_UDP_PORT_RANGE.into()));
    }
    for port in port_start..=port_end {
        match UdpSocket::bind(SocketAddr::new(bind_ip, port)) {
            Ok(socket) => return Ok(socket),
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(Error::OtherPeerConnectionErr(
        UDP_PORT_RANGE_EXHAUSTED.into(),
    ))
}

fn advertised_udp_addrs(
    socket_addrs: &[SocketAddr],
    advertised_ip: Option<IpAddr>,
) -> Result<(Vec<SocketAddr>, HashMap<SocketAddr, SocketAddr>)> {
    let Some(advertised_ip) = advertised_ip else {
        return Ok((socket_addrs.to_vec(), HashMap::new()));
    };
    if socket_addrs.len() != 1 {
        return Err(Error::OtherPeerConnectionErr(
            "one-to-one-nat-requires-one-udp-socket".into(),
        ));
    }
    let socket_addr = socket_addrs[0];
    if socket_addr.is_ipv4() != advertised_ip.is_ipv4() {
        return Err(Error::OtherPeerConnectionErr(
            "one-to-one-nat-address-family-mismatch".into(),
        ));
    }
    let advertised_addr = SocketAddr::new(advertised_ip, socket_addr.port());
    Ok((
        vec![advertised_addr],
        HashMap::from([(advertised_addr, socket_addr)]),
    ))
}

/// Trait for handling peer connection events asynchronously
///
/// This trait defines callbacks that are invoked when various WebRTC events occur.
/// All methods are async and have default no-op implementations.
///
/// # Example
///
/// ```no_run
/// use webrtc::peer_connection::{PeerConnectionEventHandler, RTCPeerConnectionIceEvent};
///
/// #[derive(Clone)]
/// struct MyHandler;
///
/// #[async_trait::async_trait]
/// impl PeerConnectionEventHandler for MyHandler {
///     async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
///         println!("New ICE candidate: {:?}", event.candidate);
///         // Send to remote peer via signaling
///     }
/// }
/// ```
#[async_trait::async_trait]
pub trait PeerConnectionEventHandler: Send + Sync + 'static {
    /// Called when negotiation is needed
    async fn on_negotiation_needed(&self) {}

    /// Called when a new ICE candidate is available
    async fn on_ice_candidate(&self, _event: RTCPeerConnectionIceEvent) {}

    /// Called when an ICE candidate error occurs
    async fn on_ice_candidate_error(&self, _event: RTCPeerConnectionIceErrorEvent) {}

    /// Called when the signaling state changes
    async fn on_signaling_state_change(&self, _state: RTCSignalingState) {}

    /// Called when the ICE connection state changes
    async fn on_ice_connection_state_change(&self, _state: RTCIceConnectionState) {}

    /// Called when the ICE gathering state changes
    async fn on_ice_gathering_state_change(&self, _state: RTCIceGatheringState) {}

    /// Called when the peer connection state changes
    async fn on_connection_state_change(&self, _state: RTCPeerConnectionState) {}

    /// Called when a remote peer creates a data channel
    async fn on_data_channel(&self, _data_channel: Arc<dyn DataChannel>) {}

    /// Called when a remote track is received
    async fn on_track(&self, _track: Arc<dyn TrackRemote>) {}
}

pub struct PeerConnectionBuilder<A: ToSocketAddrs> {
    builder: RTCPeerConnectionBuilder,
    runtime: Option<Arc<dyn Runtime>>,
    handler: Option<Arc<dyn PeerConnectionEventHandler>>,
    udp_addrs: Vec<A>,
    tcp_addrs: Vec<A>,
    udp_advertised_ip: Option<IpAddr>,
    allocated_udp_sockets: Option<Arc<AtomicUsize>>,
    turn_options: TurnOptions,
}

struct UdpSocketDriverOptions {
    advertised_ip: Option<IpAddr>,
    allocated_sockets: Option<Arc<AtomicUsize>>,
    turn_options: TurnOptions,
    port_range: Option<(IpAddr, u16, u16)>,
}

impl<A: ToSocketAddrs> Default for PeerConnectionBuilder<A> {
    fn default() -> Self {
        Self {
            builder: RTCPeerConnectionBuilder::new(),
            runtime: None,
            handler: None,
            udp_addrs: vec![],
            tcp_addrs: vec![],
            udp_advertised_ip: None,
            allocated_udp_sockets: None,
            turn_options: TurnOptions::default(),
        }
    }
}

impl<A: ToSocketAddrs> PeerConnectionBuilder<A> {
    pub fn new() -> Self {
        Self::default()
    }
}

impl<A: ToSocketAddrs> PeerConnectionBuilder<A> {
    pub fn with_configuration(mut self, configuration: RTCConfiguration) -> Self {
        self.builder = self.builder.with_configuration(configuration);
        self
    }

    pub fn with_media_engine(mut self, media_engine: MediaEngine) -> Self {
        self.builder = self.builder.with_media_engine(media_engine);
        self
    }

    pub fn with_setting_engine(mut self, setting_engine: SettingEngine) -> Self {
        self.builder = self.builder.with_setting_engine(setting_engine);
        self
    }

    pub fn with_interceptor_registry(mut self, interceptor_registry: Registry) -> Self {
        self.builder = self.builder.with_interceptor_registry(interceptor_registry);
        self
    }

    pub fn with_runtime(mut self, runtime: Arc<dyn Runtime>) -> Self {
        self.runtime = Some(runtime);
        self
    }

    pub fn with_handler(mut self, handler: Arc<dyn PeerConnectionEventHandler>) -> Self {
        self.handler = Some(handler);
        self
    }

    pub fn with_udp_addrs(mut self, udp_addrs: Vec<A>) -> Self {
        self.udp_addrs = udp_addrs;
        self
    }

    /// Count UDP sockets for as long as their peer-connection driver owns
    /// them. The counter is decremented when that driver exits or is aborted.
    pub fn with_allocated_udp_socket_counter(mut self, counter: Arc<AtomicUsize>) -> Self {
        self.allocated_udp_sockets = Some(counter);
        self
    }

    /// Advertise this 1:1-NAT address while retaining the actual bound UDP
    /// socket for reads and writes. The sans-I/O ICE driver must translate
    /// both directions because its candidate address is also its routing key.
    pub fn with_udp_advertised_ip(mut self, advertised_ip: IpAddr) -> Self {
        self.udp_advertised_ip = Some(advertised_ip);
        self
    }

    /// Configure bounded TURN allocation and cleanup.
    pub fn with_turn_options(mut self, options: TurnOptions) -> Self {
        self.turn_options = options;
        self
    }

    pub fn with_tcp_addrs(mut self, tcp_addrs: Vec<A>) -> Self {
        self.tcp_addrs = tcp_addrs;
        self
    }

    pub async fn build(self) -> Result<impl PeerConnection> {
        let runtime = if let Some(runtime) = self.runtime {
            runtime
        } else {
            default_runtime().ok_or_else(|| std::io::Error::other("no async runtime found"))?
        };

        let core = self.builder.build(Instant::now())?;
        let configuration = core.get_configuration();

        let opts = RTCIceGatherOptions {
            ice_servers: configuration.ice_servers().to_vec(),
            ice_gather_policy: configuration.ice_transport_policy(),
        };

        PeerConnectionImpl::new(
            core,
            runtime,
            self.handler
                .ok_or_else(|| std::io::Error::other("no event handler found"))?,
            opts,
            self.udp_addrs,
            self.tcp_addrs,
            UdpSocketDriverOptions {
                advertised_ip: self.udp_advertised_ip,
                allocated_sockets: self.allocated_udp_sockets,
                turn_options: self.turn_options,
                port_range: None,
            },
        )
        .await
    }

    /// Build with exactly one atomically allocated UDP socket from an
    /// inclusive deployment-controlled range. The ordinary `build` path is
    /// deliberately unchanged for compatibility-sensitive media timing.
    pub async fn build_with_udp_port_range(
        self,
        bind_ip: IpAddr,
        port_start: u16,
        port_end: u16,
    ) -> Result<impl PeerConnection> {
        let socket = bind_udp_from_range(bind_ip, port_start, port_end)?;
        let runtime = if let Some(runtime) = self.runtime {
            runtime
        } else {
            default_runtime().ok_or_else(|| std::io::Error::other("no async runtime found"))?
        };
        let core = self.builder.build(Instant::now())?;
        let configuration = core.get_configuration();
        let opts = RTCIceGatherOptions {
            ice_servers: configuration.ice_servers().to_vec(),
            ice_gather_policy: configuration.ice_transport_policy(),
        };
        PeerConnectionImpl::new_with_udp_socket(
            core,
            runtime,
            self.handler
                .ok_or_else(|| std::io::Error::other("no event handler found"))?,
            opts,
            socket,
            self.tcp_addrs,
            UdpSocketDriverOptions {
                advertised_ip: self.udp_advertised_ip,
                allocated_sockets: self.allocated_udp_sockets,
                turn_options: self.turn_options,
                port_range: Some((bind_ip, port_start, port_end)),
            },
        )
        .await
    }
}

/// Object-safe trait exposing all public PeerConnection operations.
///
/// `PeerConnectionBuilder::build()` returns `Arc<dyn PeerConnection>`, hiding the
/// generic interceptor type so callers can store and share connections easily.
///
/// # Example
///
/// ```no_run
/// use webrtc::peer_connection::{RTCConfigurationBuilder, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler};
/// use std::sync::Arc;
///
/// #[derive(Clone)]
/// struct MyHandler;
/// #[async_trait::async_trait]
/// impl PeerConnectionEventHandler for MyHandler {}
///
/// # async fn example() -> webrtc::error::Result<()> {
/// let pc = PeerConnectionBuilder::new()
///     .with_handler(Arc::new(MyHandler))
///     .with_udp_addrs(vec!["127.0.0.1:0"])
///     .build()
///     .await?;
///
/// let offer = pc.create_offer(None).await?;
/// # Ok(())
/// # }
/// ```
#[async_trait::async_trait]
pub trait PeerConnection: Send + Sync + 'static {
    /// Close the peer connection
    async fn close(&self) -> Result<()>;
    /// Create an SDP offer
    async fn create_offer(&self, options: Option<RTCOfferOptions>)
    -> Result<RTCSessionDescription>;
    /// Create an SDP answer
    async fn create_answer(
        &self,
        options: Option<RTCAnswerOptions>,
    ) -> Result<RTCSessionDescription>;
    /// Set the local description
    async fn set_local_description(&self, desc: RTCSessionDescription) -> Result<()>;
    /// Get the local description
    async fn local_description(&self) -> Option<RTCSessionDescription>;
    /// Get current local description
    async fn current_local_description(&self) -> Option<RTCSessionDescription>;
    /// Get pending local description
    async fn pending_local_description(&self) -> Option<RTCSessionDescription>;
    /// Returns whether the remote peer supports trickle ICE.
    async fn can_trickle_ice_candidates(&self) -> Option<bool>;
    /// Set the remote description
    async fn set_remote_description(&self, desc: RTCSessionDescription) -> Result<()>;
    /// Get the remote description
    async fn remote_description(&self) -> Option<RTCSessionDescription>;
    /// Get current remote description
    async fn current_remote_description(&self) -> Option<RTCSessionDescription>;
    /// Get pending remote description
    async fn pending_remote_description(&self) -> Option<RTCSessionDescription>;
    /// Add a remote ICE candidate
    async fn add_ice_candidate(&self, candidate: RTCIceCandidateInit) -> Result<()>;
    /// Trigger an ICE restart
    async fn restart_ice(&self) -> Result<()>;
    /// Get the current configuration
    async fn get_configuration(&self) -> RTCConfiguration;
    /// Update the configuration
    async fn set_configuration(&self, configuration: RTCConfiguration) -> Result<()>;
    /// Create a data channel
    async fn create_data_channel(
        &self,
        label: &str,
        options: Option<RTCDataChannelInit>,
    ) -> Result<Arc<dyn DataChannel>>;
    /// Get the list of rtp sender
    async fn get_senders(&self) -> Vec<Arc<dyn RtpSender>>;
    /// Get the list of rtp receiver
    async fn get_receivers(&self) -> Vec<Arc<dyn RtpReceiver>>;
    /// Get the list of rtp transceiver
    async fn get_transceivers(&self) -> Vec<Arc<dyn RtpTransceiver>>;
    /// Add a Track to the PeerConnection
    async fn add_track(&self, track: Arc<dyn TrackLocal>) -> Result<Arc<dyn RtpSender>>;
    /// Remove a Track from the PeerConnection
    async fn remove_track(&self, sender: &Arc<dyn RtpSender>) -> Result<()>;
    /// Create a new RtpTransceiver(SendRecv or SendOnly) and add it to the set of transceivers
    async fn add_transceiver_from_track(
        &self,
        track: Arc<dyn TrackLocal>,
        init: Option<RTCRtpTransceiverInit>,
    ) -> Result<Arc<dyn RtpTransceiver>>;
    /// Create a new RtpTransceiver and adds it to the set of transceivers
    async fn add_transceiver_from_kind(
        &self,
        kind: RtpCodecKind,
        init: Option<RTCRtpTransceiverInit>,
    ) -> Result<Arc<dyn RtpTransceiver>>;
    /// Get a snapshot of accumulated statistics.
    async fn get_stats(&self, now: Instant, selector: StatsSelector) -> RTCStatsReport;
}

/// Concrete async peer connection implementation (generic over interceptor type).
///
/// Not exposed directly — obtained as `Arc<dyn PeerConnection>` from `PeerConnectionBuilder::build()`.
pub(crate) struct PeerConnectionImpl {
    inner: Arc<PeerConnectionRef>,
    /// RTP transceivers, shared with the driver
    rtp_transceivers: SharedRtpTransceivers,
    driver_handle: Mutex<Option<JoinHandle>>,
    turn_lease: turn::TurnLease,
}

/// The transceivers of one peer connection, shared by [`PeerConnectionImpl`] and its driver.
pub(crate) type SharedRtpTransceivers =
    Arc<Mutex<HashMap<RTCRtpTransceiverId, Arc<RtpTransceiverImpl>>>>;

/// The state every transceiver, sender, receiver and data channel of a peer connection holds an
/// `Arc` to.
///
/// It must not own any of them, nor the application's event handler, which may keep them: that
/// would be a reference cycle, and a closed peer connection would never be freed.
pub(crate) struct PeerConnectionRef {
    /// The sans-I/O peer connection core
    pub(crate) core: Mutex<RTCPeerConnection>,
    /// Runtime for async operations
    pub(crate) runtime: Arc<dyn Runtime>,
    /// Unified channel for all outgoing driver events
    pub(crate) driver_event_tx: Sender<PeerConnectionDriverEvent>,
    /// Channels for incoming data channel events
    pub(crate) data_channel_events_tx: Mutex<HashMap<RTCDataChannelId, Sender<DataChannelEvent>>>,
    /// Channels for incoming track remote events
    #[allow(clippy::type_complexity)]
    pub(crate) track_remote_events_tx:
        Mutex<HashMap<MediaStreamTrackId, (Sender<TrackRemoteEvent>, Arc<dyn TrackRemote>)>>,
}

impl PeerConnectionImpl {
    /// Create a new peer connection with a custom runtime
    async fn new<A: ToSocketAddrs>(
        core: RTCPeerConnection,
        runtime: Arc<dyn Runtime>,
        handler: Arc<dyn PeerConnectionEventHandler>,
        opts: RTCIceGatherOptions,
        udp_addrs: Vec<A>,
        _tcp_addrs: Vec<A>,
        udp_options: UdpSocketDriverOptions,
    ) -> Result<Self> {
        let mut local_addrs = vec![];
        let mut async_udp_sockets = HashMap::new();
        for addr in udp_addrs {
            let socket = std::net::UdpSocket::bind(addr)?;
            socket.set_nonblocking(true)?;
            let local_addr = socket.local_addr()?;
            let async_udp_socket = runtime.wrap_udp_socket(socket)?;
            if async_udp_sockets
                .insert(local_addr, async_udp_socket)
                .is_none()
            {
                local_addrs.push(local_addr);
            }
        }

        let turn_lease =
            turn::allocate(&opts, &udp_options, &runtime, &mut async_udp_sockets).await?;
        let (driver_event_tx, driver_event_rx) =
            channel(PEER_CONNECTION_DRIVER_EVENT_CHANNEL_CAPACITY);
        let peer_connection = Self {
            inner: Arc::new(PeerConnectionRef {
                core: Mutex::new(core),
                runtime: runtime.clone(),
                data_channel_events_tx: Mutex::new(HashMap::new()),
                track_remote_events_tx: Mutex::new(HashMap::new()),
                driver_event_tx,
            }),
            rtp_transceivers: Arc::new(Mutex::new(HashMap::new())),
            driver_handle: Mutex::new(None),
            turn_lease,
        };

        let (host_candidate_addrs, advertised_to_socket) =
            advertised_udp_addrs(&local_addrs, udp_options.advertised_ip)?;
        let mut ice_gatherer = RTCIceGatherer::new(local_addrs, host_candidate_addrs, opts);
        ice_gatherer.relay_candidate = peer_connection.turn_lease.candidate();
        let socket_count = async_udp_sockets.len();
        let mut driver = PeerConnectionDriver::new(
            peer_connection.inner.clone(),
            handler,
            peer_connection.rtp_transceivers.clone(),
            ice_gatherer,
            async_udp_sockets,
            advertised_to_socket,
        )
        .await?;
        let socket_ownership = udp_options
            .allocated_sockets
            .map(|counter| AllocatedUdpSocketGuard::new(counter, socket_count));
        let driver_handle = runtime.spawn(Box::pin(async move {
            let _socket_ownership = socket_ownership;
            if let Err(e) = driver.event_loop(driver_event_rx).await {
                error!("I/O error: {}", e);
            }
        }));
        *peer_connection.driver_handle.lock().await = Some(driver_handle);

        Ok(peer_connection)
    }

    async fn new_with_udp_socket<A: ToSocketAddrs>(
        core: RTCPeerConnection,
        runtime: Arc<dyn Runtime>,
        handler: Arc<dyn PeerConnectionEventHandler>,
        opts: RTCIceGatherOptions,
        socket: UdpSocket,
        _tcp_addrs: Vec<A>,
        udp_options: UdpSocketDriverOptions,
    ) -> Result<Self> {
        socket.set_nonblocking(true)?;
        let local_addr = socket.local_addr()?;
        let async_udp_socket = runtime.wrap_udp_socket(socket)?;
        let local_addrs = vec![local_addr];
        let mut async_udp_sockets = HashMap::from([(local_addr, async_udp_socket)]);

        let turn_lease =
            turn::allocate(&opts, &udp_options, &runtime, &mut async_udp_sockets).await?;
        let (driver_event_tx, driver_event_rx) =
            channel(PEER_CONNECTION_DRIVER_EVENT_CHANNEL_CAPACITY);
        let peer_connection = Self {
            inner: Arc::new(PeerConnectionRef {
                core: Mutex::new(core),
                runtime: runtime.clone(),
                data_channel_events_tx: Mutex::new(HashMap::new()),
                track_remote_events_tx: Mutex::new(HashMap::new()),
                driver_event_tx,
            }),
            rtp_transceivers: Arc::new(Mutex::new(HashMap::new())),
            driver_handle: Mutex::new(None),
            turn_lease,
        };
        let (host_candidate_addrs, advertised_to_socket) =
            advertised_udp_addrs(&local_addrs, udp_options.advertised_ip)?;
        let mut ice_gatherer = RTCIceGatherer::new(local_addrs, host_candidate_addrs, opts);
        ice_gatherer.relay_candidate = peer_connection.turn_lease.candidate();
        let socket_count = async_udp_sockets.len();
        let mut driver = PeerConnectionDriver::new(
            peer_connection.inner.clone(),
            handler,
            peer_connection.rtp_transceivers.clone(),
            ice_gatherer,
            async_udp_sockets,
            advertised_to_socket,
        )
        .await?;
        let socket_ownership = udp_options
            .allocated_sockets
            .map(|counter| AllocatedUdpSocketGuard::new(counter, socket_count));
        let driver_handle = runtime.spawn(Box::pin(async move {
            let _socket_ownership = socket_ownership;
            if let Err(e) = driver.event_loop(driver_event_rx).await {
                error!("I/O error: {}", e);
            }
        }));
        *peer_connection.driver_handle.lock().await = Some(driver_handle);
        Ok(peer_connection)
    }
}

struct AllocatedUdpSocketGuard {
    counter: Arc<AtomicUsize>,
    count: usize,
}

impl AllocatedUdpSocketGuard {
    fn new(counter: Arc<AtomicUsize>, count: usize) -> Self {
        counter.fetch_add(count, Ordering::AcqRel);
        Self { counter, count }
    }
}

impl Drop for AllocatedUdpSocketGuard {
    fn drop(&mut self) {
        let previous = self.counter.fetch_sub(self.count, Ordering::AcqRel);
        debug_assert!(
            previous >= self.count,
            "allocated UDP socket counter underflow"
        );
    }
}

#[async_trait::async_trait]
impl PeerConnection for PeerConnectionImpl {
    async fn close(&self) -> Result<()> {
        let result = self.inner.core.lock().await.close();
        let _ = self
            .inner
            .driver_event_tx
            .try_send(PeerConnectionDriverEvent::Close);
        if let Some(handle) = self.driver_handle.lock().await.take() {
            handle.abort();
        }
        self.turn_lease.close().await;
        result
    }

    async fn create_offer(
        &self,
        options: Option<RTCOfferOptions>,
    ) -> Result<RTCSessionDescription> {
        let mut core = self.inner.core.lock().await;
        core.create_offer(options)
    }

    async fn create_answer(
        &self,
        options: Option<RTCAnswerOptions>,
    ) -> Result<RTCSessionDescription> {
        let mut core = self.inner.core.lock().await;
        core.create_answer(options)
    }

    async fn set_local_description(&self, desc: RTCSessionDescription) -> Result<()> {
        {
            let mut core = self.inner.core.lock().await;
            core.set_local_description(Instant::now(), desc)?;
        }

        // Wake the driver with MessageInner::IceGathering. Without this
        // notify the driver would sleep until its previous (possibly 1-day default)
        // timer expired and never send STUN binding requests.
        self.inner
            .driver_event_tx
            .send(PeerConnectionDriverEvent::IceGathering)
            .await
            .map_err(|e| Error::Other(format!("{:?}", e)))
    }

    async fn local_description(&self) -> Option<RTCSessionDescription> {
        let core = self.inner.core.lock().await;
        core.local_description()
    }

    async fn current_local_description(&self) -> Option<RTCSessionDescription> {
        let core = self.inner.core.lock().await;
        core.current_local_description()
    }

    async fn pending_local_description(&self) -> Option<RTCSessionDescription> {
        let core = self.inner.core.lock().await;
        core.pending_local_description()
    }

    async fn can_trickle_ice_candidates(&self) -> Option<bool> {
        let core = self.inner.core.lock().await;
        core.can_trickle_ice_candidates()
    }

    async fn set_remote_description(&self, desc: RTCSessionDescription) -> Result<()> {
        {
            let mut core = self.inner.core.lock().await;
            core.set_remote_description(Instant::now(), desc)?;
        }
        // Wake the driver so it re-polls its timeout. When both local and remote
        // descriptions are set, set_remote_description triggers start_transports
        // internally, which arms the ICE connectivity-check timer. Without this
        // notify the driver would sleep until its previous (possibly 1-day default)
        // timer expired and never send the initial STUN binding requests.
        self.inner
            .driver_event_tx
            .try_send(PeerConnectionDriverEvent::WriteNotify)
            .map_err(|e| Error::Other(format!("{:?}", e)))
    }

    async fn remote_description(&self) -> Option<RTCSessionDescription> {
        let core = self.inner.core.lock().await;
        core.remote_description().cloned()
    }

    async fn current_remote_description(&self) -> Option<RTCSessionDescription> {
        let core = self.inner.core.lock().await;
        core.current_remote_description().cloned()
    }

    async fn pending_remote_description(&self) -> Option<RTCSessionDescription> {
        let core = self.inner.core.lock().await;
        core.pending_remote_description().cloned()
    }

    async fn add_ice_candidate(&self, candidate: RTCIceCandidateInit) -> Result<()> {
        let mut core = self.inner.core.lock().await;
        core.add_remote_candidate(candidate)?;
        Ok(())
    }

    async fn restart_ice(&self) -> Result<()> {
        {
            let mut core = self.inner.core.lock().await;
            core.restart_ice();
        }

        self.inner
            .driver_event_tx
            .send(PeerConnectionDriverEvent::IceGathering)
            .await
            .map_err(|e| Error::Other(format!("{:?}", e)))
    }

    async fn get_configuration(&self) -> RTCConfiguration {
        let core = self.inner.core.lock().await;
        core.get_configuration().clone()
    }

    async fn set_configuration(&self, configuration: RTCConfiguration) -> Result<()> {
        let mut core = self.inner.core.lock().await;
        let current = core.get_configuration();
        if current.ice_servers() != configuration.ice_servers()
            || current.ice_transport_policy() != configuration.ice_transport_policy()
        {
            return Err(Error::Other(
                "changing ICE servers or policy requires a new peer connection".into(),
            ));
        }
        core.set_configuration(configuration)
    }

    async fn create_data_channel(
        &self,
        label: &str,
        options: Option<RTCDataChannelInit>,
    ) -> Result<Arc<dyn DataChannel>> {
        // Create the data channel via the core
        let channel_id = {
            let mut core = self.inner.core.lock().await;
            let rtc_dc = core.create_data_channel(label, options)?;
            rtc_dc.id()
        };

        let (evt_tx, evt_rx) = channel(DATA_CHANNEL_EVENT_CHANNEL_CAPACITY);
        {
            let mut data_channels = self.inner.data_channel_events_tx.lock().await;
            data_channels.insert(channel_id, evt_tx);
        }

        // A channel created on an established association is dialed at once
        // and its DCEP OPEN waits in the core's outbound queue; wake the driver
        // so it is written now rather than at the next protocol timeout.
        let _ = self
            .inner
            .driver_event_tx
            .try_send(PeerConnectionDriverEvent::WriteNotify);

        Ok(Arc::new(DataChannelImpl::new(
            channel_id,
            self.inner.clone(),
            evt_rx,
        )))
    }

    /// Get the list of rtp sender
    async fn get_senders(&self) -> Vec<Arc<dyn RtpSender>> {
        let mut rtp_senders = vec![];
        for rtp_transceiver in self.get_transceivers().await {
            if let Ok(sender) = rtp_transceiver.sender().await
                && let Some(rtp_sender) = sender
            {
                rtp_senders.push(rtp_sender);
            }
        }
        rtp_senders
    }

    /// Get the list of rtp receiver
    async fn get_receivers(&self) -> Vec<Arc<dyn RtpReceiver>> {
        let mut rtp_receivers = vec![];
        for rtp_transceiver in self.get_transceivers().await {
            if let Ok(receiver) = rtp_transceiver.receiver().await
                && let Some(rtp_receiver) = receiver
            {
                rtp_receivers.push(rtp_receiver);
            }
        }
        rtp_receivers
    }

    /// Get the list of rtp transceiver
    async fn get_transceivers(&self) -> Vec<Arc<dyn RtpTransceiver>> {
        let current_transceiver_ids: HashSet<RTCRtpTransceiverId> = {
            let core = self.inner.core.lock().await;
            core.get_transceivers().collect::<HashSet<_>>()
        };

        let mut rtp_transceivers = self.rtp_transceivers.lock().await;
        // only keep rtp_transceiver in current_transceiver_ids
        rtp_transceivers.retain(|id, _| current_transceiver_ids.contains(id));
        for id in current_transceiver_ids {
            rtp_transceivers
                .entry(id)
                .or_insert_with(|| Arc::new(RtpTransceiverImpl::new(id, Arc::clone(&self.inner))));
        }

        rtp_transceivers
            .values()
            .cloned()
            .map(|t| t as Arc<dyn RtpTransceiver>)
            .collect()
    }

    /// Add a Track to the PeerConnection
    async fn add_track(&self, track: Arc<dyn TrackLocal>) -> Result<Arc<dyn RtpSender>> {
        let id: RTCRtpTransceiverId = {
            let mut core = self.inner.core.lock().await;
            core.add_track(track.track().await)?.into()
        };

        let mut rtp_transceivers = self.rtp_transceivers.lock().await;
        rtp_transceivers
            .entry(id)
            .or_insert_with(|| Arc::new(RtpTransceiverImpl::new(id, Arc::clone(&self.inner))));

        let rtp_transceiver = rtp_transceivers
            .get(&id)
            .ok_or(Error::ErrRTPTransceiverNotExisted)?;

        let sender: Arc<dyn RtpSender> = Arc::new(RtpSenderImpl::new(
            id.into(),
            Arc::clone(&self.inner),
            track,
        ));
        rtp_transceiver.set_sender(Some(Arc::clone(&sender))).await;

        Ok(sender)
    }

    /// Remove a Track from the PeerConnection
    async fn remove_track(&self, sender: &Arc<dyn RtpSender>) -> Result<()> {
        {
            let mut core = self.inner.core.lock().await;
            core.remove_track(sender.id())?;
        }

        let rtp_transceivers = self.rtp_transceivers.lock().await;
        let rtp_transceiver = rtp_transceivers
            .get(&sender.id().into())
            .ok_or(Error::ErrRTPTransceiverNotExisted)?;
        rtp_transceiver.set_sender(None).await;

        Ok(())
    }

    /// Create a new RtpTransceiver(SendRecv or SendOnly) and add it to the set of transceivers
    async fn add_transceiver_from_track(
        &self,
        track: Arc<dyn TrackLocal>,
        init: Option<RTCRtpTransceiverInit>,
    ) -> Result<Arc<dyn RtpTransceiver>> {
        let id: RTCRtpTransceiverId = {
            let mut core = self.inner.core.lock().await;
            core.add_transceiver_from_track(track.track().await, init)?
        };

        let mut rtp_transceivers = self.rtp_transceivers.lock().await;
        rtp_transceivers
            .entry(id)
            .or_insert_with(|| Arc::new(RtpTransceiverImpl::new(id, Arc::clone(&self.inner))));

        let rtp_transceiver = rtp_transceivers
            .get(&id)
            .ok_or(Error::ErrRTPTransceiverNotExisted)?;

        let sender: Arc<dyn RtpSender> = Arc::new(RtpSenderImpl::new(
            id.into(),
            Arc::clone(&self.inner),
            track,
        ));
        rtp_transceiver.set_sender(Some(sender)).await;

        Ok(rtp_transceiver.clone() as Arc<dyn RtpTransceiver>)
    }

    /// Create a new RtpTransceiver and adds it to the set of transceivers
    async fn add_transceiver_from_kind(
        &self,
        kind: RtpCodecKind,
        init: Option<RTCRtpTransceiverInit>,
    ) -> Result<Arc<dyn RtpTransceiver>> {
        let (id, track) = {
            let mut core = self.inner.core.lock().await;
            let id = core.add_transceiver_from_kind(kind, init)?;
            (
                id,
                core.rtp_sender(id.into())
                    .map(|sender| sender.track().clone()),
            )
        };

        let mut rtp_transceivers = self.rtp_transceivers.lock().await;
        rtp_transceivers
            .entry(id)
            .or_insert_with(|| Arc::new(RtpTransceiverImpl::new(id, Arc::clone(&self.inner))));

        let rtp_transceiver = rtp_transceivers
            .get(&id)
            .ok_or(Error::ErrRTPTransceiverNotExisted)?;

        if let Some(track) = track {
            let sender: Arc<dyn RtpSender> = Arc::new(RtpSenderImpl::new(
                id.into(),
                Arc::clone(&self.inner),
                Arc::new(TrackLocalStaticRTP::new(track)),
            ));
            rtp_transceiver.set_sender(Some(sender)).await;
        }

        Ok(rtp_transceiver.clone() as Arc<dyn RtpTransceiver>)
    }

    /// Get a snapshot of accumulated statistics.
    async fn get_stats(&self, now: Instant, selector: StatsSelector) -> RTCStatsReport {
        let mut core = self.inner.core.lock().await;
        core.get_stats(now, selector)
    }
}

impl Drop for PeerConnectionImpl {
    fn drop(&mut self) {
        if let Ok(mut handle) = self.driver_handle.0.try_lock()
            && let Some(handle) = handle.take()
        {
            handle.abort();
        }
    }
}

#[cfg(test)]
mod udp_port_range_tests {
    use super::*;
    use std::sync::{Arc as StdArc, Barrier};

    fn available_two_port_range() -> (u16, u16) {
        for start in 30_000u16..=60_000u16 {
            let Ok(first) = UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, start)) else {
                continue;
            };
            let Ok(second) = UdpSocket::bind((std::net::Ipv4Addr::LOCALHOST, start + 1)) else {
                continue;
            };
            drop((first, second));
            return (start, start + 1);
        }
        panic!("no two-port loopback range available");
    }

    #[test]
    fn bounded_udp_allocator_is_atomic_exhaustible_and_reusable() {
        let (start, end) = available_two_port_range();
        let bind_ip = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let barrier = StdArc::new(Barrier::new(3));
        let mut workers = Vec::new();
        for _ in 0..2 {
            let barrier = StdArc::clone(&barrier);
            workers.push(std::thread::spawn(move || {
                barrier.wait();
                bind_udp_from_range(bind_ip, start, end).expect("allocate bounded UDP port")
            }));
        }
        barrier.wait();
        let sockets: Vec<UdpSocket> = workers
            .into_iter()
            .map(|worker| worker.join().expect("allocator worker"))
            .collect();
        let mut ports: Vec<u16> = sockets
            .iter()
            .map(|socket| socket.local_addr().expect("local address").port())
            .collect();
        ports.sort_unstable();
        assert_eq!(ports, vec![start, end]);
        let exhausted = bind_udp_from_range(bind_ip, start, end).expect_err("range exhausted");
        assert!(exhausted.to_string().contains(UDP_PORT_RANGE_EXHAUSTED));
        drop(sockets);
        let reused = bind_udp_from_range(bind_ip, start, end).expect("released port reusable");
        assert!((start..=end).contains(&reused.local_addr().expect("local address").port()));
    }

    #[test]
    fn bounded_udp_allocator_rejects_zero_and_reversed_ranges() {
        let bind_ip = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        for (start, end) in [(0, 1), (40_001, 40_000)] {
            let error = bind_udp_from_range(bind_ip, start, end).expect_err("invalid range");
            assert!(error.to_string().contains(INVALID_UDP_PORT_RANGE));
        }
    }

    #[test]
    fn one_to_one_nat_preserves_port_and_records_bidirectional_route() {
        let socket_addr: SocketAddr = "0.0.0.0:49152".parse().expect("socket address");
        let public_ip: IpAddr = "203.0.113.44".parse().expect("public IP");
        let (candidates, routes) =
            advertised_udp_addrs(&[socket_addr], Some(public_ip)).expect("NAT mapping");
        let advertised: SocketAddr = "203.0.113.44:49152".parse().expect("advertised address");
        assert_eq!(candidates, vec![advertised]);
        assert_eq!(routes, HashMap::from([(advertised, socket_addr)]));
    }

    #[test]
    fn one_to_one_nat_fails_closed_for_ambiguous_or_mixed_family_sockets() {
        let two_sockets = [
            "0.0.0.0:49152".parse().expect("first socket"),
            "0.0.0.0:49153".parse().expect("second socket"),
        ];
        let error = advertised_udp_addrs(
            &two_sockets,
            Some("203.0.113.44".parse().expect("public IP")),
        )
        .expect_err("ambiguous mapping must fail");
        assert!(error.to_string().contains("requires-one-udp-socket"));

        let error = advertised_udp_addrs(
            &["0.0.0.0:49152".parse().expect("IPv4 socket")],
            Some("2001:db8::44".parse().expect("IPv6 public IP")),
        )
        .expect_err("mixed address families must fail");
        assert!(error.to_string().contains("address-family-mismatch"));
    }
}

#[cfg(test)]
mod lifetime_tests;
