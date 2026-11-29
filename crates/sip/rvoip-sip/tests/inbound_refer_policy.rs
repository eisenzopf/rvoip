//! Inbound REFER handling policy: the answer to a REFER the application
//! leaves undecided, and the Refer-To target exposed to the application.

mod support;

use std::time::Duration;

use rvoip_sip::api::unified::{Config, UnifiedCoordinator};
use rvoip_sip::{CallState, Event};
use rvoip_sip_core::parser::parse_message;
use rvoip_sip_core::prelude::{Message, Method, StatusCode};
use rvoip_sip_core::types::header::HeaderName;
use rvoip_sip_core::types::headers::{HeaderAccess, HeaderValue, TypedHeader};
use rvoip_sip_dialog::transaction::utils::response_builders::create_response;
use serial_test::serial;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

use support::{attach_pcmu_sdp_answer, fixture_media_port};

/// Refer-To sent by the remote peer: one ordinary embedded header and one
/// RFC 3891 `Replaces` header.
const REFER_TO_WITH_HEADERS: &str =
    "<sip:target@example.test;transport=tcp?Subject=transfer&Replaces=abc%40host%3Bto-tag%3D1%3Bfrom-tag%3D2>";

#[derive(Clone, Copy)]
enum AppAction {
    /// The application never answers the REFER.
    Ignore,
    /// The application accepts the REFER as soon as it is reported.
    Accept,
}

struct ScenarioOutcome {
    /// Every final response status the remote peer received for its REFER.
    refer_final_statuses: Vec<u16>,
    /// `refer_to` reported by `Event::ReferReceived`.
    reported_refer_to: String,
}

async fn run_refer_scenario(
    caller_port: u16,
    media_start: u16,
    auto_accept_unanswered_refer: Option<bool>,
    action: AppAction,
) -> ScenarioOutcome {
    let uas = UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("remote peer bind");
    let uas_addr = uas.local_addr().expect("remote peer address");
    let uas_port = uas_addr.port();
    let (refer_status_tx, mut refer_status_rx) = mpsc::unbounded_channel::<u16>();
    let (send_refer_tx, mut send_refer_rx) = mpsc::unbounded_channel::<()>();

    let uas_task = tokio::spawn(async move {
        let mut packet = vec![0u8; 8_192];
        let mut dialog: Option<(String, String, String, std::net::SocketAddr)> = None;
        loop {
            tokio::select! {
                Some(()) = send_refer_rx.recv() => {
                    let (from, to, call_id, peer) = dialog.clone().expect("dialog established");
                    let refer = format!(
                        "REFER sip:caller@127.0.0.1:{caller_port} SIP/2.0\r\n\
                         Via: SIP/2.0/UDP {uas_addr};branch=z9hG4bK-policy-refer;rport\r\n\
                         From: {to};tag=policy-uas\r\n\
                         To: {from}\r\n\
                         Call-ID: {call_id}\r\n\
                         CSeq: 1 REFER\r\n\
                         Max-Forwards: 70\r\n\
                         Contact: <sip:callee@{uas_addr}>\r\n\
                         Refer-To: {REFER_TO_WITH_HEADERS}\r\n\
                         Content-Length: 0\r\n\r\n"
                    );
                    uas.send_to(refer.as_bytes(), peer).await.expect("send REFER");
                }
                received = uas.recv_from(&mut packet) => {
                    let (bytes, peer) = received.expect("remote peer receive");
                    let Ok(message) = parse_message(&packet[..bytes]) else { continue };
                    match message {
                        Message::Request(request) => match request.method() {
                            Method::Invite => {
                                let from = request
                                    .raw_header_value(&HeaderName::From)
                                    .expect("INVITE From");
                                let to = request.raw_header_value(&HeaderName::To).expect("INVITE To");
                                let call_id = request
                                    .raw_header_value(&HeaderName::CallId)
                                    .expect("INVITE Call-ID");
                                dialog = Some((from, to, call_id, peer));
                                let mut response = create_response(&request, StatusCode::Ok);
                                if let Some(TypedHeader::To(to)) = response
                                    .headers
                                    .iter_mut()
                                    .find(|header| matches!(header, TypedHeader::To(_)))
                                {
                                    to.set_tag("policy-uas");
                                }
                                response.headers.push(TypedHeader::Other(
                                    HeaderName::Contact,
                                    HeaderValue::Raw(
                                        format!("<sip:callee@127.0.0.1:{uas_port}>").into_bytes(),
                                    ),
                                ));
                                attach_pcmu_sdp_answer(&mut response, fixture_media_port(uas_port));
                                uas.send_to(&Message::Response(response).to_bytes(), peer)
                                    .await
                                    .expect("send INVITE 200");
                            }
                            Method::Ack => {}
                            Method::Bye => {
                                let response = create_response(&request, StatusCode::Ok);
                                uas.send_to(&Message::Response(response).to_bytes(), peer)
                                    .await
                                    .expect("send BYE 200");
                                return;
                            }
                            _ => {
                                let response = create_response(&request, StatusCode::Ok);
                                uas.send_to(&Message::Response(response).to_bytes(), peer)
                                    .await
                                    .expect("send 200");
                            }
                        },
                        Message::Response(response) => {
                            let is_refer = response
                                .cseq()
                                .is_some_and(|cseq| cseq.method == Method::Refer);
                            let status = response.status().as_u16();
                            if is_refer && status >= 200 {
                                let _ = refer_status_tx.send(status);
                            }
                        }
                    }
                }
            }
        }
    });

    let mut config = Config::local("refer-policy-caller", caller_port);
    config.media_port_start = media_start;
    config.media_port_end = media_start + 100;
    if let Some(enabled) = auto_accept_unanswered_refer {
        config = config.with_auto_accept_unanswered_refer(enabled);
    }
    let caller = UnifiedCoordinator::new(config)
        .await
        .expect("caller coordinator");
    let session_id = caller
        .invite(
            Some(format!("sip:caller@127.0.0.1:{caller_port}")),
            format!("sip:callee@127.0.0.1:{uas_port}"),
        )
        .send()
        .await
        .expect("INVITE dispatch");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(caller.get_state(&session_id).await, Ok(CallState::Active)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("caller never became active");

    let mut events = caller
        .events_for_session(&session_id)
        .await
        .expect("session event receiver");
    send_refer_tx.send(()).expect("trigger REFER");

    let reported_refer_to = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match events.next().await {
                Some(Event::ReferReceived { refer_to, .. }) => return refer_to,
                Some(_) => {}
                None => panic!("session event stream closed before ReferReceived"),
            }
        }
    })
    .await
    .expect("ReferReceived was not delivered");
    if matches!(action, AppAction::Accept) {
        caller
            .accept_refer(&session_id)
            .await
            .expect("application accepts REFER");
    }

    let first = tokio::time::timeout(Duration::from_secs(5), refer_status_rx.recv())
        .await
        .expect("REFER final response not received")
        .expect("remote peer stopped before the REFER final response");
    // Any further final response (for example a retransmission) arrives
    // within a short window and must carry the same status.
    let mut refer_final_statuses = vec![first];
    while let Ok(Some(status)) =
        tokio::time::timeout(Duration::from_millis(1_000), refer_status_rx.recv()).await
    {
        refer_final_statuses.push(status);
    }

    let _ = caller.hangup(&session_id).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), uas_task).await;
    let _ = caller
        .shutdown_gracefully(Some(Duration::from_secs(1)))
        .await;

    ScenarioOutcome {
        refer_final_statuses,
        reported_refer_to,
    }
}

