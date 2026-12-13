//! Wire vectors for the standard profile `conversation-control/1`
//! (CONVERSATION_PROTOCOL.md §18), shared with
//! `sdk/uctp-js/test/conversation-control.test.mjs`.
//!
//! Each request goes through `parse_request`; each reply and push
//! deserializes into its typed payload and serializes back unchanged.
use rvoip_uctp::{
    envelope::UctpEnvelope,
    payloads::{control::Error as ErrorPayload, conversation_control as cc},
    types::MessageType,
};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;
use std::path::PathBuf;

fn round_trip<T: DeserializeOwned + Serialize>(name: &str, payload: &Value) {
    let typed: T = serde_json::from_value(payload.clone())
        .unwrap_or_else(|e| panic!("{name}: payload does not decode: {e}"));
    assert_eq!(
        &serde_json::to_value(typed).unwrap(),
        payload,
        "{name}: round trip"
    );
}

fn typed_payload(name: &str, kind: &str, payload: &Value) {
    match kind {
        "Opened" => round_trip::<cc::Opened>(name, payload),
        "Snapshot" => round_trip::<cc::Snapshot>(name, payload),
        "Closed" => round_trip::<cc::Closed>(name, payload),
        "MessageAccepted" => round_trip::<cc::MessageAccepted>(name, payload),
        "HistoryPage" => round_trip::<cc::HistoryPage>(name, payload),
        "SessionAck" => round_trip::<cc::SessionAck>(name, payload),
        "BrowserOffer" => round_trip::<cc::BrowserOffer>(name, payload),
        "ConnectionAnswerAck" => round_trip::<cc::ConnectionAnswerAck>(name, payload),
        "ConnectionEndAck" => round_trip::<cc::ConnectionEndAck>(name, payload),
        "EventPush" => round_trip::<cc::EventPush>(name, payload),
        "SubscriptionEnded" => round_trip::<cc::SubscriptionEnded>(name, payload),
        other => panic!("{name}: unknown payload type {other}"),
    }
    assert_eq!(payload["profile"], cc::PROFILE, "{name}: profile");
}

/// The request's own typed payload also round-trips unchanged.
fn request_round_trip(name: &str, request: &cc::Request, payload: &Value) {
    match request {
        cc::Request::ConversationCreate(_) => round_trip::<cc::CreateRequest>(name, payload),
        cc::Request::ConversationSubscribe(_) => round_trip::<cc::SubscribeRequest>(name, payload),
        cc::Request::ConversationClose(_) => round_trip::<cc::CloseRequest>(name, payload),
        cc::Request::MessageSend(_) => round_trip::<cc::MessageSendRequest>(name, payload),
        cc::Request::MessageHistory(_) => round_trip::<cc::HistoryRequest>(name, payload),
        cc::Request::SessionInvite(_) => round_trip::<cc::SessionInviteRequest>(name, payload),
        cc::Request::ConnectionAnswer(_) => {
            round_trip::<cc::ConnectionAnswerRequest>(name, payload)
        }
        _ => {}
    }
}

fn wire_type(env: &UctpEnvelope) -> String {
    serde_json::to_value(&env.msg_type)
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn conversation_control_vectors() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/vectors/conversation_control");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    files.sort();
    assert!(
        files.len() >= 41,
        "vector files missing from {}",
        dir.display()
    );
    for file in files {
        let vector: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let name = vector["name"].as_str().unwrap();
        if let Some(push) = vector.get("push") {
            let env: UctpEnvelope = serde_json::from_value(push.clone()).unwrap();
            assert!(env.cid.is_some(), "{name}: pushes carry cid");
            typed_payload(name, vector["push_type"].as_str().unwrap(), &env.payload);
            continue;
        }
        let request: UctpEnvelope = serde_json::from_value(vector["request"].clone()).unwrap();
        assert_eq!(request.payload["profile"], cc::PROFILE, "{name}");
        let parsed = cc::parse_request(&request);
        let outcome = &vector["outcome"];
        if let Some(error) = outcome.get("error") {
            if outcome["source"] == "profile" {
                let refused = parsed.expect_err(name);
                assert_eq!(u64::from(refused.code), error["code"], "{name}: code");
                assert_eq!(refused.reason, error["reason"], "{name}: reason");
            } else {
                // Host-state errors: the command itself is valid.
                let parsed = parsed.unwrap_or_else(|e| panic!("{name}: {}", e.reason));
                assert_eq!(parsed.operation(), wire_type(&request), "{name}");
            }
            // The error envelope a host sends (§17.4) decodes as a control error.
            let payload = serde_json::json!({
                "code": error["code"], "category": "application", "reason": error["reason"]
            });
            let _: ErrorPayload = serde_json::from_value(payload).unwrap();
            continue;
        }
        let parsed = parsed.unwrap_or_else(|e| panic!("{name}: {} {}", e.code, e.reason));
        assert_eq!(parsed.operation(), wire_type(&request), "{name}");
        request_round_trip(name, &parsed, &request.payload);
        let reply: UctpEnvelope = serde_json::from_value(outcome["reply"].clone()).unwrap();
        assert_eq!(
            reply.in_reply_to.as_deref(),
            Some(request.id.as_str()),
            "{name}"
        );
        assert_eq!(
            reply.cid.as_deref(),
            Some("conv_vector"),
            "{name}: reply cid"
        );
        assert_ne!(reply.msg_type, MessageType::Error, "{name}");
        typed_payload(
            name,
            outcome["reply_type"].as_str().unwrap(),
            &reply.payload,
        );
    }
}

