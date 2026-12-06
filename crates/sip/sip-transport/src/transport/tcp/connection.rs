use crate::error::{Error, Result};
use crate::transport::{
    enforce_stream_message_limit, next_transport_flow_id, stream_read_size,
    validate_typed_outbound_message, IngressFailureReason, IngressFailureStats, IngressFailures,
    PendingFrameRead, TransportFlowId,
};
use bytes::{Buf, BufMut, BytesMut};
use rvoip_sip_core::framing::{inspect_sip_frame_with_policy, SipFrameStatus, SipFramingPolicy};
use rvoip_sip_core::{parse_message, Message};
use std::io;
use std::net::{Shutdown, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tokio::sync::{watch, Mutex};
use tracing::{debug, trace, warn};

// Buffer sizes
const INITIAL_BUFFER_SIZE: usize = 8192;

struct ReceiveBuffer {
    bytes: BytesMut,
    pending: PendingFrameRead,
}

/// A frame pulled off a stream-oriented SIP connection. RFC 5626 §3.5.1
/// introduces two non-SIP frames the wire may carry — a single CRLF
/// pong and a CRLFCRLF ping — both only legal at the start of the
/// receive buffer (never embedded between messages). Anything else is a
/// regular SIP message.
pub enum ReceivedFrame {
    /// A parsed SIP message paired with the original wire bytes that
    /// the parser consumed. The bytes are preserved end-to-end so
    /// byte-exact consumers (STIR/SHAKEN Identity per RFC 8224,
    /// signature-preserving SBCs, replay tools) can recover the
    /// upstream form without re-serializing. See `SIP_API_DESIGN_2.md`
    /// §7.5.
    Message(Message, bytes::Bytes),
    /// A framed request that does not parse, reduced to what a 400 (Bad
    /// Request) response needs. The stream stays framed, so the connection
    /// stays open (RFC 4475 §3.1.2).
    MalformedRequest(Box<rvoip_sip_core::Request>),
    /// RFC 5626 §3.5.1 keep-alive pong — a single `\r\n` received.
    KeepAlivePong,
    /// RFC 5626 §3.5.1 server-initiated ping — `\r\n\r\n` at offset 0
    /// of the buffer. The receiver should answer with a single CRLF.
    KeepAlivePing,
}

impl std::fmt::Debug for ReceivedFrame {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Message(message, bytes) => formatter
                .debug_struct("Message")
                .field("parsed", message)
                .field("wire_bytes", &bytes.len())
                .finish(),
            Self::MalformedRequest(_) => formatter.write_str("MalformedRequest"),
            Self::KeepAlivePong => formatter.write_str("KeepAlivePong"),
            Self::KeepAlivePing => formatter.write_str("KeepAlivePing"),
        }
    }
}

/// TCP connection for SIP messages.
///
/// The underlying `TcpStream` is split into owned read and write halves
/// (`tokio::net::TcpStream::into_split`) so concurrent reads (the
/// per-connection reader task) and writes (outbound `send_message` /
/// `send_raw_bytes`) never contend on a single mutex. Required for
/// bidirectional SIP-over-TCP and for RFC 5626 §3.5.1 keep-alive,
/// where a ping task writes while the reader simultaneously awaits a
/// pong.
pub struct TcpConnection {
    /// Opaque identity for this concrete socket lifetime.
    flow_id: TransportFlowId,
    /// Owned write half. Held under a mutex so concurrent senders
    /// serialise their writes (RFC 3261 §7.5 requires atomic message
    /// delivery over stream transports).
    write_half: Mutex<OwnedWriteHalf>,
    /// Owned read half. Expected to be consumed by a single reader
    /// task; concurrent `receive_frame` callers serialise via the
    /// mutex but that usage pattern is not recommended.
    read_half: Mutex<OwnedReadHalf>,
    /// Cached local address (captured at construction; doesn't change
    /// once the socket is bound).
    local_addr: SocketAddr,
    /// The peer's address
    peer_addr: SocketAddr,
    /// Whether the connection is closed
    closed: AtomicBool,
    /// Wakes a blocked read immediately when pool/transport lifecycle closes
    /// this exact socket.
    close_signal: watch::Sender<bool>,
    /// Buffer for receiving data
    recv_buffer: Mutex<ReceiveBuffer>,
    /// Largest inbound SIP message this connection buffers.
    max_message_bytes: usize,
    pending_read_timeout: Duration,
    ingress_failures: Arc<IngressFailures>,
}

impl TcpConnection {
    /// Creates a new TCP connection to the specified address
    pub async fn connect(addr: SocketAddr) -> Result<Self> {
        let stream = TcpStream::connect(addr)
            .await
            .map_err(|e| Error::ConnectFailed(addr, e))?;
        Self::from_stream(stream, addr)
    }

