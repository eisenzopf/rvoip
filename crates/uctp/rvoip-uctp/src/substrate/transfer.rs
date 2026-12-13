//! Call transfer support shared by the UCTP substrate adapters.
//!
//! CONVERSATION_PROTOCOL.md §7.4 carries transfer as `connection.update`
//! with `action = "transfer"`. The `details` object names the target:
//!
//! ```json
//! { "target": { "uri": "sip:alice@example.com" } }
//! { "target": { "session": "sess_..." } }
//! { "target": { "connection": "conn_..." }, "replaces": "conn_..." }
//! ```
//!
//! A Connection target is an attended transfer: `replaces` names the consult
//! Connection that the transferred party replaces. The receiver reports
//! progress with `connection.update` and `action = "transfer-status"`, whose
//! `details` carry `{ "status_code": 202, "reason": "Accepted" }` with
//! SIP-style codes: 202 accepted, other 1xx progress, other 2xx success, 3xx
//! and above failure.

use std::fmt;

use rvoip_core::error::{Result as CoreResult, RvoipError};
use serde_json::{json, Map, Value};
use tokio::sync::mpsc;

use crate::envelope::UctpEnvelope;
use crate::payloads::connection::ConnectionUpdate;
use crate::types::MessageType;

/// `connection.update` action that asks the receiver to transfer a Connection.
pub const TRANSFER_ACTION: &str = "transfer";
/// `connection.update` action that reports the progress of a transfer.
pub const TRANSFER_STATUS_ACTION: &str = "transfer-status";

/// Largest accepted target URI or identifier, in bytes.
pub const MAX_TRANSFER_TARGET_BYTES: usize = 2048;
/// Largest accepted transfer-status reason, in bytes.
pub const MAX_TRANSFER_REASON_BYTES: usize = 256;

/// The target of a UCTP transfer, as named on the wire.
///
/// Identifiers are wire strings: the receiver resolves them against the
/// Sessions and Connections it knows.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum UctpTransferTarget {
    /// Transfer to a URI, such as a SIP or tel URI.
    Uri(String),
    /// Transfer into an existing Session.
    Session(String),
    /// Transfer to the party on an existing Connection.
    Connection(String),
}

impl fmt::Debug for UctpTransferTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Uri(_) => "Uri([redacted])",
            Self::Session(_) => "Session([redacted])",
            Self::Connection(_) => "Connection([redacted])",
        })
    }
}

/// A transfer request: the target and, for an attended transfer, the consult
/// Connection it replaces.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct UctpTransferRequest {
    /// Where the Connection is transferred to.
    pub target: UctpTransferTarget,
    /// The consult Connection that the transferred party replaces. Present
    /// only for an attended transfer.
    pub replaces: Option<String>,
}

impl fmt::Debug for UctpTransferRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UctpTransferRequest")
            .field("target", &self.target)
            .field("attended", &self.replaces.is_some())
            .finish()
    }
}

/// Why a transfer `details` object was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TransferDetailsError {
    /// `details.target` is missing or names no known target kind.
    MissingTarget,
    /// `details.target` names more than one target kind.
    AmbiguousTarget,
    /// A target or `replaces` value is empty, not a string or too large.
    InvalidValue,
    /// `replaces` was given for a target that is not a Connection.
    UnexpectedReplaces,
}

impl fmt::Display for TransferDetailsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::MissingTarget => "transfer target missing",
            Self::AmbiguousTarget => "transfer target ambiguous",
            Self::InvalidValue => "transfer target value invalid",
            Self::UnexpectedReplaces => "replaces is only valid for a connection target",
        })
    }
}

impl std::error::Error for TransferDetailsError {}

fn valid_value(value: &Value) -> Result<String, TransferDetailsError> {
    match value.as_str() {
        Some(text) if !text.is_empty() && text.len() <= MAX_TRANSFER_TARGET_BYTES => {
            Ok(text.to_owned())
        }
        _ => Err(TransferDetailsError::InvalidValue),
    }
}

