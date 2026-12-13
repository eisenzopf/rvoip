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
