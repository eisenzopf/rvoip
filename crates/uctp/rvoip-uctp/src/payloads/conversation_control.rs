//! Typed payloads for the standard application profile `conversation-control/1`
//! (CONVERSATION_PROTOCOL.md §18).
//!
//! The profile rides on the generic application-profile mechanism (§17): a host
//! serves it by installing an [`crate::application::ApplicationHandler`] whose
//! `profile()` is [`PROFILE`]. Nothing here installs a handler or changes
//! dispatch; these are wire types plus [`parse_request`], which applies the
//! profile's envelope and payload rules and returns the error a host should
//! reply with.
//!
//! Every type is `#[non_exhaustive]`. Fields this revision does not define land
//! in the type's `extensions` map and are written back on serialization, so a
//! host may add its own fields to a reply and a later revision may add optional
//! ones without breaking a round trip. Reply types have `new` constructors that
//! fill in `profile` and the fixed values of this revision, plus `with_*`
//! setters for optional fields; set `extensions` directly to add host fields.
//! `Debug` prints only the type name: bodies, SDP, endpoints and notes are
//! content.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::fmt;

use crate::application::ApplicationError;
use crate::envelope::UctpEnvelope;
use crate::types::MessageType;

/// The profile name, as advertised in
/// `auth.challenge.server_capabilities.application_profiles` and carried in
/// every request's `payload.profile`.
pub const PROFILE: &str = "conversation-control/1";

/// Maximum recipients in one `message.send`.
pub const MAX_RECIPIENTS: usize = 32;
/// Maximum `message.send` body length in bytes.
pub const MAX_BODY_BYTES: usize = 16_000;
/// Maximum `msg_id` length in bytes.
pub const MAX_MSG_ID_BYTES: usize = 128;
/// Maximum events in one `conversation.snapshot` page.
pub const MAX_SNAPSHOT_EVENTS: usize = 500;
/// Maximum messages in one `message.history` page.
pub const MAX_HISTORY_MESSAGES: usize = 500;

macro_rules! name_only_debug {
    ($($type:ty),+ $(,)?) => {
        $(
            impl fmt::Debug for $type {
                fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                    formatter.write_str(stringify!($type))
                }
            }
        )+
    };
}

// ---------------------------------------------------------------- requests

/// A Participant to provision in `conversation.create`.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ParticipantSpec {
    pub alias: String,
    pub name: String,
    /// `owner`, `assistant`, or a host-defined role.
    pub role: String,
    /// Host-provisioned SMS address. Never chosen by later commands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sms: Option<String>,
    /// Host-provisioned SIP route. Never chosen by later commands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sip: Option<String>,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

/// `conversation.create` (no `cid`).
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CreateRequest {
    pub profile: String,
    pub participants: Vec<ParticipantSpec>,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

/// `conversation.subscribe`.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SubscribeRequest {
    pub profile: String,
    /// Return events after this journal cursor (default 0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<u64>,
    /// Ask for a live lease (`conversation.event` pushes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live: Option<bool>,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

/// `conversation.close` (no `sid` or `connid`).
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CloseRequest {
    pub profile: String,
    pub verification_note: String,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

/// `message.send`.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct MessageSendRequest {
    pub profile: String,
    pub msg_id: String,
    /// Explicit Participant IDs, never addresses.
    pub to: Vec<String>,
    pub body: String,
    /// Default `text/plain`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    /// `chat` (default) or `sms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<String>,
    /// A visible `msg_id` this message replies to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to_msg: Option<String>,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

impl MessageSendRequest {
    /// Effective content type.
    pub fn content_type(&self) -> &str {
        self.content_type.as_deref().unwrap_or("text/plain")
    }

    /// Effective delivery.
    pub fn delivery(&self) -> &str {
        self.delivery.as_deref().unwrap_or("chat")
    }
}

/// `message.history`.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct HistoryRequest {
    pub profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<u64>,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

/// `session.invite` (no `sid`).
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SessionInviteRequest {
    pub profile: String,
    /// Always `voice` in this revision.
    pub medium: String,
    /// One Participant ID; the host resolves its provisioned route.
    pub to: String,
    pub purpose: String,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

/// `session.update` kinds defined by this profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SessionUpdateKind {
    /// Prepare a browser Connection; the reply is a `connection.offer`.
    JoinBrowser,
    /// Make the answered browser Connection (`connid`) the speaking peer.
    HandoffToBrowser,
}

impl SessionUpdateKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::JoinBrowser => "join_browser",
            Self::HandoffToBrowser => "handoff_to_browser",
        }
    }
}