fn assert_all_statuses(outcome: &ScenarioOutcome, expected: u16) {
    assert!(
        outcome
            .refer_final_statuses
            .iter()
            .all(|status| *status == expected),
        "expected only {expected} for the REFER, got {:?}",
        outcome.refer_final_statuses
    );
}

fn assert_refer_to_keeps_only_replaces(refer_to: &str) {
    use std::str::FromStr;

    let uri = rvoip_sip_core::Uri::from_str(refer_to).expect("reported Refer-To parses");
    assert_eq!(uri.user.as_deref(), Some("target"));
    assert_eq!(uri.host.to_string(), "example.test");
    assert!(
        uri.to_string().contains(";transport=tcp"),
        "URI parameters must be kept: {refer_to}"
    );
    let names: Vec<_> = uri.headers.keys().map(String::as_str).collect();
    assert_eq!(names, vec!["Replaces"], "only Replaces is kept: {refer_to}");
    assert_eq!(
        uri.headers.get("Replaces").map(String::as_str),
        Some("abc@host;to-tag=1;from-tag=2")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial]
async fn undecided_inbound_refer_is_declined_by_default() {
    let outcome = run_refer_scenario(17_641, 27_900, None, AppAction::Ignore).await;
    assert_all_statuses(&outcome, 603);
    assert_refer_to_keeps_only_replaces(&outcome.reported_refer_to);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial]
async fn undecided_inbound_refer_is_accepted_when_configured() {
    let outcome = run_refer_scenario(17_643, 28_020, Some(true), AppAction::Ignore).await;
    assert_all_statuses(&outcome, 202);
    assert_refer_to_keeps_only_replaces(&outcome.reported_refer_to);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial]
async fn application_accepted_refer_is_answered_202_under_the_default() {
    let outcome = run_refer_scenario(17_645, 28_140, None, AppAction::Accept).await;
    assert_all_statuses(&outcome, 202);
}

#[test]
fn unanswered_refer_auto_accept_is_off_by_default() {
    assert!(!Config::local("refer-policy-default", 0).auto_accept_unanswered_refer);
    assert!(
        Config::local("refer-policy-opt-in", 0)
            .with_auto_accept_unanswered_refer(true)
            .auto_accept_unanswered_refer
    );
}