    /// Creates a TCP connection from an existing stream
    pub fn from_stream(stream: TcpStream, peer_addr: SocketAddr) -> Result<Self> {
        let local_addr = stream.local_addr().map_err(Error::LocalAddrFailed)?;
        let (read_half, write_half) = stream.into_split();
        Ok(Self {
            flow_id: next_transport_flow_id(),
            write_half: Mutex::new(write_half),
            read_half: Mutex::new(read_half),
            local_addr,
            peer_addr,
            closed: AtomicBool::new(false),
            close_signal: watch::channel(false).0,
            recv_buffer: Mutex::new(ReceiveBuffer {
                bytes: BytesMut::with_capacity(INITIAL_BUFFER_SIZE),
                pending: PendingFrameRead::default(),
            }),
            max_message_bytes: crate::transport::DEFAULT_MAX_STREAM_MESSAGE_BYTES,
            pending_read_timeout: crate::DEFAULT_PENDING_READ_TIMEOUT,
            ingress_failures: Arc::default(),
        })
    }

    /// Set the largest inbound SIP message, in bytes (start line, headers and
    /// body), that this connection buffers while waiting for it in full. A
    /// larger message closes the connection and releases its receive buffer.
    /// Default:
    /// [`DEFAULT_MAX_STREAM_MESSAGE_BYTES`](crate::DEFAULT_MAX_STREAM_MESSAGE_BYTES).
    pub fn with_max_message_bytes(mut self, max_message_bytes: usize) -> Self {
        self.max_message_bytes = max_message_bytes;
        self
    }

    /// Set the time allowed to finish an inbound SIP frame after its first bytes arrive.
    pub fn with_pending_read_timeout(mut self, timeout: Duration) -> Self {
        self.pending_read_timeout = timeout;
        self
    }

    pub(super) fn with_ingress_failures(mut self, failures: Arc<IngressFailures>) -> Self {
        self.ingress_failures = failures;
        self
    }

    /// Snapshot of bounded receive failure counts.
    pub fn ingress_failure_stats(&self) -> IngressFailureStats {
        self.ingress_failures.snapshot()
    }

    /// The largest inbound SIP message this connection buffers.
    pub fn max_message_bytes(&self) -> usize {
        self.max_message_bytes
    }

    /// Returns the peer address of the connection
    pub fn peer_addr(&self) -> SocketAddr {
        self.peer_addr
    }

    /// Returns the opaque identity for this concrete socket lifetime.
    pub fn flow_id(&self) -> TransportFlowId {
        self.flow_id
    }

