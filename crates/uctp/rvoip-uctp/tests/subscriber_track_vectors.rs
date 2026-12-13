//! Wire vectors for server-initiated renegotiation and `connection.update`
//! action `subscriber-track` (CONVERSATION_PROTOCOL.md §7.7), shared with
//! `sdk/uctp-js/test/subscriber-track.test.mjs`.
//!
//! The vectors pin the wire format for the WebSocket+WebRTC fallback before
//! the adapter emits it. Every envelope is parsed through the crate's own
//! envelope and payload types.
use rvoip_uctp::{
    envelope::UctpEnvelope,
    payloads::{connection::ConnectionUpdate, control::Error as ErrorPayload},
    types::MessageType,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

type Check<T> = Result<T, String>;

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

fn sdp_of(setup: &Value) -> Check<String> {
    if setup["kind"] != "websocket+webrtc" {
        return Err("substrate-kind".into());
    }
    setup["sdp"]
        .as_str()
        .filter(|sdp| !sdp.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "substrate-sdp-empty".into())
}

struct Track {
    mid: String,
    ssrc: u64,
    removed: bool,
}

fn validate_track(update: &ConnectionUpdate) -> Check<Track> {
    if update.streams.len() != 1 || update.streams[0].is_empty() {
        return Err("streams-not-one".into());
    }
    let details = &update.details;
    let mid = details["mid"]
        .as_str()
        .filter(|mid| !mid.is_empty())
        .ok_or("invalid-mid")?;
    let ssrc = details["ssrc"]
        .as_u64()
        .filter(|ssrc| *ssrc <= u64::from(u32::MAX))
        .ok_or("invalid-ssrc")?;
    details["stream_local_id"]
        .as_u64()
        .filter(|id| *id <= u64::from(u16::MAX))
        .ok_or("invalid-stream-local-id")?;
    let removed = match details.get("removed") {
        None => false,
        Some(flag) => flag.as_bool().ok_or("removed-not-boolean")?,
    };
    Ok(Track {
        mid: mid.to_owned(),
        ssrc,
        removed,
    })
}

/// Checks one exchange and returns the server's outcome.
fn check_exchange(steps: &[Value]) -> Check<Option<&'static str>> {
    let mut offers: HashMap<String, String> = HashMap::new();
    let mut announced: HashSet<String> = HashSet::new();
    let mut client_offers: HashMap<String, bool> = HashMap::new();
    let mut refused: HashSet<String> = HashSet::new();
    let (mut pending, mut applied): (Option<String>, Option<String>) = (None, None);
    let (mut unsupported, mut outcome) = (false, None);
    for step in steps {
        let frame: UctpEnvelope =
            serde_json::from_value(step["envelope"].clone()).map_err(|_| "malformed-envelope")?;
        let update: Option<ConnectionUpdate> = if frame.msg_type == MessageType::ConnectionUpdate {
            Some(serde_json::from_value(frame.payload.clone()).map_err(|_| "malformed-payload")?)
        } else {
            None
        };
        let action = update.as_ref().map(|u| u.action.as_str());
        // `null` counts as absent, as in the JavaScript checker.
        let setup = update
            .as_ref()
            .and_then(|u| u.details.get("substrate_setup"))
            .filter(|setup| !setup.is_null());
        let reply_to = frame.in_reply_to.clone();
        if step["from"] == "server" {
            match action {
                Some("renegotiate-media") => {
                    if let Some(to) = reply_to {
                        if client_offers.get(&to) == Some(&true) {
                            return Err("server-answered-colliding-offer".into());
                        }
                        continue;
                    }
                    let sdp = sdp_of(setup.ok_or("reoffer-missing-setup")?)?;
                    offers.insert(frame.id.clone(), sdp);
                    pending = Some(frame.id.clone());
                }
                Some("subscriber-track") => {
                    let track = validate_track(update.as_ref().unwrap())?;
                    if unsupported {
                        return Err("announce-after-unsupported".into());
                    }
                    if pending.is_some() {
                        return Err("announce-before-answer".into());
                    }
                    let sdp = applied.as_deref().ok_or("announce-without-offer")?;
                    let section = media_section(sdp, &track.mid).ok_or("mid-not-in-offer")?;
                    if track.removed {
                        if !section.contains(&"a=inactive") {
                            return Err("removed-mline-not-inactive".into());
                        }
                    } else {
                        let ssrc = format!("a=ssrc:{} ", track.ssrc);
                        if !section.contains(&"a=sendonly") {
                            return Err("added-mline-not-sendonly".into());
                        }
                        if !section.iter().any(|line| line.starts_with(&ssrc)) {
                            return Err("ssrc-not-in-offer".into());
                        }
                    }
                    announced.insert(frame.id.clone());
                    outcome = Some(if track.removed { "removed" } else { "added" });
                }
                _ if frame.msg_type == MessageType::Error
                    && reply_to
                        .as_ref()
                        .is_some_and(|to| client_offers.get(to) == Some(&true)) =>
                {
                    let error: ErrorPayload = serde_json::from_value(frame.payload.clone())
                        .map_err(|_| "malformed-payload")?;
                    if error.code != 409 {
                        return Err("glare-refusal-not-409".into());
                    }
                    refused.insert(reply_to.unwrap());
                }
                _ => return Err("unexpected-server-envelope".into()),
            }
            continue;
        }
        if action == Some("subscriber-track") {
            return Err("client-sent-subscriber-track".into());
        }
        match reply_to {
            None => {
                if action != Some("renegotiate-media") {
                    return Err("unexpected-client-envelope".into());
                }
                sdp_of(setup.ok_or("client-offer-missing-setup")?)?;
                client_offers.insert(frame.id.clone(), pending.is_some());
            }
            Some(to) if pending.as_deref() == Some(to.as_str()) => {
                pending = None;
                if frame.msg_type == MessageType::Error {
                    let error: ErrorPayload = serde_json::from_value(frame.payload.clone())
                        .map_err(|_| "malformed-payload")?;
                    if matches!(error.code, 488 | 501) {
                        unsupported = true;
                        outcome = Some("unsupported");
                    } else {
                        outcome = Some("rejected");
                    }
                } else if action == Some("renegotiate-media") {
                    sdp_of(setup.ok_or("answer-missing-setup")?)?;
                    applied = offers.get(&to).cloned();
                } else if frame.msg_type == MessageType::Ack {
                    unsupported = true;
                    outcome = Some("unsupported");
                } else {
                    return Err("unexpected-reoffer-reply".into());
                }
            }
            Some(to) if announced.contains(&to) => {
                if frame.msg_type != MessageType::Ack {
                    return Err("announcement-not-acked".into());
                }
            }
            Some(_) => return Err("uncorrelated-reply".into()),
        }
    }
    for (id, collided) in &client_offers {
        if *collided && !refused.contains(id) {
            return Err("colliding-offer-not-refused".into());
        }
    }
    Ok(outcome)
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
    assert_eq!(files.len(), 34, "vector file count in {}", dir.display());
    for file in files {
        let vector: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let name = vector["name"].as_str().unwrap();
        let steps = vector["steps"].as_array().unwrap();
        // Every envelope survives a round trip through the crate's types.
        for step in steps {
            let frame: UctpEnvelope = serde_json::from_value(step["envelope"].clone()).unwrap();
            assert_eq!(
                serde_json::to_value(&frame).unwrap(),
                step["envelope"],
                "{name}"
            );
        }
        let result = check_exchange(steps);
        if vector["valid"] == true {
            let outcome = result.unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(outcome, vector["outcome"].as_str(), "{name}");
        } else {
            let expected = vector["error"]
                .as_str()
                .unwrap_or_else(|| panic!("{name}: invalid vectors name an error key"));
            assert_eq!(result.expect_err(name), expected, "{name}");
        }
    }
}