impl UctpTransferRequest {
    /// A blind transfer to `target`.
    pub fn blind(target: UctpTransferTarget) -> Self {
        Self {
            target,
            replaces: None,
        }
    }

    /// An attended transfer to the party on the consult Connection
    /// `consult`, which the transferred party replaces.
    pub fn attended(consult: impl Into<String>) -> Self {
        let consult = consult.into();
        Self {
            target: UctpTransferTarget::Connection(consult.clone()),
            replaces: Some(consult),
        }
    }

    /// Whether this is an attended transfer.
    pub fn is_attended(&self) -> bool {
        self.replaces.is_some()
    }

    /// The `connection.update` `details` object for this request.
    pub fn to_details(&self) -> Value {
        let target = match &self.target {
            UctpTransferTarget::Uri(uri) => json!({ "uri": uri }),
            UctpTransferTarget::Session(sid) => json!({ "session": sid }),
            UctpTransferTarget::Connection(connid) => json!({ "connection": connid }),
        };
        let mut details = Map::new();
        details.insert("target".into(), target);
        if let Some(replaces) = &self.replaces {
            details.insert("replaces".into(), Value::String(replaces.clone()));
        }
        Value::Object(details)
    }

    /// Parse a `connection.update` `details` object.
    pub fn from_details(details: &Value) -> Result<Self, TransferDetailsError> {
        let target = details
            .get("target")
            .and_then(Value::as_object)
            .ok_or(TransferDetailsError::MissingTarget)?;
        let mut found = None;
        for (key, kind) in [
            (
                "uri",
                UctpTransferTarget::Uri as fn(String) -> UctpTransferTarget,
            ),
            ("session", UctpTransferTarget::Session),
            ("connection", UctpTransferTarget::Connection),
        ] {
            if let Some(value) = target.get(key) {
                if found.is_some() {
                    return Err(TransferDetailsError::AmbiguousTarget);
                }
                found = Some(kind(valid_value(value)?));
            }
        }
        let target = found.ok_or(TransferDetailsError::MissingTarget)?;
        let replaces = match details.get("replaces") {
            None | Some(Value::Null) => None,
            Some(value) => {
                if !matches!(target, UctpTransferTarget::Connection(_)) {
                    return Err(TransferDetailsError::UnexpectedReplaces);
                }
                Some(valid_value(value)?)
            }
        };
        Ok(Self { target, replaces })
    }
}

/// Build the `connection.update` envelope that asks the peer to transfer
/// `wire_connid`.
pub fn transfer_envelope(
    sid: &str,
    wire_connid: &str,
    request: &UctpTransferRequest,
) -> UctpEnvelope {
    connection_update(sid, wire_connid, TRANSFER_ACTION, request.to_details())
}

/// Build the `connection.update` envelope that reports transfer progress.
pub fn transfer_status_envelope(
    sid: &str,
    wire_connid: &str,
    status_code: u16,
    reason: &str,
) -> UctpEnvelope {
    connection_update(
        sid,
        wire_connid,
        TRANSFER_STATUS_ACTION,
        json!({ "status_code": status_code, "reason": reason }),
    )
}

/// Validate `request` and send it to the peer as `connection.update`
/// `action = "transfer"`. Success means only that the request was queued
/// for the peer; the peer reports progress with `transfer-status`.
pub async fn send_transfer_request(
    out_tx: &mpsc::Sender<UctpEnvelope>,
    sid: &str,
    wire_connid: &str,
    request: &UctpTransferRequest,
) -> CoreResult<()> {
    UctpTransferRequest::from_details(&request.to_details())
        .map_err(|error| RvoipError::Adapter(format!("invalid UCTP transfer: {error}")))?;
    out_tx
        .send(transfer_envelope(sid, wire_connid, request))
        .await
        .map_err(|_| RvoipError::Adapter("peer signaling channel closed".into()))
}