/// `substrate_setup` of a profile `connection.offer` / `connection.answer`.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SdpSetup {
    /// `offer` or `answer`.
    pub sdp_type: String,
    pub sdp: String,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

/// `connection.answer` (with `sid` and `connid`).
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConnectionAnswerRequest {
    pub profile: String,
    pub substrate_setup: SdpSetup,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

/// A validated `conversation-control/1` request.
#[derive(Clone)]
#[non_exhaustive]
pub enum Request {
    ConversationCreate(CreateRequest),
    ConversationSubscribe(SubscribeRequest),
    ConversationClose(CloseRequest),
    MessageSend(MessageSendRequest),
    MessageHistory(HistoryRequest),
    SessionInvite(SessionInviteRequest),
    SessionEnd,
    SessionUpdate(SessionUpdateKind),
    ConnectionAnswer(ConnectionAnswerRequest),
    ConnectionEnd,
}

impl Request {
    /// The operation name, equal to the request envelope's `type`.
    pub fn operation(&self) -> &'static str {
        match self {
            Self::ConversationCreate(_) => "conversation.create",
            Self::ConversationSubscribe(_) => "conversation.subscribe",
            Self::ConversationClose(_) => "conversation.close",
            Self::MessageSend(_) => "message.send",
            Self::MessageHistory(_) => "message.history",
            Self::SessionInvite(_) => "session.invite",
            Self::SessionEnd => "session.end",
            Self::SessionUpdate(_) => "session.update",
            Self::ConnectionAnswer(_) => "connection.answer",
            Self::ConnectionEnd => "connection.end",
        }
    }
}

impl fmt::Debug for Request {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Request({})", self.operation())
    }
}

fn invalid(reason: &str) -> ApplicationError {
    ApplicationError::new(400, reason)
}

fn decode<T: serde::de::DeserializeOwned>(env: &UctpEnvelope) -> Result<T, ApplicationError> {
    serde_json::from_value(env.payload.clone()).map_err(|_| invalid("invalid-payload"))
}

fn require(present: bool, reason: &str) -> Result<(), ApplicationError> {
    if present {
        Ok(())
    } else {
        Err(invalid(reason))
    }
}

