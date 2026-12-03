//! Tests for the in-tree signaling helpers the examples share
//! (`examples/util/signal.rs`): the base64 SDP blob codec and the HTTP SDP
//! server and client on hyper 1.

#[path = "../examples/util/signal.rs"]
mod signal;

use std::net::Ipv4Addr;
use std::time::Duration;

use hyper::{Method, Request, StatusCode};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use signal::Body;
use tokio::net::TcpListener;
use webrtc::runtime::block_on;

const SDP_JSON: &str = r#"{"type":"offer","sdp":"v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\n"}"#;

#[test]
fn encode_decode_round_trip() {
    let blob = signal::encode(SDP_JSON);
    assert_eq!(signal::decode(&blob).unwrap(), SDP_JSON);
}

#[test]
fn decode_ignores_surrounding_whitespace() {
    let blob = format!("  {}\n", signal::encode(SDP_JSON));
    assert_eq!(signal::decode(&blob).unwrap(), SDP_JSON);
}

#[test]
fn decode_rejects_invalid_input() {
    assert!(signal::decode("not base64!").is_err());
    // Valid base64 of bytes that are not UTF-8.
    assert!(signal::decode("/w==").is_err());
}

#[test]
fn get_local_ip_is_ipv4() {
    assert!(signal::get_local_ip().is_ipv4());
}

#[test]
fn http_sdp_server_receives_posted_sdp_and_rejects_other_routes() {
    block_on(http_sdp_server_round_trip());
}

async fn http_sdp_server_round_trip() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut sdp_rx = signal::http_sdp_server_on(listener);

    let client = Client::builder(TokioExecutor::new()).build_http::<Body>();

    let req = Request::builder()
        .method(Method::POST)
        .uri(format!("http://{addr}/sdp"))
        .header("content-type", "application/json; charset=utf-8")
        .body(Body::from(SDP_JSON))
        .unwrap();
    let resp = client.request(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let received = tokio::time::timeout(Duration::from_secs(5), sdp_rx.recv())
        .await
        .expect("SDP not delivered in time")
        .expect("SDP channel closed");
    assert_eq!(received, SDP_JSON);

    let req = Request::builder()
        .method(Method::GET)
        .uri(format!("http://{addr}/sdp"))
        .body(Body::default())
        .unwrap();
    let resp = client.request(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    let req = Request::builder()
        .method(Method::POST)
        .uri(format!("http://{addr}/other"))
        .body(Body::from("x"))
        .unwrap();
    let resp = client.request(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Not UTF-8: rejected, and nothing is forwarded.
    let req = Request::builder()
        .method(Method::POST)
        .uri(format!("http://{addr}/sdp"))
        .body(Body::from(vec![0xff, 0xfe]))
        .unwrap();
    let resp = client.request(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(sdp_rx.try_recv().is_err());
}
