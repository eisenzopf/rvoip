//! Signaling helpers shared by this crate's examples and interop tests.
//!
//! The examples exchange SDP by hand: one side prints a base64 blob and you
//! paste it into the other, or the peers POST it to each other over HTTP. This
//! module holds the few functions that make that work, so the examples stay
//! focused on the WebRTC parts. It is included with
//! `#[path = "../util/signal.rs"] mod signal;` and is not part of the crate's
//! API.
//!
//! The HTTP pieces run on hyper 1 over Tokio: [`serve`] accepts HTTP/1.1
//! connections and dispatches each request to a handler, and
//! [`http_sdp_server`] uses it to receive SDP on `POST /sdp`.

// Each example uses only some of these helpers.
#![allow(dead_code)]

use std::convert::Infallible;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use anyhow::Result;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

/// Response body used by the example HTTP servers.
pub type Body = Full<Bytes>;

/// Reads a whole request body into memory.
pub async fn read_body(req: Request<Incoming>) -> Result<Bytes, hyper::Error> {
    Ok(req.into_body().collect().await?.to_bytes())
}

/// Serves HTTP/1.1 on `listener`, calling `handler` for every request.
///
/// Runs until the task is dropped. A failed accept or connection is logged
/// and the server keeps going.
pub async fn serve<F, Fut, E>(listener: TcpListener, handler: F)
where
    F: Fn(Request<Incoming>) -> Fut + Clone + Send + 'static,
    Fut: Future<Output = Result<Response<Body>, E>> + Send + 'static,
    E: Into<Box<dyn std::error::Error + Send + Sync>> + 'static,
{
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                eprintln!("accept error: {e}");
                continue;
            }
        };
        let handler = handler.clone();
        tokio::spawn(async move {
            if let Err(e) = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service_fn(handler))
                .await
            {
                eprintln!("server connection error: {e}");
            }
        });
    }
}

/// Binds `addr` and spawns [`serve`] on it in the background.
///
/// Panics if the address cannot be bound, which is what the examples want.
pub async fn spawn_server<F, Fut, E>(addr: SocketAddr, handler: F)
where
    F: Fn(Request<Incoming>) -> Fut + Clone + Send + 'static,
    Fut: Future<Output = Result<Response<Body>, E>> + Send + 'static,
    E: Into<Box<dyn std::error::Error + Send + Sync>> + 'static,
{
    let listener = TcpListener::bind(addr)
        .await
        .unwrap_or_else(|e| panic!("failed to bind {addr}: {e}"));
    tokio::spawn(serve(listener, handler));
}

// HTTP handler that forwards a SessionDescription POSTed to /sdp by the other
// WebRTC-rs or Pion process.
async fn sdp_handler(
    req: Request<Incoming>,
    sdp_tx: mpsc::Sender<String>,
) -> Result<Response<Body>, Infallible> {
    let mut response = Response::new(Body::default());
    match (req.method(), req.uri().path()) {
        (&Method::POST, "/sdp") => {
            let sdp = match read_body(req).await {
                Ok(bytes) => String::from_utf8(bytes.to_vec()),
                Err(e) => {
                    eprintln!("failed to read SDP body: {e}");
                    *response.status_mut() = StatusCode::BAD_REQUEST;
                    return Ok(response);
                }
            };
            match sdp {
                Ok(sdp) => {
                    let _ = sdp_tx.send(sdp).await;
                }
                Err(e) => {
                    eprintln!("SDP body is not UTF-8: {e}");
                    *response.status_mut() = StatusCode::BAD_REQUEST;
                }
            }
        }
        // Return 404 Not Found for other routes.
        _ => *response.status_mut() = StatusCode::NOT_FOUND,
    }
    Ok(response)
}

/// Starts an HTTP server on `listener` that consumes SDPs POSTed to `/sdp`.
pub fn http_sdp_server_on(listener: TcpListener) -> mpsc::Receiver<String> {
    let (sdp_tx, sdp_rx) = mpsc::channel::<String>(1);
    tokio::spawn(serve(listener, move |req| sdp_handler(req, sdp_tx.clone())));
    sdp_rx
}

/// Starts an HTTP server on `0.0.0.0:port` that consumes SDPs POSTed to `/sdp`.
pub async fn http_sdp_server(port: u16) -> mpsc::Receiver<String> {
    let addr = SocketAddr::from((Ipv4Addr::UNSPECIFIED, port));
    let listener = TcpListener::bind(addr)
        .await
        .unwrap_or_else(|e| panic!("failed to bind {addr}: {e}"));
    http_sdp_server_on(listener)
}

/// Blocks until a line is read from stdin and returns it trimmed.
///
/// macOS Terminal may truncate a long pasted SDP line. Pipe it instead:
/// `echo $BROWSER_SDP | ./target/debug/examples/$example`.
pub fn must_read_stdin() -> Result<String> {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let line = line.trim().to_owned();
    println!();
    Ok(line)
}

/// Encodes the input in base64.
pub fn encode(b: &str) -> String {
    BASE64_STANDARD.encode(b)
}

/// Decodes base64 input.
///
/// Surrounding whitespace is ignored: a blob read from a file usually ends in
/// a newline, while one read with [`must_read_stdin`] is already trimmed.
pub fn decode(s: &str) -> Result<String> {
    let b = BASE64_STANDARD.decode(s.trim())?;
    Ok(String::from_utf8(b)?)
}

/// Best-effort discovery of this host's primary local IPv4 address.
///
/// Opens a UDP socket toward a public address and reads back the local
/// address the OS picked; no packet is sent. Falls back to `127.0.0.1`, which
/// is what the examples want when running offline.
pub fn get_local_ip() -> IpAddr {
    if let Ok(socket) = std::net::UdpSocket::bind("0.0.0.0:0")
        && socket.connect("8.8.8.8:80").is_ok()
        && let Ok(addr) = socket.local_addr()
        && let IpAddr::V4(ip) = addr.ip()
    {
        ip.into()
    } else {
        Ipv4Addr::LOCALHOST.into()
    }
}