#[test]
fn profile_constant_and_mismatch() {
    assert_eq!(cc::PROFILE, "conversation-control/1");
    let mut env = UctpEnvelope::new(
        MessageType::MessageHistory,
        serde_json::json!({"profile": "example/control-v1"}),
    );
    env.cid = Some("conv_vector".into());
    let error = cc::parse_request(&env).unwrap_err();
    assert_eq!(
        (error.code, error.reason.as_str()),
        (400, "profile-mismatch")
    );
}

fn vector_payload(file: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/vectors/conversation_control")
        .join(file);
    let vector: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    match vector.get("push") {
        Some(push) => push["payload"].clone(),
        None => vector["outcome"]["reply"]["payload"].clone(),
    }
}

fn assert_built<T: Serialize>(file: &str, built: T) {
    assert_eq!(
        serde_json::to_value(built).unwrap(),
        vector_payload(file),
        "{file}"
    );
}

fn members(owner_routes: bool) -> Vec<cc::Member> {
    let owner = cc::Member::new("part_owner", "owner", "Owner", "owner").with_subject("user_owner");
    let owner = if owner_routes {
        owner
            .with_sms("+15550100")
            .with_sip("sip:owner@example.com")
    } else {
        owner
    };
    vec![
        owner,
        cc::Member::new("part_assistant", "assistant", "Assistant", "assistant")
            .with_subject("agent_assistant"),
        cc::Member::new("part_guest", "guest", "Guest", "guest")
            .with_subject("user_guest")
            .with_sms("+15550101"),
    ]
}

const OPERATIONS: [&str; 9] = [
    "conversation.subscribe",
    "conversation.close",
    "message.send",
    "message.history",
    "session.update",
    "session.invite",
    "session.end",
    "connection.answer",
    "connection.end",
];

fn ended_event() -> cc::JournalEvent {
    cc::JournalEvent::new(14, "conv_vector", "session.ended", "2026-01-01T00:00:05Z")
        .with_payload(serde_json::json!({"sid": "sess_vector"}))
}