/// Apply the profile's envelope and payload rules (§18) to a request whose
/// `payload.profile` selected this profile.
///
/// Returns the typed request, or the error the host replies with: `400` for an
/// invalid command and `501 unsupported-command` for an operation outside
/// `conversation-control/1`. Authorization, membership and state checks
/// (`403`, `409`, `429`, `503`) remain the host's.
pub fn parse_request(env: &UctpEnvelope) -> Result<Request, ApplicationError> {
    require(
        env.payload.get("profile").and_then(Value::as_str) == Some(PROFILE),
        "profile-mismatch",
    )?;
    let has_cid = env.cid.as_deref().is_some_and(|cid| !cid.is_empty());
    let has_sid = env.sid.as_deref().is_some_and(|sid| !sid.is_empty());
    let has_connid = env.connid.as_deref().is_some_and(|id| !id.is_empty());
    if env.msg_type == MessageType::ConversationCreate {
        require(!has_cid, "cid-not-allowed")?;
        let request: CreateRequest = decode(env)?;
        require(!request.participants.is_empty(), "participants-required")?;
        return Ok(Request::ConversationCreate(request));
    }
    let operation = match &env.msg_type {
        MessageType::Unknown(kind) if kind == "conversation.subscribe" => "conversation.subscribe",
        MessageType::ConversationClose => "conversation.close",
        MessageType::MessageSend => "message.send",
        MessageType::MessageHistory => "message.history",
        MessageType::SessionInvite => "session.invite",
        MessageType::SessionEnd => "session.end",
        MessageType::SessionUpdate => "session.update",
        MessageType::ConnectionAnswer => "connection.answer",
        MessageType::ConnectionEnd => "connection.end",
        _ => return Err(ApplicationError::new(501, "unsupported-command")),
    };
    require(has_cid, "cid-required")?;
    Ok(match operation {
        "conversation.subscribe" => Request::ConversationSubscribe(decode(env)?),
        "conversation.close" => {
            require(!has_sid && !has_connid, "binding-not-allowed")?;
            let request: CloseRequest = decode(env)?;
            require(
                !request.verification_note.trim().is_empty(),
                "verification-note-required",
            )?;
            Request::ConversationClose(request)
        }
        "message.send" => {
            let request: MessageSendRequest = decode(env)?;
            let distinct: HashSet<&String> = request.to.iter().collect();
            require(
                !request.to.is_empty()
                    && request.to.len() <= MAX_RECIPIENTS
                    && request.to.iter().all(|id| !id.is_empty())
                    && distinct.len() == request.to.len(),
                "invalid-recipients",
            )?;
            require(
                !request.msg_id.is_empty()
                    && request.msg_id.len() <= MAX_MSG_ID_BYTES
                    && request
                        .msg_id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
                "invalid-msg-id",
            )?;
            require(
                !request.body.is_empty() && request.body.len() <= MAX_BODY_BYTES,
                "invalid-body",
            )?;
            require(
                matches!(request.delivery(), "chat" | "sms"),
                "invalid-delivery",
            )?;
            require(
                request.delivery() != "sms" || request.content_type() == "text/plain",
                "sms-requires-text-plain",
            )?;
            Request::MessageSend(request)
        }
        "message.history" => Request::MessageHistory(decode(env)?),
        "session.invite" => {
            require(!has_sid, "sid-not-allowed")?;
            let request: SessionInviteRequest = decode(env)?;
            require(request.medium == "voice", "medium-must-be-voice")?;
            require(!request.to.is_empty(), "to-required")?;
            require(!request.purpose.is_empty(), "purpose-required")?;
            Request::SessionInvite(request)
        }
        "session.end" => {
            require(has_sid, "sid-required")?;
            Request::SessionEnd
        }
        "session.update" => {
            require(has_sid, "sid-required")?;
            match env.payload.get("kind").and_then(Value::as_str) {
                Some("join_browser") => Request::SessionUpdate(SessionUpdateKind::JoinBrowser),
                Some("handoff_to_browser") => {
                    require(has_connid, "connid-required")?;
                    Request::SessionUpdate(SessionUpdateKind::HandoffToBrowser)
                }
                _ => return Err(invalid("unknown-session-update-kind")),
            }
        }
        "connection.answer" => {
            require(has_sid && has_connid, "binding-required")?;
            let request: ConnectionAnswerRequest = decode(env)?;
            require(
                request.substrate_setup.sdp_type == "answer"
                    && !request.substrate_setup.sdp.is_empty(),
                "answer-sdp-required",
            )?;
            Request::ConnectionAnswer(request)
        }
        "connection.end" => {
            require(has_sid && has_connid, "binding-required")?;
            Request::ConnectionEnd
        }
        _ => unreachable!("operation table above"),
    })
}

// ---------------------------------------------------------------- replies

/// A provisioned Participant as the host reports it.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Member {
    pub participant_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    pub alias: String,
    pub name: String,
    pub role: String,
    /// Omitted for other Participants unless the caller is `owner` or `assistant`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sms: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sip: Option<String>,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