    /// Returns the local address of the connection
    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.local_addr)
    }

    /// Sends a SIP message over the connection
    pub async fn send_message(&self, message: &Message) -> Result<()> {
        if self.is_closed() {
            return Err(Error::TransportClosed);
        }
        validate_typed_outbound_message(message)?;

        let message_bytes = message.to_bytes();
        let mut writer = self.write_half.lock().await;

        writer.write_all(&message_bytes).await.map_err(|e| {
            if e.kind() == io::ErrorKind::BrokenPipe || e.kind() == io::ErrorKind::ConnectionReset {
                self.closed.store(true, Ordering::Relaxed);
                Error::ConnectionReset
            } else {
                Error::SendFailed(self.peer_addr, e)
            }
        })?;

        writer
            .flush()
            .await
            .map_err(|e| Error::SendFailed(self.peer_addr, e))?;

        trace!("Sent {} bytes to {}", message_bytes.len(), self.peer_addr);
        Ok(())
    }

    /// Writes raw bytes over the connection without any SIP framing.
    /// Used for RFC 5626 §3.5.1 CRLFCRLF keep-alive pings / CRLF pongs.
    /// Mirrors `send_message` for error handling — a broken pipe marks
    /// the connection closed so the next send fails fast.
    pub async fn send_raw_bytes(&self, data: &[u8]) -> Result<()> {
        if self.is_closed() {
            return Err(Error::TransportClosed);
        }

        let mut writer = self.write_half.lock().await;

        writer.write_all(data).await.map_err(|e| {
            if e.kind() == io::ErrorKind::BrokenPipe || e.kind() == io::ErrorKind::ConnectionReset {
                self.closed.store(true, Ordering::Relaxed);
                Error::ConnectionReset
            } else {
                Error::SendFailed(self.peer_addr, e)
            }
        })?;

        writer
            .flush()
            .await
            .map_err(|e| Error::SendFailed(self.peer_addr, e))?;

        trace!("Sent {} raw bytes to {}", data.len(), self.peer_addr);
        Ok(())
    }

    /// Receives a SIP message from the connection.
    ///
    /// Legacy accessor retained for callers that only care about SIP
    /// messages (e.g. existing unit tests). RFC 5626 keep-alive frames
    /// (CRLF pong, CRLFCRLF server ping) are silently consumed and
    /// skipped — use [`receive_frame`](Self::receive_frame) to observe
    /// them.
    pub async fn receive_message(&self) -> Result<Option<Message>> {
        loop {
            match self.receive_frame().await? {
                Some(ReceivedFrame::Message(m, _bytes)) => return Ok(Some(m)),
                Some(ReceivedFrame::KeepAlivePong)
                | Some(ReceivedFrame::KeepAlivePing)
                | Some(ReceivedFrame::MalformedRequest(_)) => {
                    // Silently skip — legacy callers aren't aware of
                    // RFC 5626 frames. New code should call
                    // `receive_frame` directly.
                    continue;
                }
                None => return Ok(None),
            }
        }
    }

    /// Receives a frame from the connection. A frame is either a
    /// parsed SIP message or one of the RFC 5626 §3.5.1 keep-alive
    /// frames (CRLF pong, CRLFCRLF server-initiated ping).
    ///
    /// The CRLF / CRLFCRLF frames are only recognised at the *start* of
    /// the receive buffer — embedded CRLF sequences between stacked SIP
    /// messages are treated as ordinary message framing (existing RFC
    /// 3261 §18.3 Content-Length behaviour, unchanged).
    pub async fn receive_frame(&self) -> Result<Option<ReceivedFrame>> {
        if self.is_closed() {
            return Err(Error::TransportClosed);
        }

        // Acquire locks for the buffer and read half
        let mut recv_buffer = self.recv_buffer.lock().await;
        let mut reader = self.read_half.lock().await;
        let mut close_rx = self.close_signal.subscribe();
        if *close_rx.borrow() {
            return Err(Error::TransportClosed);
        }

        let result = self
            .read_frame(&mut recv_buffer, &mut reader, &mut close_rx)
            .await;
        if self.is_closed() {
            recv_buffer.bytes = BytesMut::new();
            // Release the wire even if a standalone caller holds this connection
            // or a concurrent writer currently owns the write half's mutex.
            let _ = socket2::SockRef::from(reader.as_ref()).shutdown(Shutdown::Both);
            self.close_signal.send_replace(true);
        }
        result
    }

    async fn read_frame(
        &self,
        buffer: &mut ReceiveBuffer,
        reader: &mut OwnedReadHalf,
        close_rx: &mut watch::Receiver<bool>,
    ) -> Result<Option<ReceivedFrame>> {
        let ReceiveBuffer { bytes, pending } = buffer;
        let mut temp_buffer = [0; INITIAL_BUFFER_SIZE];
        loop {
            // RFC 5626 §3.5.1: keep-alive frames only legal at buffer
            // offset 0 (a SIP message must start with a request- or
            // status-line, never CRLF). `\r\n\r\n` is a server ping,
            // bare `\r\n` is a pong. TCP doesn't split these atomic
            // writes in practice, so when the buffer begins with CRLF
            // we treat it as a complete frame right away — the only
            // genuine ambiguity (buffer is exactly 2 bytes of CRLF)
            // resolves itself correctly: we emit a pong, and if the
            // peer actually sent a ping the next 2 bytes arrive, get
            // classified as a second pong, and no caller cares because
            // we don't act on server-initiated pings anyway.
            if bytes.starts_with(b"\r\n\r\n") {
                bytes.advance(4);
                pending.advance(bytes.len());
                return Ok(Some(ReceivedFrame::KeepAlivePing));
            }
            if bytes.starts_with(b"\r\n") {
                bytes.advance(2);
                pending.advance(bytes.len());
                return Ok(Some(ReceivedFrame::KeepAlivePong));
            }
            if bytes.as_ref() != b"\r" {
                if let Some(frame) = self.try_parse_frame(bytes)? {
                    pending.advance(bytes.len());
                    return Ok(Some(frame));
                }
            }

            let read_size =
                stream_read_size(bytes.len(), self.max_message_bytes, temp_buffer.len());
            // Time the caller spent between frames is not socket wait time.
            pending.resume();
            let read = tokio::select! {
                biased;
                _ = close_rx.changed() => return Err(Error::TransportClosed),
                _ = pending.expire(self.pending_read_timeout) => {
                    self.ingress_failures.record(IngressFailureReason::PendingReadTimeout);
                    self.closed.store(true, Ordering::Release);
                    return Err(Error::ConnectionTimeout(self.peer_addr));
                }
                read = reader.read(&mut temp_buffer[..read_size]) => read,
            };
            match read {
                Ok(0) => {
                    self.closed.store(true, Ordering::Release);
                    if bytes.is_empty() {
                        return Ok(None);
                    }
                    self.ingress_failures
                        .record(IngressFailureReason::IncompleteFrame);
                    return Err(Error::StreamClosed);
                }
                Ok(n) => {
                    trace!("Read {} bytes from {}", n, self.peer_addr);

                    pending.mark_read();
                    bytes.put_slice(&temp_buffer[..n]);
                }
                Err(e) => {
                    if e.kind() == io::ErrorKind::WouldBlock {
                        continue;
                    } else {
                        self.closed.store(true, Ordering::Release);
                        if !bytes.is_empty() {
                            self.ingress_failures
                                .record(IngressFailureReason::IncompleteFrame);
                        }

                        if e.kind() == io::ErrorKind::BrokenPipe
                            || e.kind() == io::ErrorKind::ConnectionReset
                        {
                            return Err(Error::ConnectionReset);
                        } else {
                            return Err(Error::ReceiveFailed(e));
                        }
                    }
                }
            }
        }
    }

    /// Tries to parse a SIP message from the buffer, returning both the
    /// parsed [`Message`] and a frozen [`Bytes`] snapshot of the wire
    /// bytes that the parser consumed. The Bytes copy lets downstream
    /// code preserve the upstream byte form (STIR/SHAKEN, SBC
    /// pass-through) without re-serializing.
    fn try_parse_frame(&self, buffer: &mut BytesMut) -> Result<Option<ReceivedFrame>> {
        if buffer.is_empty() {
            return Ok(None);
        }

        let status = match inspect_sip_frame_with_policy(buffer, SipFramingPolicy::Stream) {
            Ok(status) => status,
            Err(error) => {
                self.ingress_failures
                    .record(IngressFailureReason::from_framing(error));
                self.closed.store(true, Ordering::Relaxed);
                warn!(
                    error_class = error.class(),
                    "Rejecting malformed SIP TCP frame"
                );
                return Err(Error::ParseError(error.to_string()));
            }
        };
        if let Err(error) =
            enforce_stream_message_limit(status, buffer.len(), self.max_message_bytes)
        {
            self.ingress_failures
                .record(IngressFailureReason::FrameTooLarge);
            self.closed.store(true, Ordering::Relaxed);
            *buffer = BytesMut::new();
            warn!(
                max_message_bytes = self.max_message_bytes,
                "Closing SIP TCP connection: inbound message exceeds the size limit"
            );
            return Err(error);
        }
        let frame = match status {
            SipFrameStatus::Incomplete { .. } => return Ok(None),
            SipFrameStatus::Complete(frame) => frame,
        };
        let message_slice = &buffer[..frame.total_bytes];
        let raw_bytes = bytes::Bytes::copy_from_slice(message_slice);
        let message = match parse_message(message_slice) {
            Ok(message) => message,
            Err(error) => {
                self.ingress_failures.record(IngressFailureReason::Parse);
                // The frame boundary is known, so a request that can still be
                // answered gets a 400 and the stream continues.
                if let Some(request) =
                    rvoip_sip_core::validation::recover_request_for_rejection(message_slice)
                {
                    debug!(
                        error_class = "sip-syntax",
                        "Answering malformed SIP TCP request with 400"
                    );
                    buffer.advance(frame.total_bytes);
                    return Ok(Some(ReceivedFrame::MalformedRequest(Box::new(request))));
                }
                self.closed.store(true, Ordering::Relaxed);
                warn!(
                    error_class = "sip-syntax",
                    "Rejecting malformed SIP TCP message"
                );
                return Err(Error::ParseError(error.to_string()));
            }
        };

        trace!("Parsed complete SIP message ({} bytes)", frame.total_bytes);
        buffer.advance(frame.total_bytes);
        Ok(Some(ReceivedFrame::Message(message, raw_bytes)))
    }

    /// [`Self::try_parse_frame`] for tests that expect a parsed message.
    #[cfg(test)]
    fn try_parse_message(&self, buffer: &mut BytesMut) -> Result<Option<(Message, bytes::Bytes)>> {
        match self.try_parse_frame(buffer)? {
            Some(ReceivedFrame::Message(message, raw_bytes)) => Ok(Some((message, raw_bytes))),
            Some(_) => Err(Error::ParseError("not a parsed SIP message".to_string())),
            None => Ok(None),
        }
    }

    /// Closes the TCP connection
    pub async fn close(&self) -> Result<()> {
        if self.closed.swap(true, Ordering::Relaxed) {
            // Already closed
            return Ok(());
        }
        self.close_signal.send_replace(true);

        // Shutting down the write half closes the socket from both
        // directions (read half will return EOF on its next poll).
        let mut writer = self.write_half.lock().await;
        if let Err(e) = writer.shutdown().await {
            if e.kind() != io::ErrorKind::NotConnected {
                return Err(Error::IoError(e));
            }
        }

        Ok(())
    }

    /// Returns whether the connection is closed
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }
}

