//! Wire vectors for `connection.update` action `subscriber-track`
//! (CONVERSATION_PROTOCOL.md §7.7), shared with `sdk/uctp-js`.
//!
//! No adapter emits the action yet; this suite pins the wire format through
//! the crate's own envelope and `ConnectionUpdate` payload types so the
//! WebRTC fallback implementation has a fixed target.
use rvoip_uctp::{
    envelope::UctpEnvelope, payloads::connection::ConnectionUpdate, types::MessageType,
};
use serde_json::Value;
use std::path::PathBuf;

const ACTION: &str = "subscriber-track";

/// Lines of the SDP media section whose `a=mid` equals `mid`.
fn media_section<'a>(sdp: &'a str, mid: &str) -> Option<Vec<&'a str>> {
    let mut sections: Vec<Vec<&str>> = Vec::new();
    for line in sdp.split("\r\n") {
        if line.starts_with("m=") {
            sections.push(Vec::new());
        }
        if let Some(section) = sections.last_mut() {
            section.push(line);
        }
    }
    let wanted = format!("a=mid:{mid}");
    sections
        .into_iter()
        .find(|lines| lines.contains(&wanted.as_str()))
}

fn validate_setup(setup: &Value) -> Result<&str, String> {
    if setup["kind"] != "websocket+webrtc" {
        return Err("substrate_setup.kind must be websocket+webrtc".into());
    }
    setup["sdp"]
        .as_str()
        .filter(|sdp| !sdp.is_empty())
        .ok_or_else(|| "substrate_setup.sdp must be a nonempty string".into())
}

fn validate_announce(env: &UctpEnvelope) -> Result<ConnectionUpdate, String> {
    if env.msg_type != MessageType::ConnectionUpdate {
        return Err("type must be connection.update".into());
    }
    if env.connid.as_deref().is_none_or(str::is_empty) {
        return Err("connid is required".into());
    }
    let update: ConnectionUpdate =
        serde_json::from_value(env.payload.clone()).map_err(|e| e.to_string())?;
    if update.action != ACTION {
        return Err("action must be subscriber-track".into());
    }
    if update.streams.len() != 1 || update.streams[0].is_empty() {
        return Err("streams must have exactly one entry".into());
    }
    let details = &update.details;
    let op = details["op"].as_str().unwrap_or_default();
    if op != "add" && op != "remove" {
        return Err("op must be add or remove".into());
    }
    let mid = details["mid"]
        .as_str()
        .filter(|mid| !mid.is_empty())
        .ok_or("mid must be a nonempty string")?;
    let ssrc = details["ssrc"]
        .as_u64()
        .filter(|ssrc| *ssrc <= u64::from(u32::MAX))
        .ok_or("ssrc must be an unsigned 32-bit integer")?;
    details["stream_local_id"]
        .as_u64()
        .filter(|id| *id <= u64::from(u16::MAX))
        .ok_or("stream_local_id must be an unsigned 16-bit integer")?;
    if let Some(kind) = details.get("kind") {
        if !matches!(kind.as_str(), Some("audio" | "video" | "screenshare")) {
            return Err("kind must be audio, video or screenshare".into());
        }
    }
    if let Some(from) = details.get("from_participant") {
        if from.as_str().is_none_or(str::is_empty) {
            return Err("from_participant must be a nonempty string".into());
        }
    }
    if let Some(setup) = details.get("substrate_setup") {
        let sdp = validate_setup(setup)?;
        let section = media_section(sdp, mid).ok_or("sdp has no m-line for mid")?;
        let ok = if op == "add" {
            let prefix = format!("a=ssrc:{ssrc} ");
            section.iter().any(|line| line.starts_with(&prefix))
        } else {
            section.contains(&"a=inactive")
        };
        if !ok {
            return Err(format!("sdp m-line for mid does not match {op}"));
        }
    }
    Ok(update)
}

/// Classify the client's correlated reply the way a server must act on it.
fn reply_outcome(
    announce: &UctpEnvelope,
    update: &ConnectionUpdate,
    reply: &UctpEnvelope,
) -> Result<&'static str, String> {
    if reply.in_reply_to.as_deref() != Some(announce.id.as_str()) {
        return Err("reply must correlate to the announcement".into());
    }
    let offered = update.details.get("substrate_setup").is_some();
    match reply.msg_type {
        MessageType::Error => Ok("rejected"),
        // A peer that does not know the action acks it; with an offer
        // outstanding that means subscriber tracks are unsupported.
        MessageType::Ack => Ok(if offered {
            "unsupported"
        } else {
            "acknowledged"
        }),
        MessageType::ConnectionUpdate => {
            let answer: ConnectionUpdate =
                serde_json::from_value(reply.payload.clone()).map_err(|e| e.to_string())?;
            if !offered {
                return Err("an SDP answer requires an offer".into());
            }
            if answer.action != ACTION || answer.streams != update.streams {
                return Err("answer must repeat the action and streams".into());
            }
            validate_setup(&answer.details["substrate_setup"])?;
            Ok("answered")
        }
        _ => Err("reply must be ack, error or connection.update".into()),
    }
}

#[test]
fn subscriber_track_vectors() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/vectors/subscriber_track");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    files.sort();
    assert!(
        files.len() >= 21,
        "vector files missing from {}",
        dir.display()
    );
    for file in files {
        let vector: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let name = vector["name"].as_str().unwrap();
        let announce: UctpEnvelope = serde_json::from_value(vector["announce"].clone()).unwrap();
        // Every vector survives an envelope round trip unchanged.
        assert_eq!(
            serde_json::to_value(&announce).unwrap(),
            vector["announce"],
            "{name}"
        );
        let result = validate_announce(&announce);
        if vector["valid"] != true {
            assert!(result.is_err(), "{name}: accepted an invalid announcement");
            continue;
        }
        let update = result.unwrap_or_else(|e| panic!("{name}: {e}"));
        if let Some(reply) = vector.get("reply") {
            let reply: UctpEnvelope = serde_json::from_value(reply.clone()).unwrap();
            let outcome =
                reply_outcome(&announce, &update, &reply).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(outcome, vector["reply_outcome"], "{name}");
        }
    }
}
