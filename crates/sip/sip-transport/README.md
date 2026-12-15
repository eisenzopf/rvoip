# rvoip-sip-transport

[![Crates.io](https://img.shields.io/crates/v/rvoip-sip-transport.svg)](https://crates.io/crates/rvoip-sip-transport)
[![Documentation](https://docs.rs/rvoip-sip-transport/badge.svg)](https://docs.rs/rvoip-sip-transport)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](../../../LICENSE)

> **Beta scope notice:** for the `rvoip-sip` beta, transport claims are limited
> to the paths covered by the beta compatibility matrix. UDP is the primary
> release-gated transport; TCP/TLS/WS require their listed tests; outbound-only
> `wss://` (`WebSocketTransport::client_only`) is covered by loopback tests
> with server verification, and external WSS server interop is not claimed.

SIP transport layer implementation for the [rvoip](../../../README.md) VoIP stack, providing reliable and efficient transport mechanisms for SIP messages across different network protocols.

## Overview

`rvoip-sip-transport` is the transport layer of the rvoip stack that handles the reliable transmission and reception of SIP messages over various network protocols. It abstracts away the complexities of different transport types while providing a unified interface for higher-level SIP components.

## Features

### ✅ Completed Features

- **Multiple Transport Types**
  - ✅ UDP transport with connection-less messaging
  - ✅ TCP transport with connection management and message framing
  - ✅ TLS transport with secure encrypted communication
  - ✅ WebSocket transport with RFC 7118 compliance
  - ⚠️ Secure WebSocket (WSS) listener/lower-level support where tests pass; outbound WSS dialing is not a beta claim

- **Transport Management**
  - ✅ Unified `Transport` trait for all transport types
  - ✅ Transport factory for URI-based transport selection
  - ✅ Centralized transport manager with destination routing
  - ✅ Connection pooling and reuse for TCP/TLS transports
  - ✅ Automatic connection lifecycle management

- **Error Handling & Reliability** 
  - ✅ Comprehensive error types with categorization
  - ✅ Recoverable vs non-recoverable error classification
  - ✅ Connection timeout and keepalive mechanisms
  - ✅ Proper resource cleanup for terminated connections

- **Performance Optimizations**
  - ✅ Optimized buffer management to reduce allocations
  - ✅ Flow control for stream-based transports
  - ✅ Efficient message framing for TCP/TLS
  - ✅ Zero-copy techniques where possible

- **Integration**
  - ✅ Seamless integration with the `rvoip-sip-dialog` transaction layer (`rvoip_sip_dialog::transaction`)
  - ✅ Event-driven architecture with `TransportEvent`
  - ✅ Compatible with rvoip's layered architecture

### 🚧 Planned Features

- **Server Location (RFC 3263)**
  - ✅ `Resolver` trait (always compiled) with `ResolvedTarget` candidates
  - ✅ `HickoryResolver` NAPTR/SRV/A ladder behind the `dns` feature

- **Enhanced Management**
  - 🚧 Transport failover capabilities
  - 🚧 Load balancing for outgoing connections
  - 🚧 Transport monitoring and health checks

- **Scalability Improvements**
  - 🚧 Backpressure mechanisms for high traffic
  - 🚧 Throttling capabilities
  - 🚧 Enhanced connection limit management

- **Event System Integration**
  - 🚧 Integration with infra-common event bus
  - 🚧 Priority-based transport event processing
  - 🚧 High-throughput event optimization

## Architecture

### Transport Trait

All transport implementations share a common `Transport` trait:

```rust
#[async_trait::async_trait]
pub trait Transport: Send + Sync + fmt::Debug {
    fn local_addr(&self) -> Result<SocketAddr>;
    async fn send_message(&self, message: Message, destination: SocketAddr) -> Result<()>;
    async fn prepare_message_route(&self, message: &Message, route: TransportRoute) -> Result<TransportRoute>;
    async fn send_message_on_route(&self, message: Message, route: TransportRoute) -> Result<TransportRoute>;
    async fn send_message_via(&self, message: Message, route: TransportRoute) -> Result<()>;
    async fn close(&self) -> Result<()>;
    fn is_closed(&self) -> bool;
    // ... additional methods for transport capabilities
}
```

### Transport Types

- **UDP** (`UdpTransport`): Connection-less, best-effort delivery
- **TCP** (`TcpTransport`): Reliable, connection-oriented with message framing
- **TLS** (`TlsTransport`): Secure TCP with encryption and certificate validation
- **WebSocket** (`WebSocketTransport`): Full-duplex communication over HTTP

### Inbound limits and failure counts

| Transport | Message boundary | Connection and time bounds |
| --- | --- | --- |
| UDP | `transport::udp::MAX_UDP_DATAGRAM_BYTES` is 65,535 bytes. Use `UdpTransport::bind_with_datagram_limit` for a smaller inbound cap. The socket rejects oversized datagrams before copying them into the parse queue. The outbound 1,300-byte MTU threshold is configured independently. | The receive loop uses bounded parse queues. A datagram owns its entire message boundary. |
| TCP | `TcpFlowConfig::with_max_message_bytes` sets the per-SIP-frame limit. The default is 1 MiB. | `PoolConfig` defaults to 100 connections and 300 seconds idle. `TcpFlowConfig::with_pending_read_timeout` defaults to 10 seconds from the first buffered bytes of an incomplete SIP frame. |
| TLS | `TlsFlowConfig::with_max_message_bytes` sets the per-SIP-frame limit. The default is 1 MiB. | `HandshakeAdmissionConfig` defaults to 128 handshakes per direction with a 10-second deadline and a separate capacity of 128 established flows per direction. `TlsFlowConfig::with_pending_read_timeout` defaults to 10 seconds for incomplete SIP frames. |
| WS and WSS | Tungstenite limits each frame and each assembled WebSocket message to 65,535 bytes. SIP parses one complete Text or Binary message at a time. | The handshake budget covers the entire HTTP upgrade and includes TLS for WSS. The same defaults as SIP/TLS apply. Incomplete WebSocket messages are subject to the codec size bound and the connection lifecycle deadlines. |

TCP and TLS use the SIP core framing limits for start lines, headers and body sizes. The deadline begins with the first buffered bytes and applies while the reader waits for the rest of the frame. Once it is consumed, the next buffered frame gets its own deadline. An empty buffer follows the transport's connection lifecycle. A TLS reader paused on a full event queue follows the configured receive-pause and connection deadlines until it can resume reading. CRLF keepalives are consumed at the stream boundary, and WebSocket Ping/Pong uses the native control frames.

TLS, WS and WSS default to 300 seconds of idle time and a 3,600-second established-flow lifetime. They derive these durations from the configured handshake timeout. The configured handshake and connection limits must fit the derived deadline and permit ranges. The kernel backlog holds connections waiting for handshake admission. Counters describe work observed by the transport after admission.

Use `ingress_failure_stats()` on the concrete transport or `Transport::ingress_failure_stats()` on a factory-provided transport. The cumulative counters use fixed `IngressFailureReason` values such as `DatagramTooLarge`, `FrameTooLarge`, `PendingReadTimeout` and `HandshakeTimeout`. They include failures that produce no SIP message or event. `WebSocketListener::serve_concurrent` exposes its own handshake and lifecycle totals through the listener, and its callback owns SIP parsing from the supplied message reader.

### Early SIP screening

Enable `sip-policy` and create an `IngressPolicy` from a shared `PolicyEngine` and a listener ID supplied by the application. Install it before binding so the policy covers the first decoded request. Clone an adapter to share its counters, or make a separate adapter with the same engine for a different listener.

| Receive path | Installation | Screening point |
| --- | --- | --- |
| UDP | `UdpTransport::bind_with_ingress_policy` | After complete-datagram SIP decoding in the parse worker, before event publication. |
| TCP | `TcpFlowConfig::with_ingress_policy` | After SIP framing and decoding on the reader, before event publication. |
| TLS | `TlsFlowConfig::with_ingress_policy` | After SIP framing and decoding, before the existing `IngressAdmissionHook` and event publication. |
| WS and WSS | `WebSocketTransport::bind_with_ingress_policy` or `bind_with_tls_configs_and_ingress_policy` | After decoding a complete WebSocket SIP message, before event publication. |

The transport factory and both transport managers also support `with_ingress_policy(transport_type, bind_addr, policy)` for future binds. Match the requested address, including port zero for an ephemeral bind. A registered transport owns its receive path. `WebSocketListener::with_ingress_policy` screens through `WebSocketConnection::process_ws_message` inside the application-owned raw WebSocket handler. A custom handler that decodes SIP itself can call the adapter directly.

The installed screen evaluates each decoded request once, including separately received retransmissions and requests on managed dialed flows. An enforced discard produces no SIP reply or receive event. Observe counts requests that would be discarded and forwards them through the normal receive path. Responses and malformed-request handling follow the existing transport paths. On TLS, requests that continue still reach the configured legacy hook. Its response uses the existing nonblocking writer enqueue.

Use `IngressPolicy::stats()` to sample evaluation, discard and hypothetical-discard counts. A custom receive loop can use `IngressPolicy::screen_message` to retain the pinned snapshot for later stages of the same request. Native transports use the snapshot for screening, then publish the decoded SIP message and existing transport metadata through the event channel. Applications still apply their transaction admission and route authorization checks.

The loopback tests exercise UDP, TCP, TLS, WS and WSS through their real socket entry points. The deterministic TLS writer test holds one writer queue full and checks same-flow and independent healthy deliveries within a 250 ms local test limit. This interval measures fixture event delivery.

### Inbound TLS client authentication

SIP TLS and WSS listeners use a server-side client-authentication policy that
is independent from outbound `TlsClientConfig`:

```rust,no_run
use rvoip_sip_transport::transport::tls::{
    TlsServerClientAuthConfig, TlsTransport,
};

let client_auth = TlsServerClientAuthConfig::required("client-ca.pem");
let (transport, events) = TlsTransport::bind_server_only_with_client_auth(
    "0.0.0.0:5061".parse()?,
    "server-cert.pem".as_ref(),
    "server-key.pem".as_ref(),
    None,
    client_auth,
).await?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

`Disabled` is the default and preserves server-only TLS compatibility.
`Optional` verifies a certificate when supplied but permits anonymous clients;
`Required` rejects clients that do not present a trusted certificate. Accepted
client certificates are exposed as a verified SHA-256 leaf fingerprint in
`TransportEvent::MessageReceived::connection_metadata`. WSS exposes the same
policy through `WebSocketTransport::bind_with_tls_configs`.

### Bind verified certificates to trunks

With `sip-policy`, create `TlsPolicyBindings` for the configured receive path. Use `insert` to associate a provisioned leaf certificate's SHA-256 fingerprint with a `ProvisionedTrunk`. A fingerprint has one binding per table. A planned certificate rotation can provision two fingerprints for the same trunk.

Pass the actual inbound `TransportEvent` to `bindings.verified_principal(&event)`. The adapter accepts decoded requests with verified client metadata from the exact TLS or WSS flow. An optional client without a certificate has no verified principal. An untrusted certificate fails the handshake. A valid but unprovisioned certificate has no binding. The returned identity is a fact for route authorization, which checks the destination and operation separately.

### Event System

The transport layer emits events through the `TransportEvent` enum:

```rust
pub enum TransportEvent {
    MessageReceived {
        message: Message,
        source: SocketAddr,
        destination: SocketAddr,
        transport_type: TransportType,
        flow_id: Option<TransportFlowId>,
        raw_bytes: Option<Bytes>,
        timing: Option<TransportReceiveTiming>,
        connection_metadata: Option<TransportConnectionMetadata>,
    },
    KeepAlivePongReceived {
        source: SocketAddr,
        destination: SocketAddr,
        flow_id: Option<TransportFlowId>,
    },
    ConnectionClosed {
        remote_addr: SocketAddr,
        transport_type: TransportType,
        flow_id: Option<TransportFlowId>,
    },
    Error { error: String },
    Closed,
    // ... graceful-shutdown events
}
```

For stream transports, retain the receive event's `transport_type` and opaque
`flow_id` in a `TransportRoute` when sending responses, cached bytes,
keepalives, CANCEL, or teardown traffic. See
[MIGRATING-0.3.md](./MIGRATING-0.3.md) for the complete event-shape and
route-aware API migration.

## Usage

### WebSocket listener API in 0.3

The 0.3 API removes the unsafe `WebSocketListener::accept` escape hatch in
favor of `Arc<WebSocketListener>::serve_concurrent`, which retains ownership of
handshake/session admission and shutdown. See the complete before/after example
and release guidance in [MIGRATING-0.3.md](./MIGRATING-0.3.md). The transport
crate now carries the required 0.5.11 package version.

SIPS never falls back to a plaintext transport: `sips:...;transport=tcp` means
TLS-over-TCP, `transport=wss` means secure WebSocket, and explicit `udp` or
plain `ws` hints are rejected.

### Basic Example

```rust
use rvoip_sip_transport::prelude::*;
use rvoip_sip_core::builder::SimpleRequestBuilder;
use rvoip_sip_core::{Message, Method};

#[tokio::main]
async fn main() -> Result<()> {
    // Create a UDP transport
    let (transport, mut events) = bind_udp("127.0.0.1:5060".parse()?).await?;
    
    // Listen for incoming messages
    tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            match event {
                TransportEvent::MessageReceived { message, source, .. } => {
                    println!("Received message from {}: {}", source, message);
                }
                TransportEvent::Error { error } => {
                    eprintln!("Transport error: {}", error);
                }
                TransportEvent::Closed => {
                    println!("Transport closed");
                    break;
                }
            }
        }
    });
    
    // Send a message
    let request = SimpleRequestBuilder::new(Method::Options, "sip:bob@127.0.0.1:5061")?
        .from("Alice", "sip:alice@127.0.0.1", Some("tag-1"))
        .to("Bob", "sip:bob@127.0.0.1:5061", None)
        .call_id("options-1")
        .cseq(1)
        .via("127.0.0.1:5060", "UDP", Some("z9hG4bK-1"))
        .build();
    transport.send_message(Message::Request(request), "127.0.0.1:5061".parse()?).await?;
    
    Ok(())
}
```

### Transport Factory

```rust
use rvoip_sip_transport::factory::{TransportFactory, TransportType};

let factory = TransportFactory::with_defaults(); // or TransportFactory::new(config)

// Create a transport of a given type bound to a local address
let (transport, events) = factory
    .create_transport(TransportType::Tcp, "0.0.0.0:5060".parse()?)
    .await?;

// Or pick the type from a SIP URI scheme ("sip", "sips", "ws", "wss")
let (transport, events) = factory
    .create_transport_for_scheme("sips", "0.0.0.0:5061".parse()?)
    .await?;
```

### Transport Manager

```rust
use rvoip_sip_transport::manager::TransportManager;
use std::sync::Arc;

// `new(config)` and `with_defaults()` both return the manager plus an
// aggregated event receiver for every registered transport
let (manager, mut events) = TransportManager::with_defaults().await?;

// Register already-bound transports
manager.register_transport(Arc::new(udp_transport)).await?;
manager.register_transport(Arc::new(tcp_transport)).await?;

// Send message with automatic transport selection
manager.send_message(message, destination).await?;
```

## Relationship to Other Crates

### Core Dependencies

- **`rvoip-sip-core`**: Provides SIP message types and parsing
- **`tokio`**: Async runtime for network operations
- **`async-trait`**: Async trait support

### Optional Dependencies

- **`tokio-rustls`**: TLS transport support
- **`tokio-tungstenite`**: WebSocket transport support

### Integration with rvoip Stack

```
┌─────────────────────────────────────────┐
│            Application Layer            │
├─────────────────────────────────────────┤
│       rvoip-sip (umbrella crate)        │
├─────────────────────────────────────────┤
│  rvoip-sip-dialog (transaction+dialog)  │
├─────────────────────────────────────────┤
│         rvoip-sip-transport  ⬅️ YOU ARE HERE
├─────────────────────────────────────────┤
│            Network Layer                │
└─────────────────────────────────────────┘
```

The transport layer sits between the transaction layer and the network, providing:

- **Upward Interface**: Delivers received messages to the `rvoip-sip-dialog` transaction layer
- **Downward Interface**: Handles actual network I/O operations
- **Event Propagation**: Notifies upper layers of transport events

## Testing

Run the test suite:

```bash
# Run all tests
cargo test -p rvoip-sip-transport

# Run with specific features
cargo test -p rvoip-sip-transport --features "tls ws"

# Run individual integration suites (see tests/)
cargo test -p rvoip-sip-transport --test tls_handshake_test
cargo test -p rvoip-sip-transport --test ws_client_round_trip
cargo test -p rvoip-sip-transport --features dns --test resolver_hickory_e2e
```

Integration suites live in [`tests/`](tests/): `mtls_server_auth`,
`raw_bytes_preservation`, `resolver_hickory_e2e`, `resolver_mock`,
`stateless_proxy_helpers`, `tls_handshake_test`, `ws_client_round_trip`,
and `ws_handshake_admission`. The `udp_ingress_bounds` and
`stream_ingress_bounds` suites exercise accepted boundary sizes, expiry and
permit recovery on local loopback listeners. The SIP dialog crate's
`transport_ingress_bounds` fixture verifies that oversized and expired TCP
frames create zero server transactions.

## Features

The crate supports the following optional features:

- **`udp`** (default): UDP transport support
- **`tcp`** (default): TCP transport support  
- **`tls`** (default): TLS transport support
- **`ws`** (default): WebSocket transport support
- **`wss`** (default, implies `ws` + `tls`): WebSocket Secure server-side accept and outbound `wss://` dials
- **`dns`**: RFC 3263 `HickoryResolver` (NAPTR/SRV/A ladder); the `Resolver` trait is always available
- **`dev-insecure-tls`**: Dev-only accept-all-certs TLS client verifier; never enable in production

Disable default features and enable only what you need:

```toml
[dependencies]
rvoip-sip-transport = { version = "0.5.11", default-features = false, features = ["udp", "tcp"] }
```

## Performance Characteristics

### UDP Transport
- **Pros**: Lowest latency, minimal overhead
- **Cons**: No reliability guarantees, size limitations
- **Use Case**: Time-sensitive applications, simple request/response

### TCP Transport  
- **Pros**: Reliable delivery, bounded message framing, connection reuse
- **Cons**: Higher latency, connection overhead
- **Use Case**: Large messages, guaranteed delivery

### TLS Transport
- **Pros**: Encrypted communication, authentication
- **Cons**: Highest overhead, certificate management
- **Use Case**: Secure communications, enterprise deployments

### WebSocket Transport
- **Pros**: Firewall-friendly, full-duplex, HTTP compatibility
- **Cons**: Additional protocol overhead
- **Use Case**: Web browsers, NAT traversal scenarios

## Error Handling

The crate provides comprehensive error handling with categorized error types:

```rust
use rvoip_sip_transport::Error;

match transport_result {
    Err(Error::ConnectionTimeout(addr)) => {
        // Handle timeout - often recoverable
        if error.is_recoverable() {
            retry_connection(addr).await?;
        }
    }
    Err(Error::TlsCertificateError(msg)) => {
        // Handle TLS errors - typically not recoverable
        log::error!("Certificate validation failed: {}", msg);
    }
    Err(Error::MessageTooLarge(size)) => {
        // Handle protocol violations - not recoverable
        return Err(error);
    }
    Ok(result) => {
        // Handle success
    }
}
```

## Future Improvements

See [TODO.md](./TODO.md) for a comprehensive list of planned enhancements, including:

- Advanced failover and load balancing
- Integration with infra-common event bus
- Enhanced monitoring and diagnostics
- Performance optimizations for high-scale deployments

## Contributing

Contributions are welcome! Please see the main [rvoip contributing guidelines](../../../README.md#contributing) for details.

## License

This project is licensed under the [MIT license](../../../LICENSE).