/// `conversation.opened` reply to `conversation.create` (carries the new `cid`).
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Opened {
    pub profile: String,
    pub participants: Vec<Member>,
    /// `persistent` in this revision.
    pub policy: String,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

/// One journal fact.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct JournalEvent {
    /// Ordered cursor value; may skip numbers.
    pub seq: u64,
    pub cid: String,
    pub event_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub payload: Value,
    pub created_at: String,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

/// A live lease returned by `conversation.subscribe` with `live: true`.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Subscription {
    pub id: String,
    /// RFC 3339; at most 30 s ahead and no later than token expiry.
    pub expires_at: String,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

/// `conversation.snapshot` reply to `conversation.subscribe`.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Snapshot {
    pub profile: String,
    /// `open` or `closed`.
    pub state: String,
    pub participants: Vec<Member>,
    pub events: Vec<JournalEvent>,
    pub cursor: u64,
    /// `operations` lists the supported operations; other keys are host-defined.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub capabilities: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription: Option<Subscription>,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

/// `conversation.event` push for a live lease.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct EventPush {
    pub profile: String,
    pub subscription_id: String,
    pub event: JournalEvent,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

/// `conversation.subscription_ended` best-effort push.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SubscriptionEnded {
    pub profile: String,
    pub subscription_id: String,
    pub reason: String,
    pub cursor: u64,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

/// `conversation.closed` reply to `conversation.close`.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Closed {
    pub profile: String,
    /// `closed`.
    pub state: String,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

/// One recipient's delivery of an accepted message.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Delivery {
    pub id: String,
    pub participant_id: String,
    /// `queued`, `sent`, `delivered`, `failed` or `unknown`.
    pub state: String,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

/// The accepted message in a `message.send` ack.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AcceptedMessage {
    pub msg_id: String,
    pub from: String,
    pub to: Vec<String>,
    pub body: String,
    pub content_type: String,
    pub delivery: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to_msg: Option<String>,
    /// `accepted`.
    pub state: String,
    pub deliveries: Vec<Delivery>,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

/// `ack` reply to `message.send`.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct MessageAccepted {
    pub profile: String,
    pub message: AcceptedMessage,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

/// One message in a history page.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct HistoryMessage {
    pub id: String,
    pub conversation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_participant: Option<String>,
    pub medium: String,
    pub body: String,
    pub state: String,
    pub created_at: String,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

/// `message.history` reply.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct HistoryPage {
    pub profile: String,
    pub messages: Vec<HistoryMessage>,
    pub cursor: u64,
    pub has_more: bool,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

/// Session result in a `session.invite`, `session.end` or
/// `session.update kind=handoff_to_browser` ack.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SessionOutcome {
    pub sid: String,
    /// `accepted`, `ended` or `speaking`.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub participant_id: Option<String>,
    /// For `handoff_to_browser`: the remote Connection kept in the call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retained_connid: Option<String>,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

/// `ack` carrying a [`SessionOutcome`].
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SessionAck {
    pub profile: String,
    pub session: SessionOutcome,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

/// `connection.offer` reply to `session.update kind=join_browser`.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct BrowserOffer {
    pub profile: String,
    pub sid: String,
    pub connid: String,
    /// `webrtc`.
    pub substrate: String,
    pub substrate_setup: SdpSetup,
    /// Client-facing ICE servers in `RTCIceServer` shape.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub ice_servers: Value,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

/// Connection result in a `connection.answer` ack.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConnectionOutcome {
    pub sid: String,
    pub connid: String,
    /// `answered`.
    pub state: String,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

/// `ack` reply to `connection.answer`.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConnectionAnswerAck {
    pub profile: String,
    pub connection: ConnectionOutcome,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

/// `ack` reply to `connection.end`.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConnectionEndAck {
    pub profile: String,
    pub connid: String,
    /// `ended`.
    pub state: String,
    /// Fields this revision does not define, such as host fields or optional
    /// fields of a later revision. Kept on re-serialization.
    #[serde(flatten)]
    pub extensions: Map<String, Value>,
}

// ------------------------------------------------------------ constructors

macro_rules! with_optional {
    ($($(#[$doc:meta])* $setter:ident => $field:ident),+ $(,)?) => {
        $(
            $(#[$doc])*
            #[must_use]
            pub fn $setter(mut self, value: impl Into<String>) -> Self {
                self.$field = Some(value.into());
                self
            }
        )+
    };
}

impl SdpSetup {
    pub fn new(sdp_type: impl Into<String>, sdp: impl Into<String>) -> Self {
        Self {
            sdp_type: sdp_type.into(),
            sdp: sdp.into(),
            extensions: Map::new(),
        }
    }

    /// `{sdp_type: "offer", sdp}`.
    pub fn offer(sdp: impl Into<String>) -> Self {
        Self::new("offer", sdp)
    }

    /// `{sdp_type: "answer", sdp}`.
    pub fn answer(sdp: impl Into<String>) -> Self {
        Self::new("answer", sdp)
    }
}

impl Member {
    pub fn new(
        participant_id: impl Into<String>,
        alias: impl Into<String>,
        name: impl Into<String>,
        role: impl Into<String>,
    ) -> Self {
        Self {
            participant_id: participant_id.into(),
            subject: None,
            alias: alias.into(),
            name: name.into(),
            role: role.into(),
            sms: None,
            sip: None,
            extensions: Map::new(),
        }
    }

    with_optional!(
        with_subject => subject,
        with_sms => sms,
        with_sip => sip,
    );
}

impl Opened {
    /// `conversation.opened` with `policy: "persistent"`.
    pub fn new(participants: Vec<Member>) -> Self {
        Self {
            profile: PROFILE.to_owned(),
            participants,
            policy: "persistent".to_owned(),
            extensions: Map::new(),
        }
    }
}

impl JournalEvent {
    /// An event with an empty object `payload`.
    pub fn new(
        seq: u64,
        cid: impl Into<String>,
        event_type: impl Into<String>,
        created_at: impl Into<String>,
    ) -> Self {
        Self {
            seq,
            cid: cid.into(),
            event_type: event_type.into(),
            request_id: None,
            payload: Value::Object(Map::new()),
            created_at: created_at.into(),
            extensions: Map::new(),
        }
    }

    with_optional!(with_request_id => request_id);

    #[must_use]
    pub fn with_payload(mut self, payload: Value) -> Self {
        self.payload = payload;
        self
    }
}

impl Subscription {
    pub fn new(id: impl Into<String>, expires_at: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            expires_at: expires_at.into(),
            extensions: Map::new(),
        }
    }
}

impl Snapshot {
    /// A snapshot whose `capabilities` lists `operations` and nothing else.
    pub fn new(
        state: impl Into<String>,
        participants: Vec<Member>,
        events: Vec<JournalEvent>,
        cursor: u64,
        operations: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        let operations: Vec<Value> = operations
            .into_iter()
            .map(|operation| Value::String(operation.into()))
            .collect();
        let mut capabilities = Map::new();
        capabilities.insert("operations".to_owned(), Value::Array(operations));
        Self {
            profile: PROFILE.to_owned(),
            state: state.into(),
            participants,
            events,
            cursor,
            capabilities: Value::Object(capabilities),
            subscription: None,
            extensions: Map::new(),
        }
    }

    /// Adds a host-defined capability next to `operations`.
    #[must_use]
    pub fn with_capability(mut self, key: impl Into<String>, value: Value) -> Self {
        if let Value::Object(capabilities) = &mut self.capabilities {
            capabilities.insert(key.into(), value);
        }
        self
    }

    #[must_use]
    pub fn with_subscription(mut self, subscription: Subscription) -> Self {
        self.subscription = Some(subscription);
        self
    }
}

impl EventPush {
    pub fn new(subscription_id: impl Into<String>, event: JournalEvent) -> Self {
        Self {
            profile: PROFILE.to_owned(),
            subscription_id: subscription_id.into(),
            event,
            extensions: Map::new(),
        }
    }
}

impl SubscriptionEnded {
    pub fn new(subscription_id: impl Into<String>, reason: impl Into<String>, cursor: u64) -> Self {
        Self {
            profile: PROFILE.to_owned(),
            subscription_id: subscription_id.into(),
            reason: reason.into(),
            cursor,
            extensions: Map::new(),
        }
    }
}

impl Closed {
    /// `conversation.closed` with `state: "closed"`.
    pub fn new() -> Self {
        Self {
            profile: PROFILE.to_owned(),
            state: "closed".to_owned(),
            extensions: Map::new(),
        }
    }
}

impl Default for Closed {
    fn default() -> Self {
        Self::new()
    }
}

impl Delivery {
    pub fn new(
        id: impl Into<String>,
        participant_id: impl Into<String>,
        state: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            participant_id: participant_id.into(),
            state: state.into(),
            extensions: Map::new(),
        }
    }
}

impl AcceptedMessage {
    /// The accepted form of `request`, sent by Participant `from`, with
    /// `state: "accepted"` and the effective `content_type` and `delivery`.
    pub fn from_request(
        request: &MessageSendRequest,
        from: impl Into<String>,
        deliveries: Vec<Delivery>,
    ) -> Self {
        Self {
            msg_id: request.msg_id.clone(),
            from: from.into(),
            to: request.to.clone(),
            body: request.body.clone(),
            content_type: request.content_type().to_owned(),
            delivery: request.delivery().to_owned(),
            in_reply_to_msg: request.in_reply_to_msg.clone(),
            state: "accepted".to_owned(),
            deliveries,
            extensions: Map::new(),
        }
    }
}

impl MessageAccepted {
    pub fn new(message: AcceptedMessage) -> Self {
        Self {
            profile: PROFILE.to_owned(),
            message,
            extensions: Map::new(),
        }
    }
}

impl HistoryMessage {
    pub fn new(
        id: impl Into<String>,
        conversation_id: impl Into<String>,
        medium: impl Into<String>,
        body: impl Into<String>,
        state: impl Into<String>,
        created_at: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            conversation_id: conversation_id.into(),
            from_participant: None,
            medium: medium.into(),
            body: body.into(),
            state: state.into(),
            created_at: created_at.into(),
            extensions: Map::new(),
        }
    }

    with_optional!(with_from_participant => from_participant);
}

impl HistoryPage {
    pub fn new(messages: Vec<HistoryMessage>, cursor: u64, has_more: bool) -> Self {
        Self {
            profile: PROFILE.to_owned(),
            messages,
            cursor,
            has_more,
            extensions: Map::new(),
        }
    }
}

impl SessionOutcome {
    pub fn new(sid: impl Into<String>, state: impl Into<String>) -> Self {
        Self {
            sid: sid.into(),
            state: state.into(),
            connid: None,
            participant_id: None,
            retained_connid: None,
            extensions: Map::new(),
        }
    }

    with_optional!(
        with_connid => connid,
        with_participant_id => participant_id,
        with_retained_connid => retained_connid,
    );
}

impl SessionAck {
    pub fn new(session: SessionOutcome) -> Self {
        Self {
            profile: PROFILE.to_owned(),
            session,
            extensions: Map::new(),
        }
    }
}

impl BrowserOffer {
    /// `connection.offer` with `substrate: "webrtc"` and no ICE servers.
    pub fn new(
        sid: impl Into<String>,
        connid: impl Into<String>,
        substrate_setup: SdpSetup,
    ) -> Self {
        Self {
            profile: PROFILE.to_owned(),
            sid: sid.into(),
            connid: connid.into(),
            substrate: "webrtc".to_owned(),
            substrate_setup,
            ice_servers: Value::Array(Vec::new()),
            extensions: Map::new(),
        }
    }

    /// Client-facing ICE servers, an array in `RTCIceServer` shape.
    #[must_use]
    pub fn with_ice_servers(mut self, ice_servers: Value) -> Self {
        self.ice_servers = ice_servers;
        self
    }
}

impl ConnectionOutcome {
    /// A Connection with `state: "answered"`.
    pub fn new(sid: impl Into<String>, connid: impl Into<String>) -> Self {
        Self {
            sid: sid.into(),
            connid: connid.into(),
            state: "answered".to_owned(),
            extensions: Map::new(),
        }
    }
}

impl ConnectionAnswerAck {
    pub fn new(connection: ConnectionOutcome) -> Self {
        Self {
            profile: PROFILE.to_owned(),
            connection,
            extensions: Map::new(),
        }
    }
}

impl ConnectionEndAck {
    /// `ack` with `state: "ended"`.
    pub fn new(connid: impl Into<String>) -> Self {
        Self {
            profile: PROFILE.to_owned(),
            connid: connid.into(),
            state: "ended".to_owned(),
            extensions: Map::new(),
        }
    }
}

name_only_debug!(
    ParticipantSpec,
    CreateRequest,
    SubscribeRequest,
    CloseRequest,
    MessageSendRequest,
    HistoryRequest,
    SessionInviteRequest,
    SdpSetup,
    ConnectionAnswerRequest,
    Member,
    Opened,
    JournalEvent,
    Subscription,
    Snapshot,
    EventPush,
    SubscriptionEnded,
    Closed,
    Delivery,
    AcceptedMessage,
    MessageAccepted,
    HistoryMessage,
    HistoryPage,
    SessionOutcome,
    SessionAck,
    BrowserOffer,
    ConnectionOutcome,
    ConnectionAnswerAck,
    ConnectionEndAck,
);