impl Drop for TcpConnection {
    fn drop(&mut self) {
        if !self.is_closed() {
            // The connection is being dropped without being closed
            debug!(
                "TCP connection to {} dropped without being closed",
                self.peer_addr
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvoip_sip_core::builder::{ContentLengthBuilderExt, SimpleRequestBuilder};
    use rvoip_sip_core::framing::{MAX_SIP_BODY_BYTES, MAX_SIP_HEADER_BYTES};
    use rvoip_sip_core::{CallId, Method, Request, Response, StatusCode, TypedHeader, Uri};
    use tokio::net::TcpListener;

    async fn buffered_test_connection() -> (TcpConnection, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let client = TcpStream::connect(address).await.unwrap();
        let (server, peer) = listener.accept().await.unwrap();
        (TcpConnection::from_stream(server, peer).unwrap(), client)
    }

    fn minimal_request(content_length_headers: &[u8], body: &[u8]) -> Vec<u8> {
        let mut message = b"OPTIONS sip:service.example SIP/2.0\r\n".to_vec();
        message.extend_from_slice(content_length_headers);
        message.extend_from_slice(b"\r\n\r\n");
        message.extend_from_slice(body);
        message
    }

    #[tokio::test]
    async fn pending_frame_expiry_shuts_down_retained_socket() {
        let (connection, mut peer) = buffered_test_connection().await;
        let connection = connection.with_pending_read_timeout(Duration::from_millis(20));
        let partial = minimal_request(b"Content-Length: 4", b"ab");
        peer.write_all(&partial).await.unwrap();

        let result = tokio::time::timeout(Duration::from_secs(2), connection.receive_frame())
            .await
            .expect("partial frame reaches its read deadline");
        assert!(matches!(result, Err(Error::ConnectionTimeout(_))));
        assert!(connection.is_closed());
        assert_eq!(
            connection
                .ingress_failure_stats()
                .count(IngressFailureReason::PendingReadTimeout),
            1
        );
        let mut result_byte = [0];
        let result = tokio::time::timeout(Duration::from_secs(2), peer.read(&mut result_byte))
            .await
            .expect("peer sees shutdown even with the connection still held");
        assert!(
            matches!(result, Ok(0))
                || result.is_err_and(|e| e.kind() == io::ErrorKind::ConnectionReset)
        );
        assert!(matches!(
            connection.receive_frame().await,
            Err(Error::TransportClosed)
        ));
    }

    #[test]
    fn received_frame_debug_never_renders_exact_wire_bytes() {
        const SECRET: &str = "received-frame-wire-secret-canary";
        let message = Message::Request(Request::new(
            Method::Options,
            Uri::custom(format!("sip:{SECRET}@example.test")),
        ));
        let frame =
            ReceivedFrame::Message(message, bytes::Bytes::copy_from_slice(SECRET.as_bytes()));
        let rendered = format!("{frame:?}");
        assert!(!rendered.contains(SECRET), "frame debug leaked: {rendered}");
        assert!(rendered.contains(&format!("wire_bytes: {}", SECRET.len())));
    }

    #[tokio::test]
    async fn test_tcp_connection_connect() {
        // Start a TCP server
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_addr = listener.local_addr().unwrap();

        // Start accepting connections in the background
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            // Just accept and drop it
            drop(socket);
        });

        // Connect to the server
        let connection = TcpConnection::connect(server_addr).await.unwrap();

        assert_eq!(connection.peer_addr(), server_addr);
        assert!(!connection.is_closed());

        connection.close().await.unwrap();
        assert!(connection.is_closed());
    }

    #[tokio::test]
    async fn test_tcp_connection_send_receive() {
        // Start a TCP server
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_addr = listener.local_addr().unwrap();

        // Set up a channel to communicate with the server task
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);

        // Start the server task
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let connection = TcpConnection::from_stream(socket, server_addr).unwrap();

            // Receive a message and send it back through the channel
            let message = connection.receive_message().await.unwrap().unwrap();
            tx.send(message).await.unwrap();
        });

        // Connect to the server
        let connection = TcpConnection::connect(server_addr).await.unwrap();

        // Create a test SIP message
        let request = SimpleRequestBuilder::new(Method::Register, "sip:example.com")
            .unwrap()
            .from("alice", "sip:alice@example.com", Some("tag1"))
            .to("bob", "sip:bob@example.com", None)
            .call_id("call1@example.com")
            .cseq(1)
            .build();

        // Send the message
        connection.send_message(&request.into()).await.unwrap();

        // Wait for the server to echo it back
        let received_message = rx.recv().await.unwrap();

        // Verify the message was received correctly
        assert!(received_message.is_request());
        if let Message::Request(req) = received_message {
            assert_eq!(req.method(), Method::Register);
            assert_eq!(req.call_id().unwrap().to_string(), "call1@example.com");
        } else {
            panic!("Expected a request");
        }

        // Clean up
        connection.close().await.unwrap();
    }

    #[tokio::test]
    async fn typed_direct_connection_rejects_unsafe_serialized_fields_before_socket_io() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_addr = listener.local_addr().unwrap();
        let accept = tokio::spawn(async move { listener.accept().await.unwrap().0 });
        let client = TcpStream::connect(server_addr).await.unwrap();
        let mut server = accept.await.unwrap();
        let connection = TcpConnection::from_stream(client, server_addr).unwrap();
        let mut unsafe_header = Request::new(Method::Options, Uri::sip("example.test"));
        unsafe_header.headers.push(TypedHeader::CallId(CallId::new(
            "safe\r\nX-Injected: direct-header-secret",
        )));
        let unsafe_method = Request::new(
            Method::Extension("SAFE\r\nX-Injected: direct-method-secret".into()),
            Uri::sip("example.test"),
        );
        for message in [
            Message::Response(
                Response::new(StatusCode::Ok).with_reason("OK\r\nX-Injected: direct-reason-secret"),
            ),
            Message::Request(unsafe_header),
            Message::Request(unsafe_method),
        ] {
            let error = connection
                .send_message(&message)
                .await
                .expect_err("typed direct send must fail closed");
            assert!(matches!(error, Error::ProtocolError(_)));
            for secret in [
                "direct-reason-secret",
                "direct-header-secret",
                "direct-method-secret",
            ] {
                assert!(!error.to_string().contains(secret));
            }
        }
        let mut buffer = [0u8; 64];
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(50),
                server.read(&mut buffer)
            )
            .await
            .is_err(),
            "rejected typed direct send must write no bytes",
        );

        let raw = b"X-Verbatim: direct-raw-retained\r\n";
        connection.send_raw_bytes(raw).await.unwrap();
        server.read_exact(&mut buffer[..raw.len()]).await.unwrap();
        assert_eq!(&buffer[..raw.len()], raw);
        connection.close().await.unwrap();
    }

    #[tokio::test]
    async fn test_tcp_connection_framing() {
        // Start a TCP server
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_addr = listener.local_addr().unwrap();

        // Set up a channel to communicate with the server task
        let (tx, mut rx) = tokio::sync::mpsc::channel(2);

        // Start the server task
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();

            // Send two messages in a single TCP packet/operation
            let req1 = SimpleRequestBuilder::new(Method::Register, "sip:example.com")
                .unwrap()
                .from("alice", "sip:alice@example.com", Some("tag1"))
                .to("bob", "sip:bob@example.com", None)
                .call_id("call1@example.com")
                .cseq(1)
                .content_length(0)
                .build();

            let req2 = SimpleRequestBuilder::new(Method::Options, "sip:example.com")
                .unwrap()
                .from("alice", "sip:alice@example.com", Some("tag2"))
                .to("bob", "sip:bob@example.com", None)
                .call_id("call2@example.com")
                .cseq(2)
                .content_length(0)
                .build();

            // Combine both messages into a single buffer
            let mut combined = BytesMut::new();
            combined.extend_from_slice(&Message::Request(req1).to_bytes());
            combined.extend_from_slice(&Message::Request(req2).to_bytes());

            // Send both messages at once
            socket.write_all(&combined).await.unwrap();

            // Tell the test we sent the data
            tx.send(2).await.unwrap(); // Sent 2 messages
        });

        // Connect to the server
        let connection = TcpConnection::connect(server_addr).await.unwrap();

        // Wait for the server to send the messages
        let num_messages = rx.recv().await.unwrap();
        assert_eq!(num_messages, 2);

        // Read the first message
        let message1 = connection.receive_message().await.unwrap().unwrap();
        assert!(message1.is_request());
        if let Message::Request(req) = message1 {
            assert_eq!(req.method(), Method::Register);
            assert_eq!(req.call_id().unwrap().to_string(), "call1@example.com");
        } else {
            panic!("Expected a request");
        }

        // Read the second message
        let message2 = connection.receive_message().await.unwrap().unwrap();
        assert!(message2.is_request());
        if let Message::Request(req) = message2 {
            assert_eq!(req.method(), Method::Options);
            assert_eq!(req.call_id().unwrap().to_string(), "call2@example.com");
        } else {
            panic!("Expected a request");
        }

        // Clean up
        connection.close().await.unwrap();
    }

    #[tokio::test]
    async fn tcp_framing_accepts_compact_and_hcolon_content_length() {
        for header in [b"L: 4".as_slice(), b"Content-Length \t : 4".as_slice()] {
            let (connection, _peer) = buffered_test_connection().await;
            let message = minimal_request(header, b"body");
            let mut buffer = BytesMut::from(message.as_slice());

            let (parsed, raw) = connection
                .try_parse_message(&mut buffer)
                .unwrap()
                .expect("Content-Length frame");
            assert!(buffer.is_empty());
            assert_eq!(raw.as_ref(), message);
            let Message::Request(request) = parsed else {
                panic!("request expected");
            };
            assert_eq!(request.body(), b"body");
            assert!(!connection.is_closed());
        }
    }

    #[tokio::test]
    async fn tcp_rejects_all_ambiguous_content_lengths_without_consuming_following_request() {
        let valid_second = minimal_request(b"Content-Length: 0", b"");
        for (headers, class) in [
            (b"Via: missing-length".as_slice(), "missing-content-length"),
            (
                b"Content-Length: 0\r\nContent-Length: 0".as_slice(),
                "duplicate-content-length",
            ),
            (
                b"Content-Length: 0\r\nl: 1".as_slice(),
                "duplicate-content-length",
            ),
            (
                b"Content-Length \t: 0\r\nl : 1".as_slice(),
                "duplicate-content-length",
            ),
            (
                b"L: 1\r\nCONTENT-LENGTH: 0".as_slice(),
                "duplicate-content-length",
            ),
            (b"Content-Length: nope".as_slice(), "invalid-content-length"),
            (b"l: \xff".as_slice(), "invalid-content-length"),
            (
                b"Content-Length: 184467440737095516160".as_slice(),
                "content-length-overflow",
            ),
        ] {
            let (connection, _peer) = buffered_test_connection().await;
            let mut bytes = minimal_request(headers, b"");
            bytes.extend_from_slice(&valid_second);
            let original = bytes.clone();
            let mut buffer = BytesMut::from(bytes.as_slice());

            let error = connection
                .try_parse_message(&mut buffer)
                .expect_err("ambiguous frame must be rejected");
            assert!(
                matches!(&error, Error::ParseError(detail) if detail.contains(class)),
                "unexpected framing class: {error}"
            );
            assert_eq!(buffer.as_ref(), original);
            assert!(connection.is_closed());
            assert!(matches!(
                connection.try_parse_message(&mut buffer),
                Err(Error::ParseError(_))
            ));
        }
    }

    #[tokio::test]
    async fn tcp_rejects_slow_endless_headers_and_huge_bodies_at_shared_bounds() {
        let (connection, _peer) = buffered_test_connection().await;
        let mut slow =
            BytesMut::from(&b"OPTIONS sip:service.example SIP/2.0\r\nX-Fold: value\r\n"[..]);
        let mut continuation = vec![b'a'; 1_022];
        continuation[0] = b' ';
        continuation.extend_from_slice(b"\r\n");
        while slow.len() <= MAX_SIP_HEADER_BYTES {
            slow.extend_from_slice(&continuation);
            if slow.len() <= MAX_SIP_HEADER_BYTES {
                assert!(connection.try_parse_message(&mut slow).unwrap().is_none());
            }
        }
        let error = connection.try_parse_message(&mut slow).unwrap_err();
        assert!(matches!(
            &error,
            Error::ParseError(detail) if detail.contains("header-too-large")
        ));
        assert!(connection.is_closed());

        let (connection, _peer) = buffered_test_connection().await;
        let huge = minimal_request(
            format!("Content-Length: {}", MAX_SIP_BODY_BYTES + 1).as_bytes(),
            b"",
        );
        let mut buffer = BytesMut::from(huge.as_slice());
        let error = connection.try_parse_message(&mut buffer).unwrap_err();
        assert!(matches!(
            &error,
            Error::ParseError(detail) if detail.contains("body-too-large")
        ));
        assert_eq!(buffer.as_ref(), huge);
        assert!(connection.is_closed());
    }

    #[tokio::test]
    async fn tcp_default_limit_admits_large_bodies_and_refuses_over_one_mib() {
        // No body bytes are sent: the declared Content-Length alone decides.
        let (connection, _peer) = buffered_test_connection().await;
        let large = minimal_request(b"Content-Length: 200000", b"");
        let mut buffer = BytesMut::from(large.as_slice());
        assert!(connection.try_parse_message(&mut buffer).unwrap().is_none());
        assert!(!connection.is_closed());

        let (connection, _peer) = buffered_test_connection().await;
        let over = minimal_request(
            format!(
                "Content-Length: {}",
                crate::DEFAULT_MAX_STREAM_MESSAGE_BYTES
            )
            .as_bytes(),
            b"",
        );
        let mut buffer = BytesMut::from(over.as_slice());
        assert!(matches!(
            connection.try_parse_message(&mut buffer),
            Err(Error::MessageTooLarge(needed))
                if needed > crate::DEFAULT_MAX_STREAM_MESSAGE_BYTES
        ));
        assert!(buffer.is_empty());
        assert!(connection.is_closed());
    }

    #[tokio::test]
    async fn tcp_refuses_messages_over_the_connection_limit_and_releases_the_buffer() {
        let (connection, _peer) = buffered_test_connection().await;
        assert_eq!(
            connection.max_message_bytes(),
            crate::DEFAULT_MAX_STREAM_MESSAGE_BYTES
        );
        let connection = connection.with_max_message_bytes(1024);

        // Declared Content-Length over the limit: refused once the headers
        // are complete, before any body bytes arrive.
        let declared = minimal_request(b"Content-Length: 2048", b"");
        let mut buffer = BytesMut::from(declared.as_slice());
        let error = connection.try_parse_message(&mut buffer).unwrap_err();
        assert!(matches!(error, Error::MessageTooLarge(needed) if needed > 1024));
        assert!(buffer.is_empty());
        assert_eq!(buffer.capacity(), 0);
        assert!(connection.is_closed());

        // Header section alone over the limit.
        let (connection, _peer) = buffered_test_connection().await;
        let connection = connection.with_max_message_bytes(1024);
        let mut partial = b"OPTIONS sip:service.example SIP/2.0\r\n".to_vec();
        while partial.len() <= 1024 {
            partial.extend_from_slice(b"X-Filler: 0123456789abcdef\r\n");
        }
        let mut buffer = BytesMut::from(partial.as_slice());
        let error = connection.try_parse_message(&mut buffer).unwrap_err();
        assert!(matches!(error, Error::MessageTooLarge(_)));
        assert!(connection.is_closed());

        // A message at the limit still parses.
        let (connection, _peer) = buffered_test_connection().await;
        // Three placeholder digits, so the real three-digit length keeps the
        // header the same size.
        let template = minimal_request(b"Content-Length: 000", b"");
        let body_len = 1024 - template.len();
        assert!((100..1000).contains(&body_len));
        let header = format!("Content-Length: {body_len}");
        let body = vec![b'x'; body_len];
        let at_limit = minimal_request(header.as_bytes(), &body);
        assert_eq!(at_limit.len(), 1024);
        let connection = connection.with_max_message_bytes(1024);
        let mut buffer = BytesMut::from(at_limit.as_slice());
        assert!(connection.try_parse_message(&mut buffer).unwrap().is_some());
        assert!(!connection.is_closed());
    }

    /// RFC 5626 §3.5.1: a bare `\r\n` at buffer offset 0 is a keep-alive
    /// pong. It must be consumed as a `KeepAlivePong` frame, not handed
    /// to the SIP parser (which would reject it).
    #[tokio::test]
    async fn keepalive_pong_at_offset_0_is_recognised_as_frame() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_addr = listener.local_addr().unwrap();

        // Server: accept then write a single CRLF (pong) and nothing else.
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.write_all(b"\r\n").await.unwrap();
            socket.flush().await.unwrap();
            // Hold the socket open briefly so the client reads the bytes
            // before seeing EOF.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        });

        let connection = TcpConnection::connect(server_addr).await.unwrap();
        let frame = connection.receive_frame().await.unwrap();
        assert!(matches!(frame, Some(ReceivedFrame::KeepAlivePong)));
    }

    /// RFC 5626 §3.5.1: a `\r\n\r\n` at buffer offset 0 is a server-
    /// initiated ping. A SIP message *never* starts with CRLFCRLF (must
    /// start with request- or status-line), so the detection is
    /// unambiguous.
    #[tokio::test]
    async fn keepalive_ping_at_offset_0_is_recognised_as_frame() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.write_all(b"\r\n\r\n").await.unwrap();
            socket.flush().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        });

        let connection = TcpConnection::connect(server_addr).await.unwrap();
        let frame = connection.receive_frame().await.unwrap();
        assert!(matches!(frame, Some(ReceivedFrame::KeepAlivePing)));
    }

    /// RFC 5626 keep-alive frames must not disturb subsequent SIP
    /// message parsing. The pong is stripped; the SIP message that
    /// follows in the same TCP read is parsed cleanly with no spurious
    /// parse errors.
    #[tokio::test]
    async fn keepalive_pong_followed_by_sip_message_parses_both() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let req = SimpleRequestBuilder::new(Method::Register, "sip:example.com")
                .unwrap()
                .from("alice", "sip:alice@example.com", Some("tag1"))
                .to("bob", "sip:bob@example.com", None)
                .call_id("after-pong@example.com")
                .cseq(1)
                .content_length(0)
                .build();

            let mut combined = BytesMut::new();
            combined.extend_from_slice(b"\r\n"); // pong
            combined.extend_from_slice(&Message::Request(req).to_bytes());
            socket.write_all(&combined).await.unwrap();
            socket.flush().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        });

        let connection = TcpConnection::connect(server_addr).await.unwrap();
        // First frame is the pong.
        let first = connection.receive_frame().await.unwrap();
        assert!(matches!(first, Some(ReceivedFrame::KeepAlivePong)));
        // Second frame is the SIP message — must parse cleanly.
        let second = connection.receive_frame().await.unwrap();
        match second {
            Some(ReceivedFrame::Message(Message::Request(req), _raw)) => {
                assert_eq!(req.method(), Method::Register);
                assert_eq!(req.call_id().unwrap().to_string(), "after-pong@example.com");
            }
            other => panic!("Expected SIP request after pong, got {:?}", other),
        }
    }

    /// The partial-frame deadline counts socket wait time only. A caller that
    /// takes longer than the deadline to come back for the next frame must not
    /// expire the partial frame that arrived together with the previous one.
    #[tokio::test]
    async fn caller_time_between_frames_does_not_expire_a_buffered_partial_frame() {
        let (connection, mut client) = buffered_test_connection().await;
        let connection = connection.with_pending_read_timeout(Duration::from_millis(200));
        let first = minimal_request(b"Content-Length: 0", b"");
        let second = minimal_request(b"Content-Length: 4", b"abcd");
        let cut = second.len() - 2;
        client
            .write_all(&[first.as_slice(), &second[..cut]].concat())
            .await
            .unwrap();
        client.flush().await.unwrap();

        let frame = connection.receive_frame().await.unwrap();
        assert!(matches!(frame, Some(ReceivedFrame::Message(..))));
        // A slow consumer: well past the pending deadline.
        tokio::time::sleep(Duration::from_millis(600)).await;

        let rest = second[cut..].to_vec();
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            client.write_all(&rest).await.unwrap();
            client.flush().await.unwrap();
            client
        });
        let frame = connection.receive_frame().await.unwrap();
        assert!(matches!(frame, Some(ReceivedFrame::Message(..))));
        assert!(!connection.is_closed());
        assert_eq!(
            connection
                .ingress_failure_stats()
                .count(IngressFailureReason::PendingReadTimeout),
            0
        );
        drop(writer.await.unwrap());
    }

    /// The deadline still closes a partial frame the peer never finishes.
    #[tokio::test]
    async fn a_partial_frame_left_unfinished_still_expires_after_a_slow_caller() {
        let (connection, mut client) = buffered_test_connection().await;
        let connection = connection.with_pending_read_timeout(Duration::from_millis(200));
        let first = minimal_request(b"Content-Length: 0", b"");
        let second = minimal_request(b"Content-Length: 4", b"ab");
        client
            .write_all(&[first.as_slice(), second.as_slice()].concat())
            .await
            .unwrap();
        client.flush().await.unwrap();

        assert!(matches!(
            connection.receive_frame().await.unwrap(),
            Some(ReceivedFrame::Message(..))
        ));
        tokio::time::sleep(Duration::from_millis(400)).await;
        let started = tokio::time::Instant::now();
        let result = connection.receive_frame().await;
        assert!(matches!(result, Err(Error::ConnectionTimeout(_))));
        assert!(started.elapsed() >= Duration::from_millis(150));
        assert_eq!(
            connection
                .ingress_failure_stats()
                .count(IngressFailureReason::PendingReadTimeout),
            1
        );
    }

    /// `send_raw_bytes` writes bytes verbatim with no framing.
    #[tokio::test]
    async fn send_raw_bytes_round_trip() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_addr = listener.local_addr().unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(1);
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16];
            let n = socket.read(&mut buf).await.unwrap();
            buf.truncate(n);
            tx.send(buf).await.unwrap();
        });

        let connection = TcpConnection::connect(server_addr).await.unwrap();
        connection.send_raw_bytes(b"\r\n\r\n").await.unwrap();

        let received = rx.recv().await.unwrap();
        assert_eq!(received, b"\r\n\r\n");

        connection.close().await.unwrap();
    }
}