/// Hosts build every reply and push in the vectors from the public constructors.
#[test]
fn constructors_build_the_vector_replies() {
    assert_built(
        "01_conversation_create.json",
        cc::Opened::new(members(true)),
    );
    let accepted = cc::JournalEvent::new(
        11,
        "conv_vector",
        "message.accepted",
        "2026-01-01T00:00:00Z",
    )
    .with_request_id("env_cc05")
    .with_payload(serde_json::json!({"msg_id": "msg_1"}));
    let delivery = serde_json::json!(["chat", "sms"]);
    assert_built(
        "02_subscribe_live.json",
        cc::Snapshot::new(
            "open",
            members(true),
            vec![accepted, ended_event()],
            14,
            OPERATIONS,
        )
        .with_capability("delivery", delivery.clone())
        .with_subscription(cc::Subscription::new("sub_1", "2026-01-01T00:00:30Z")),
    );
    assert_built(
        "03_subscribe_poll.json",
        cc::Snapshot::new("open", members(false), vec![ended_event()], 14, OPERATIONS)
            .with_capability("delivery", delivery),
    );
    assert_built("04_conversation_close.json", cc::Closed::new());

    let request = |file: &str| -> cc::MessageSendRequest {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/vectors/conversation_control")
            .join(file);
        let vector: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        serde_json::from_value(vector["request"]["payload"].clone()).unwrap()
    };
    assert_built(
        "05_message_send_chat.json",
        cc::MessageAccepted::new(cc::AcceptedMessage::from_request(
            &request("05_message_send_chat.json"),
            "part_owner",
            vec![cc::Delivery::new("dlv_1", "part_guest", "queued")],
        )),
    );
    assert_built(
        "06_message_send_sms_reply.json",
        cc::MessageAccepted::new(cc::AcceptedMessage::from_request(
            &request("06_message_send_sms_reply.json"),
            "part_assistant",
            vec![
                cc::Delivery::new("dlv_2", "part_guest", "queued"),
                cc::Delivery::new("dlv_3", "part_owner", "queued"),
            ],
        )),
    );
    assert_built(
        "07_message_history.json",
        cc::HistoryPage::new(
            vec![
                cc::HistoryMessage::new(
                    "msg_1",
                    "conv_vector",
                    "chat",
                    "Can we confirm the revised pickup time?",
                    "accepted",
                    "2026-01-01T00:00:00Z",
                )
                .with_from_participant("part_owner"),
                cc::HistoryMessage::new(
                    "msg_in_1",
                    "conv_vector",
                    "sms",
                    "Yes, see you then.",
                    "received",
                    "2026-01-01T00:00:05Z",
                ),
            ],
            2,
            false,
        ),
    );
    assert_built(
        "08_session_invite.json",
        cc::SessionAck::new(
            cc::SessionOutcome::new("sess_vector", "accepted")
                .with_connid("conn_guest")
                .with_participant_id("part_guest"),
        ),
    );
    assert_built(
        "09_session_end.json",
        cc::SessionAck::new(cc::SessionOutcome::new("sess_vector", "ended")),
    );
    let offer = vector_payload("10_join_browser.json");
    assert_built(
        "10_join_browser.json",
        cc::BrowserOffer::new(
            "sess_vector",
            "conn_browser",
            cc::SdpSetup::offer(offer["substrate_setup"]["sdp"].as_str().unwrap()),
        )
        .with_ice_servers(serde_json::json!([{"urls": ["stun:stun.example.com:3478"]}])),
    );
    assert_built(
        "11_connection_answer.json",
        cc::ConnectionAnswerAck::new(cc::ConnectionOutcome::new("sess_vector", "conn_browser")),
    );
    assert_built(
        "12_handoff_to_browser.json",
        cc::SessionAck::new(
            cc::SessionOutcome::new("sess_vector", "speaking")
                .with_connid("conn_browser")
                .with_retained_connid("conn_guest"),
        ),
    );
    assert_built(
        "13_connection_end.json",
        cc::ConnectionEndAck::new("conn_browser"),
    );
    assert_built(
        "14_conversation_event.json",
        cc::EventPush::new("sub_1", ended_event()),
    );
    assert_built(
        "15_subscription_ended.json",
        cc::SubscriptionEnded::new("sub_1", "expired", 14),
    );
}

/// Fields the profile does not define survive decode and re-encode, so a host
/// can add its own and a client can pass them through.
#[test]
fn host_fields_survive_a_round_trip() {
    let mut reply = cc::ConnectionEndAck::new("conn_browser");
    reply
        .extensions
        .insert("host_reason".into(), serde_json::json!("caller-left"));
    let wire = serde_json::to_value(&reply).unwrap();
    assert_eq!(wire["host_reason"], "caller-left");
    let decoded: cc::ConnectionEndAck = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(decoded.extensions["host_reason"], "caller-left");
    assert_eq!(serde_json::to_value(decoded).unwrap(), wire);

    let snapshot = serde_json::json!({
        "profile": cc::PROFILE, "state": "open", "participants": [], "cursor": 0,
        "events": [{"seq": 1, "cid": "conv_vector", "event_type": "x",
                    "created_at": "2026-01-01T00:00:00Z", "host_tag": 7}],
        "capabilities": {"operations": []}, "host_region": "eu"
    });
    let decoded: cc::Snapshot = serde_json::from_value(snapshot.clone()).unwrap();
    assert_eq!(decoded.extensions["host_region"], "eu");
    assert_eq!(decoded.events[0].extensions["host_tag"], 7);
    assert_eq!(serde_json::to_value(decoded).unwrap(), snapshot);
}