/// Transfer state of one route: the latest transfer request the peer made,
/// kept until the application takes it, and whether a transfer this side
/// asked for is still outstanding.
///
/// A peer-supplied request is untrusted input: its target and `replaces`
/// come straight from the wire. The application must check that the peer
/// may transfer this Connection to that target before acting on it.
///
/// An empty slot is a small inline lock and allocates nothing; a request is
/// boxed only when a peer actually asks for a transfer, so routes that never
/// transfer pay no allocation. The slot belongs to the route entry it lives
/// in: a clone starts empty rather than sharing the original's request.
#[derive(Default)]
pub struct PeerTransferRequestSlot {
    slot: parking_lot::Mutex<Option<Box<UctpTransferRequest>>>,
    outbound: std::sync::atomic::AtomicBool,
}

impl Clone for PeerTransferRequestSlot {
    /// A new, empty slot.
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl fmt::Debug for PeerTransferRequestSlot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PeerTransferRequestSlot")
            .field("pending", &self.slot.lock().is_some())
            .finish()
    }
}

impl PeerTransferRequestSlot {
    /// An empty slot. Allocates nothing.
    pub fn new() -> Self {
        Self::default()
    }

    /// Store `request`, replacing any earlier one that was not taken.
    pub fn set(&self, request: UctpTransferRequest) {
        *self.slot.lock() = Some(Box::new(request));
    }

    /// Take the stored request, leaving the slot empty. The request is
    /// untrusted: authorize it before acting on it.
    pub fn take(&self) -> Option<UctpTransferRequest> {
        self.slot.lock().take().map(|request| *request)
    }

    /// Record that this side sent a transfer request on the route.
    pub fn begin_outbound(&self) {
        self.outbound
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Forget an outbound transfer, for example after a failed send.
    pub fn end_outbound(&self) {
        self.outbound
            .store(false, std::sync::atomic::Ordering::Release);
    }

    /// Whether a `transfer-status` with `status_code` answers an outstanding
    /// transfer. A final status (anything but `1xx` and `202 Accepted`) ends
    /// it. Returns `false` for an unsolicited status, which callers drop.
    pub fn observe_outbound_status(&self, status_code: u16) -> bool {
        use std::sync::atomic::Ordering;
        let interim = status_code == 202 || (100..200).contains(&status_code);
        if interim {
            self.outbound.load(Ordering::Acquire)
        } else {
            self.outbound.swap(false, Ordering::AcqRel)
        }
    }
}

/// Map a `transfer-status` code to the transport-neutral status.
pub fn transfer_status_from_code(
    status_code: u16,
    reason: String,
) -> rvoip_core::adapter::TransferStatus {
    use rvoip_core::adapter::TransferStatus;
    match status_code {
        202 => TransferStatus::Accepted,
        100..=199 => TransferStatus::Progress {
            status_code,
            reason,
        },
        200..=299 => TransferStatus::Completed {
            status_code,
            reason,
        },
        _ => TransferStatus::Failed {
            status_code,
            reason,
        },
    }
}

/// Parse `transfer-status` details into a status code (100–699) and reason.
pub fn parse_transfer_status(details: &Value) -> Option<(u16, String)> {
    let code = details.get("status_code")?.as_u64()?;
    let code = u16::try_from(code)
        .ok()
        .filter(|c| (100..=699).contains(c))?;
    let reason = match details.get("reason") {
        None | Some(Value::Null) => String::new(),
        Some(value) => value
            .as_str()
            .filter(|r| r.len() <= MAX_TRANSFER_REASON_BYTES)?
            .to_owned(),
    };
    Some((code, reason))
}

fn connection_update(sid: &str, wire_connid: &str, action: &str, details: Value) -> UctpEnvelope {
    let payload = ConnectionUpdate {
        action: action.into(),
        streams: Vec::new(),
        codec_preferences: Vec::new(),
        details,
    };
    UctpEnvelope::new(
        MessageType::ConnectionUpdate,
        serde_json::to_value(payload).expect("ConnectionUpdate is serializable"),
    )
    .with_sid(sid.to_owned())
    .with_connid(wire_connid.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_transfer_slot_is_inline_and_lazy() {
        // A lock word, a pointer and a flag: nothing allocated until a peer
        // asks for a transfer.
        assert!(std::mem::size_of::<PeerTransferRequestSlot>() <= 3 * std::mem::size_of::<usize>());
        let slot = PeerTransferRequestSlot::new();
        assert!(slot.take().is_none());
        let request =
            UctpTransferRequest::blind(UctpTransferTarget::Uri("sip:bob@example.com".into()));
        slot.set(request.clone());
        assert!(slot.clone().take().is_none(), "a clone starts empty");
        assert_eq!(slot.take(), Some(request));
        assert!(slot.take().is_none());
    }

    #[test]
    fn transfer_status_needs_an_outstanding_transfer() {
        let slot = PeerTransferRequestSlot::new();
        assert!(!slot.observe_outbound_status(200), "unsolicited status");
        slot.begin_outbound();
        assert!(slot.observe_outbound_status(202));
        assert!(slot.observe_outbound_status(180));
        assert!(slot.observe_outbound_status(200), "final status ends it");
        assert!(!slot.observe_outbound_status(200));
        slot.begin_outbound();
        slot.end_outbound();
        assert!(!slot.observe_outbound_status(486));
    }

    #[test]
    fn details_round_trip() {
        for request in [
            UctpTransferRequest::blind(UctpTransferTarget::Uri("sip:a@example.com".into())),
            UctpTransferRequest::blind(UctpTransferTarget::Session("sess_1".into())),
            UctpTransferRequest::attended("conn_9"),
        ] {
            let parsed = UctpTransferRequest::from_details(&request.to_details()).unwrap();
            assert_eq!(parsed, request);
        }
        assert!(UctpTransferRequest::attended("conn_9").is_attended());
    }

    #[test]
    fn rejects_bad_details() {
        use TransferDetailsError::*;
        let cases = [
            (json!(null), MissingTarget),
            (json!({ "target": {} }), MissingTarget),
            (json!({ "target": { "uri": "" } }), InvalidValue),
            (json!({ "target": { "uri": 7 } }), InvalidValue),
            (
                json!({ "target": { "uri": "x".repeat(MAX_TRANSFER_TARGET_BYTES + 1) } }),
                InvalidValue,
            ),
            (
                json!({ "target": { "uri": "sip:a", "session": "s" } }),
                AmbiguousTarget,
            ),
            (
                json!({ "target": { "uri": "sip:a" }, "replaces": "conn_1" }),
                UnexpectedReplaces,
            ),
        ];
        for (details, expected) in cases {
            assert_eq!(UctpTransferRequest::from_details(&details), Err(expected));
        }
    }

    #[test]
    fn status_parsing() {
        assert_eq!(
            parse_transfer_status(&json!({ "status_code": 200, "reason": "OK" })),
            Some((200, "OK".into()))
        );
        assert_eq!(
            parse_transfer_status(&json!({ "status_code": 180 })),
            Some((180, String::new()))
        );
        assert_eq!(parse_transfer_status(&json!({ "status_code": 99 })), None);
        assert_eq!(parse_transfer_status(&json!({ "status_code": 700 })), None);
        assert_eq!(parse_transfer_status(&json!({ "reason": "x" })), None);
    }

    #[test]
    fn debug_redacts_targets() {
        let rendered = format!(
            "{:?}",
            UctpTransferRequest::blind(UctpTransferTarget::Uri("sip:secret@x".into()))
        );
        assert!(!rendered.contains("secret"), "{rendered}");
    }
}
