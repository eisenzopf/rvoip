//! In-flight vCon builder, per INTERFACE_DESIGN §3.9 / §11.4.
//!
//! The builder keeps core-native identifiers while a Session is active.
//! At finalization its snapshot is converted into the canonical
//! `rvoip-vcon` model, validated, and serialized with serde.

use crate::identity::IdentityAssurance;
use crate::ids::{AttachmentId, ParticipantId, StreamId};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fmt;
use uuid::Uuid;

/// Opaque reference to a vCon document.
///
/// `RecordingComplete.vcon_ref` is `Local { uuid }` with the uuid of the
/// recording's Session vCon. That vCon is stored when the Session ends, and
/// may never be (see `Event::RecordingComplete`).
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum VconRef {
    /// Local store reference; the uuid resolves through whatever
    /// `VconStore` the orchestrator was built with.
    Local { uuid: Uuid },
    /// Future: HTTPS-resolvable vCon URI. Variant reserved; not
    /// constructed in v0.
    Url { url: String },
}

impl fmt::Debug for VconRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Local { .. } => "VconRef::Local",
            Self::Url { .. } => "VconRef::Url",
        })
    }
}

#[derive(Clone)]
pub struct VconParty {
    pub participant_id: ParticipantId,
    pub display_name: Option<String>,
    /// Decentralized identifier URI, if one was asserted for this party.
    pub did: Option<String>,
    /// STIR PASSporT in compact JWS form, if one was captured.
    pub stir: Option<String>,
    pub validation: IdentityAssurance,
}

impl fmt::Debug for VconParty {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VconParty")
            .field("display_name_present", &self.display_name.is_some())
            .field("did_present", &self.did.is_some())
            .field("stir_present", &self.stir.is_some())
            .field("validation_kind", &self.validation.kind())
            .finish()
    }
}

#[derive(Clone)]
pub struct VconDialog {
    pub kind: VconDialogKind,
    pub stream_id: Option<StreamId>,
    pub started: DateTime<Utc>,
    pub ended: Option<DateTime<Utc>>,
    pub parties: Vec<ParticipantId>,
    pub mediatype: Option<String>,
    /// Inline dialog content. Arbitrary bytes are encoded as base64url
    /// when the snapshot becomes a canonical vCon.
    pub body: Option<Bytes>,
    /// External dialog content. `content_hash` is required whenever
    /// this URL is present.
    pub url: Option<String>,
    pub content_hash: Option<String>,
}

impl fmt::Debug for VconDialog {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VconDialog")
            .field("kind", &self.kind)
            .field("stream_id_present", &self.stream_id.is_some())
            .field("started", &self.started)
            .field("ended", &self.ended)
            .field("party_count", &self.parties.len())
            .field("mediatype_present", &self.mediatype.is_some())
            .field("body_bytes", &self.body.as_ref().map_or(0, Bytes::len))
            .field("url_present", &self.url.is_some())
            .field("content_hash_present", &self.content_hash.is_some())
            .finish()
    }
}

#[derive(Clone)]
pub enum VconDialogKind {
    Audio,
    Video,
    Text,
    Transfer,
    Other(String),
}

impl fmt::Debug for VconDialogKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Audio => "Audio",
            Self::Video => "Video",
            Self::Text => "Text",
            Self::Transfer => "Transfer",
            Self::Other(_) => "Other",
        })
    }
}

#[derive(Clone)]
pub struct VconAnalysis {
    pub kind: VconAnalysisKind,
    /// Required by the vCon core schema.
    pub vendor: String,
    pub product: Option<String>,
    pub body: Bytes,
    pub mediatype: String,
}

impl fmt::Debug for VconAnalysis {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VconAnalysis")
            .field("kind", &self.kind)
            .field("vendor_present", &!self.vendor.is_empty())
            .field("product_present", &self.product.is_some())
            .field("body_bytes", &self.body.len())
            .field("mediatype_present", &!self.mediatype.is_empty())
            .finish()
    }
}

#[derive(Clone)]
pub enum VconAnalysisKind {
    Transcript,
    Sentiment,
    Summary,
    Other(String),
}

impl fmt::Debug for VconAnalysisKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Transcript => "Transcript",
            Self::Sentiment => "Sentiment",
            Self::Summary => "Summary",
            Self::Other(_) => "Other",
        })
    }
}

#[derive(Clone)]
pub struct VconAttachment {
    pub id: AttachmentId,
    /// Time the attachment was sent or exchanged.
    pub started: DateTime<Utc>,
    /// Party that contributed the attachment.
    pub party: ParticipantId,
    /// Dialog to which this attachment belongs.
    pub dialog: StreamId,
    pub mediatype: String,
    pub body: Bytes,
    pub purpose: Option<String>,
}

impl fmt::Debug for VconAttachment {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VconAttachment")
            .field("started", &self.started)
            .field("mediatype_present", &!self.mediatype.is_empty())
            .field("body_bytes", &self.body.len())
            .field("purpose_present", &self.purpose.is_some())
            .finish()
    }
}

#[derive(Clone)]
pub struct VconSnapshot {
    /// Stable document identity allocated when the active builder is created.
    pub uuid: Uuid,
    /// Stable creation time allocated with the document identity.
    pub created_at: DateTime<Utc>,
    pub parties: Vec<VconParty>,
    pub dialogs: Vec<VconDialog>,
    pub analyses: Vec<VconAnalysis>,
    pub attachments: Vec<VconAttachment>,
}

impl fmt::Debug for VconSnapshot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VconSnapshot")
            .field("uuid_version", &self.uuid.get_version_num())
            .field("created_at", &self.created_at)
            .field("party_count", &self.parties.len())
            .field("dialog_count", &self.dialogs.len())
            .field("analysis_count", &self.analyses.len())
            .field("attachment_count", &self.attachments.len())
            .finish()
    }
}

/// Append-only handle exposed by an active [`crate::Session`] for the
/// transcription pipeline / harness / SIP-signaling capture to write into.
/// Owned by the Session; validated, serialized, and persisted at session end.
pub trait VconBuilderHandle: Send + Sync {
    fn add_party(&self, party: VconParty);
    fn add_dialog(&self, dialog: VconDialog);
    fn add_analysis(&self, analysis: VconAnalysis);
    fn add_attachment(&self, attachment: VconAttachment);
    fn snapshot(&self) -> VconSnapshot;
}

/// P3 — default in-memory implementation of [`VconBuilderHandle`].
/// Bound to a Session by the Orchestrator on `start_session`;
/// finalized (snapshotted, validated, encoded as JSON, handed to
/// `VconStore`) on `end_session`. JWS signing remains an explicit
/// `rvoip-vcon` operation.
pub struct DefaultVconBuilder {
    inner: std::sync::Mutex<VconSnapshot>,
}

impl DefaultVconBuilder {
    pub fn new() -> Self {
        Self::with_identity(new_v8_uuid(), Utc::now())
    }

    /// The document uuid, fixed when the builder was created.
    pub fn uuid(&self) -> Uuid {
        self.inner.lock().expect("vcon builder lock poisoned").uuid
    }

    /// Create a builder with a caller-supplied document UUID.
    pub fn with_uuid(uuid: Uuid) -> Self {
        Self::with_identity(uuid, Utc::now())
    }

    /// Create a builder with an explicit identity and timestamp.
    ///
    /// This is useful when an upstream recorder owns the identifier or
    /// when deterministic fixtures need to retain their source timestamp.
    pub fn with_identity(uuid: Uuid, created_at: DateTime<Utc>) -> Self {
        Self {
            inner: std::sync::Mutex::new(VconSnapshot {
                uuid,
                created_at,
                parties: Vec::new(),
                dialogs: Vec::new(),
                analyses: Vec::new(),
                attachments: Vec::new(),
            }),
        }
    }
}

impl Default for DefaultVconBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl VconBuilderHandle for DefaultVconBuilder {
    fn add_party(&self, party: VconParty) {
        let mut snapshot = self.inner.lock().expect("vcon builder lock poisoned");
        if let Some(existing) = snapshot
            .parties
            .iter_mut()
            .find(|existing| existing.participant_id == party.participant_id)
        {
            if existing.display_name.is_none() {
                existing.display_name = party.display_name;
            }
            if existing.did.is_none() {
                existing.did = party.did;
            }
            if existing.stir.is_none() {
                existing.stir = party.stir;
            }
            if matches!(&existing.validation, IdentityAssurance::Anonymous)
                && !matches!(&party.validation, IdentityAssurance::Anonymous)
            {
                existing.validation = party.validation;
            }
            return;
        }
        snapshot.parties.push(party);
    }
    fn add_dialog(&self, dialog: VconDialog) {
        self.inner
            .lock()
            .expect("vcon builder lock poisoned")
            .dialogs
            .push(dialog);
    }
    fn add_analysis(&self, analysis: VconAnalysis) {
        self.inner
            .lock()
            .expect("vcon builder lock poisoned")
            .analyses
            .push(analysis);
    }
    fn add_attachment(&self, attachment: VconAttachment) {
        self.inner
            .lock()
            .expect("vcon builder lock poisoned")
            .attachments
            .push(attachment);
    }
    fn snapshot(&self) -> VconSnapshot {
        let g = self.inner.lock().expect("vcon builder lock poisoned");
        VconSnapshot {
            uuid: g.uuid,
            created_at: g.created_at,
            parties: g.parties.clone(),
            dialogs: g.dialogs.clone(),
            analyses: g.analyses.clone(),
            attachments: g.attachments.clone(),
        }
    }
}

fn new_v8_uuid() -> Uuid {
    // uuid's workspace feature set includes random v4 generation but does
    // not require its optional v8 feature. Start with cryptographically
    // random bytes, then set the RFC 9562 custom-version and RFC variant
    // bits explicitly.
    let mut bytes = *Uuid::new_v4().as_bytes();
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

#[cfg(feature = "vcon")]
impl TryFrom<&VconSnapshot> for rvoip_vcon::Vcon {
    type Error = rvoip_vcon::VconError;

    fn try_from(snapshot: &VconSnapshot) -> Result<Self, Self::Error> {
        use rvoip_vcon::{
            Analysis, Attachment, ContentEncoding, ContentHashes, Dialog, DialogKind, Party,
            PartyIndices, Vcon, VconError,
        };
        use std::collections::{HashMap, HashSet};

        let invalid = |message: String| VconError::Invalid(message);

        let mut party_indices = HashMap::with_capacity(snapshot.parties.len());
        let mut parties = Vec::with_capacity(snapshot.parties.len());
        for (index, party) in snapshot.parties.iter().enumerate() {
            let index = u32::try_from(index)
                .map_err(|_| invalid("vCon contains more than u32::MAX parties".into()))?;
            if party_indices
                .insert(party.participant_id.clone(), index)
                .is_some()
            {
                return Err(invalid(format!(
                    "duplicate participant {} in vCon snapshot",
                    party.participant_id
                )));
            }
            parties.push(Party {
                uuid: Some(party.participant_id.to_string()),
                name: party.display_name.clone(),
                did: party.did.clone(),
                stir: party.stir.clone(),
                validation: Some(party.validation.kind().to_owned()),
                ..Party::default()
            });
        }

        // Index all dialogs first so attachments may reference a dialog
        // regardless of their relative insertion order.
        let mut dialog_indices = HashMap::with_capacity(snapshot.dialogs.len());
        for (index, dialog) in snapshot.dialogs.iter().enumerate() {
            if let Some(stream_id) = &dialog.stream_id {
                let index = u32::try_from(index)
                    .map_err(|_| invalid("vCon contains more than u32::MAX dialogs".into()))?;
                if dialog_indices.insert(stream_id.clone(), index).is_some() {
                    return Err(invalid(format!(
                        "duplicate stream {} in vCon snapshot",
                        stream_id
                    )));
                }
            }
        }

        let mut dialogs = Vec::with_capacity(snapshot.dialogs.len() + 1);
        let mut recording_members = Vec::new();
        for dialog in &snapshot.dialogs {
            let kind = match &dialog.kind {
                VconDialogKind::Audio | VconDialogKind::Video => DialogKind::Recording,
                VconDialogKind::Text => DialogKind::Text,
                VconDialogKind::Transfer => DialogKind::Transfer,
                VconDialogKind::Other(kind) => {
                    return Err(invalid(format!(
                        "unsupported core dialog kind {kind:?}; declare a vCon extension instead"
                    )));
                }
            };

            let duration = match dialog.ended {
                Some(ended) if ended < dialog.started => {
                    return Err(invalid(
                        "vCon dialog ended before its start timestamp".into(),
                    ));
                }
                Some(ended) => {
                    let micros = (ended - dialog.started)
                        .num_microseconds()
                        .ok_or_else(|| invalid("vCon dialog duration overflowed".into()))?;
                    Some(micros as f64 / 1_000_000.0)
                }
                None => None,
            };

            let referenced_parties = dialog
                .parties
                .iter()
                .map(|participant_id| {
                    party_indices.get(participant_id).copied().ok_or_else(|| {
                        invalid(format!(
                            "dialog references unknown participant {}",
                            participant_id
                        ))
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;

            let body = dialog
                .body
                .as_ref()
                .map(|body| serde_json::Value::String(rvoip_vcon::encode_base64url(body.as_ref())));
            let encoding = body.as_ref().map(|_| ContentEncoding::Base64Url);
            let output_index = u32::try_from(dialogs.len())
                .map_err(|_| invalid("vCon contains more than u32::MAX dialogs".into()))?;
            if kind == DialogKind::Recording {
                recording_members.push((
                    output_index,
                    dialog.started,
                    dialog.ended,
                    referenced_parties.clone(),
                ));
            }

            dialogs.push(Dialog {
                kind,
                start: dialog.started,
                duration,
                parties: (!referenced_parties.is_empty())
                    .then_some(PartyIndices::Many(referenced_parties)),
                mediatype: dialog.mediatype.clone(),
                body,
                encoding,
                url: dialog.url.clone(),
                content_hash: dialog.content_hash.clone().map(ContentHashes::One),
                ..Dialog::default()
            });
        }

        // Every core snapshot represents one Session. When that Session has
        // several recording files, append a recording-set after the source
        // dialogs so their indices (and attachment references) stay stable.
        if recording_members.len() > 1 {
            let set_index = u32::try_from(dialogs.len())
                .map_err(|_| invalid("vCon contains more than u32::MAX dialogs".into()))?;
            let start = recording_members
                .iter()
                .map(|(_, start, _, _)| *start)
                .min()
                .expect("recording members is non-empty");
            let duration = if recording_members
                .iter()
                .all(|(_, _, ended, _)| ended.is_some())
            {
                let ended = recording_members
                    .iter()
                    .filter_map(|(_, _, ended, _)| ended.as_ref())
                    .max()
                    .expect("all recording members have an end");
                let micros = (*ended - start)
                    .num_microseconds()
                    .ok_or_else(|| invalid("vCon recording-set duration overflowed".into()))?;
                Some(micros as f64 / 1_000_000.0)
            } else {
                None
            };

            let mut seen_parties = HashSet::new();
            let mut set_parties = Vec::new();
            for (_, _, _, parties) in &recording_members {
                for party in parties {
                    if seen_parties.insert(*party) {
                        set_parties.push(*party);
                    }
                }
            }
            let recordings = recording_members
                .iter()
                .map(|(index, _, _, _)| *index)
                .collect::<Vec<_>>();
            for recording in &recordings {
                dialogs[*recording as usize].recording_set = Some(set_index);
            }
            dialogs.push(Dialog {
                kind: DialogKind::RecordingSet,
                start,
                duration,
                parties: (!set_parties.is_empty()).then_some(PartyIndices::Many(set_parties)),
                recordings,
                ..Dialog::default()
            });
        }

        let analysis = snapshot
            .analyses
            .iter()
            .map(|item| {
                let kind = match &item.kind {
                    VconAnalysisKind::Transcript => "transcript",
                    VconAnalysisKind::Sentiment => "sentiment",
                    VconAnalysisKind::Summary => "summary",
                    VconAnalysisKind::Other(kind) => kind,
                };
                Analysis {
                    kind: kind.to_owned(),
                    vendor: item.vendor.clone(),
                    product: item.product.clone(),
                    mediatype: Some(item.mediatype.clone()),
                    body: Some(serde_json::Value::String(rvoip_vcon::encode_base64url(
                        item.body.as_ref(),
                    ))),
                    encoding: Some(ContentEncoding::Base64Url),
                    ..Analysis::default()
                }
            })
            .collect();

        let attachments = snapshot
            .attachments
            .iter()
            .map(|item| {
                let party = party_indices.get(&item.party).copied().ok_or_else(|| {
                    invalid(format!(
                        "attachment {} references unknown participant {}",
                        item.id, item.party
                    ))
                })?;
                let dialog = dialog_indices.get(&item.dialog).copied().ok_or_else(|| {
                    invalid(format!(
                        "attachment {} references unknown dialog {}",
                        item.id, item.dialog
                    ))
                })?;
                Ok(Attachment {
                    purpose: item.purpose.clone(),
                    start: item.started,
                    party,
                    dialog,
                    mediatype: Some(item.mediatype.clone()),
                    body: Some(serde_json::Value::String(rvoip_vcon::encode_base64url(
                        item.body.as_ref(),
                    ))),
                    encoding: Some(ContentEncoding::Base64Url),
                    ..Attachment::default()
                })
            })
            .collect::<Result<Vec<_>, VconError>>()?;

        let vcon = Vcon {
            uuid: snapshot.uuid,
            vcon: Some("0.4.0".into()),
            created_at: snapshot.created_at,
            parties,
            dialog: dialogs,
            analysis,
            attachments,
            ..Vcon::default()
        };
        vcon.validate()?;
        Ok(vcon)
    }
}

/// Convert, validate, and serialize a Session snapshot into an unsigned
/// canonical vCon document.
#[cfg(feature = "vcon")]
pub fn encode_snapshot(snapshot: &VconSnapshot) -> Result<bytes::Bytes, rvoip_vcon::VconError> {
    let vcon = rvoip_vcon::Vcon::try_from(snapshot)?;
    Ok(bytes::Bytes::from(serde_json::to_vec(&vcon)?))
}

/// Name of the RVoIP sibling-Session grouping vCon extension.
///
/// The extension is declared in `extensions` (never in `critical`: a
/// reader that does not understand it can still process the vCon) and
/// carries one top-level [`CONVERSATION_PARAMETER`] object. Because it is
/// a member of the vCon itself, it is inside any JWS payload signed over
/// that vCon. The reserved core `group` member is not used.
pub const CONVERSATION_EXTENSION: &str = "rvoip-conversation";

/// Top-level vCon parameter that holds the [`CONVERSATION_EXTENSION`]
/// object.
pub const CONVERSATION_PARAMETER: &str = "rvoip_conversation";

/// Version of the [`CONVERSATION_EXTENSION`] semantics emitted by this
/// crate.
///
/// Version 1 object members:
///
/// - `version` (integer, required): `1`.
/// - `conversation` (string, required): an opaque, tenant-keyed handle
///   for the logical Conversation. Every Session vCon of one Conversation
///   carries the same value, whatever its medium (voice, chat, SMS,
///   email, social). It is unpadded base64url of
///   HMAC-SHA-256(link key, domain-separated tenant and Conversation ids).
/// - `session` (string, required): an opaque handle for the Session this
///   vCon records, derived the same way from the tenant, Conversation and
///   Session ids.
/// - `related` (array of strings, optional): `sha512-` content hashes of
///   prior or related vCons, for example the document a redacted or
///   amended successor replaces.
///
/// Privacy rule for cross-domain export: local tenant, Conversation and
/// Session ids never appear. Handles are keyed with a per-tenant secret
/// ([`ConversationLinkKey`]) and bound to the tenant id, so equal local ids
/// in different tenants yield unrelated handles, and a recipient without
/// the key cannot recover or enumerate local ids. Documents keep the
/// relationship when exported alone, out of order, redacted, or amended.
pub const CONVERSATION_EXTENSION_VERSION: u32 = 1;

const LINK_HANDLE_BYTES: usize = 32;
const MAX_RELATED_HASHES: usize = 64;
const RELATED_HASH_PREFIX: &str = "sha512-";
const SHA512_BYTES: usize = 64;

/// Secret key used to derive [`VconConversationLink`] handles.
///
/// Choose one key per tenant (or per trust domain that may correlate its
/// own Conversations) and keep it stable: rotating the key changes the
/// handles of every vCon emitted afterwards. The key is never serialized,
/// its `Debug` output is redacted, and its bytes are cleared on drop.
#[derive(Clone)]
pub struct ConversationLinkKey {
    bytes: [u8; 32],
}

impl ConversationLinkKey {
    /// Wrap 32 bytes of caller-held secret key material.
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self { bytes }
    }
}

impl fmt::Debug for ConversationLinkKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ConversationLinkKey(<redacted>)")
    }
}

impl Drop for ConversationLinkKey {
    fn drop(&mut self) {
        for byte in &mut self.bytes {
            // SAFETY: `byte` is a valid, aligned, exclusive reference.
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

/// Portable sibling-Session grouping carried by the
/// [`CONVERSATION_EXTENSION`] vCon extension.
#[derive(Clone, PartialEq, Eq)]
pub struct VconConversationLink {
    version: u32,
    conversation: String,
    session: String,
    related: Vec<String>,
}

impl fmt::Debug for VconConversationLink {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VconConversationLink")
            .field("version", &self.version)
            .field("related_count", &self.related.len())
            .finish()
    }
}

impl VconConversationLink {
    /// Derive the link for one Session of a tenant's Conversation.
    pub fn derive(
        key: &ConversationLinkKey,
        tenant_id: &crate::ids::TenantId,
        conversation_id: &crate::ids::ConversationId,
        session_id: &crate::ids::SessionId,
    ) -> Self {
        let conversation = link_handle(
            key,
            b"conversation",
            &[tenant_id.as_str(), conversation_id.as_str()],
        );
        let session = link_handle(
            key,
            b"session",
            &[
                tenant_id.as_str(),
                conversation_id.as_str(),
                session_id.as_str(),
            ],
        );
        Self {
            version: CONVERSATION_EXTENSION_VERSION,
            conversation,
            session,
            related: Vec::new(),
        }
    }

    /// Record a prior or related vCon by its `sha512-` content hash, for
    /// example the document a redacted or amended successor replaces.
    /// Duplicate hashes are ignored.
    pub fn with_related(mut self, content_hash: impl Into<String>) -> Self {
        let content_hash = content_hash.into();
        if !self.related.contains(&content_hash) {
            self.related.push(content_hash);
        }
        self
    }

    /// Extension semantics version.
    pub fn version(&self) -> u32 {
        self.version
    }

    /// Opaque Conversation handle shared by every sibling Session vCon.
    pub fn conversation_handle(&self) -> &str {
        &self.conversation
    }

    /// Opaque handle of the Session this vCon records.
    pub fn session_handle(&self) -> &str {
        &self.session
    }

    /// Content hashes of prior or related vCons.
    pub fn related(&self) -> &[String] {
        &self.related
    }

    /// Whether two links belong to the same logical Conversation.
    pub fn same_conversation(&self, other: &Self) -> bool {
        self.version == other.version && self.conversation == other.conversation
    }
}

#[cfg(feature = "vcon")]
impl VconConversationLink {
    /// Declare the extension on `vcon` and set its parameter, replacing
    /// any previous value.
    pub fn apply_to(&self, vcon: &mut rvoip_vcon::Vcon) -> Result<(), rvoip_vcon::VconError> {
        self.check()?;
        if !vcon
            .extensions
            .iter()
            .any(|name| name == CONVERSATION_EXTENSION)
        {
            vcon.extensions.push(CONVERSATION_EXTENSION.to_owned());
        }
        let mut object = serde_json::Map::new();
        object.insert("version".into(), self.version.into());
        object.insert("conversation".into(), self.conversation.clone().into());
        object.insert("session".into(), self.session.clone().into());
        if !self.related.is_empty() {
            object.insert("related".into(), self.related.clone().into());
        }
        vcon.extra
            .insert(CONVERSATION_PARAMETER.to_owned(), object.into());
        Ok(())
    }

    /// Read the link from a vCon.
    ///
    /// Returns `Ok(None)` when the vCon carries no link, and an error when
    /// the link is malformed, undeclared, or of an unsupported version.
    pub fn from_vcon(vcon: &rvoip_vcon::Vcon) -> Result<Option<Self>, rvoip_vcon::VconError> {
        use rvoip_vcon::VconError;
        let invalid =
            |message: &str| VconError::Invalid(format!("{CONVERSATION_PARAMETER}: {message}"));
        let Some(value) = vcon.extra.get(CONVERSATION_PARAMETER) else {
            return Ok(None);
        };
        if !vcon
            .extensions
            .iter()
            .any(|name| name == CONVERSATION_EXTENSION)
        {
            return Err(invalid("parameter present but extension not declared"));
        }
        let object = value
            .as_object()
            .ok_or_else(|| invalid("must be a JSON object"))?;
        let version = object
            .get("version")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| invalid("version must be an unsigned integer"))?;
        if version != u64::from(CONVERSATION_EXTENSION_VERSION) {
            return Err(invalid("unsupported version"));
        }
        let handle = |name: &str| {
            object
                .get(name)
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| invalid("handles must be strings"))
        };
        let related = match object.get("related") {
            None => Vec::new(),
            Some(serde_json::Value::Array(items)) => items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| invalid("related entries must be strings"))
                })
                .collect::<Result<Vec<_>, _>>()?,
            Some(_) => return Err(invalid("related must be an array")),
        };
        let link = Self {
            version: CONVERSATION_EXTENSION_VERSION,
            conversation: handle("conversation")?,
            session: handle("session")?,
            related,
        };
        link.check()?;
        Ok(Some(link))
    }

    fn check(&self) -> Result<(), rvoip_vcon::VconError> {
        let invalid = |message: &str| {
            rvoip_vcon::VconError::Invalid(format!("{CONVERSATION_PARAMETER}: {message}"))
        };
        if self.version != CONVERSATION_EXTENSION_VERSION {
            return Err(invalid("unsupported version"));
        }
        if decoded_len(&self.conversation) != Some(LINK_HANDLE_BYTES)
            || decoded_len(&self.session) != Some(LINK_HANDLE_BYTES)
        {
            return Err(invalid("handles must be 32-byte base64url values"));
        }
        if self.related.len() > MAX_RELATED_HASHES {
            return Err(invalid("too many related hashes"));
        }
        let mut seen = std::collections::HashSet::new();
        for hash in &self.related {
            let valid =
                hash.strip_prefix(RELATED_HASH_PREFIX).and_then(decoded_len) == Some(SHA512_BYTES);
            if !valid {
                return Err(invalid("related entries must be sha512- content hashes"));
            }
            if !seen.insert(hash) {
                return Err(invalid("related entries must be unique"));
            }
        }
        Ok(())
    }
}

/// Convert, validate, and serialize a Session snapshot into an unsigned
/// canonical vCon that carries the [`CONVERSATION_EXTENSION`] link.
#[cfg(feature = "vcon")]
pub fn encode_snapshot_with_conversation_link(
    snapshot: &VconSnapshot,
    link: &VconConversationLink,
) -> Result<bytes::Bytes, rvoip_vcon::VconError> {
    let mut vcon = rvoip_vcon::Vcon::try_from(snapshot)?;
    link.apply_to(&mut vcon)?;
    vcon.validate()?;
    Ok(bytes::Bytes::from(serde_json::to_vec(&vcon)?))
}

fn decoded_len(value: &str) -> Option<usize> {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(value)
        .ok()
        .map(|bytes| bytes.len())
}

/// HMAC-SHA-256 (RFC 2104) over a domain-separated, length-prefixed
/// encoding of `fields`, returned as unpadded base64url.
fn link_handle(key: &ConversationLinkKey, label: &[u8], fields: &[&str]) -> String {
    use base64::Engine as _;
    let mut message = Vec::new();
    message.extend_from_slice(CONVERSATION_EXTENSION.as_bytes());
    message.extend_from_slice(b"/v1\0");
    message.extend_from_slice(label);
    message.push(0);
    for field in fields {
        message.extend_from_slice(&(field.len() as u64).to_be_bytes());
        message.extend_from_slice(field.as_bytes());
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hmac_sha256(&key.bytes, &message))
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    const BLOCK: usize = 64;
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|byte| byte ^ 0x36));
    inner.update(message);
    let inner = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(block.map(|byte| byte ^ 0x5c));
    outer.update(inner);
    let mut out = [0u8; 32];
    out.copy_from_slice(&outer.finalize());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vcon_ref_local_roundtrips_through_json() {
        let uuid = Uuid::nil();
        let v = VconRef::Local { uuid };
        let json = serde_json::to_value(&v).expect("encode");
        assert_eq!(json["kind"], "local");
        assert_eq!(json["uuid"], uuid.to_string());
        let back: VconRef = serde_json::from_value(json).expect("decode");
        assert_eq!(v, back);
    }

    #[test]
    fn vcon_ref_url_roundtrips_through_json() {
        let v = VconRef::Url {
            url: "https://vcons.example/abc123".into(),
        };
        let json = serde_json::to_value(&v).expect("encode");
        assert_eq!(json["kind"], "url");
        let back: VconRef = serde_json::from_value(json).expect("decode");
        assert_eq!(v, back);
    }

    #[test]
    fn builder_retains_caller_supplied_identity() {
        let uuid = Uuid::nil();
        let created_at = DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap();
        let snapshot = DefaultVconBuilder::with_identity(uuid, created_at).snapshot();
        assert_eq!(snapshot.uuid, uuid);
        assert_eq!(snapshot.created_at, created_at);
    }

    #[test]
    fn duplicate_party_updates_fill_missing_metadata_without_downgrading() {
        let builder = DefaultVconBuilder::new();
        let participant_id = ParticipantId::new();
        builder.add_party(VconParty {
            participant_id: participant_id.clone(),
            display_name: None,
            did: None,
            stir: None,
            validation: IdentityAssurance::Anonymous,
        });
        builder.add_party(VconParty {
            participant_id: participant_id.clone(),
            display_name: Some("Alice".into()),
            did: Some("did:example:alice".into()),
            stir: Some("header.payload.signature".into()),
            validation: IdentityAssurance::DtlsFingerprint {
                algorithm: "sha-256".into(),
                value: "AA:BB".into(),
            },
        });
        builder.add_party(VconParty {
            participant_id,
            display_name: None,
            did: None,
            stir: None,
            validation: IdentityAssurance::Anonymous,
        });

        let snapshot = builder.snapshot();
        assert_eq!(snapshot.parties.len(), 1);
        assert_eq!(snapshot.parties[0].display_name.as_deref(), Some("Alice"));
        assert_eq!(
            snapshot.parties[0].did.as_deref(),
            Some("did:example:alice")
        );
        assert_eq!(
            snapshot.parties[0].stir.as_deref(),
            Some("header.payload.signature")
        );
        assert_eq!(snapshot.parties[0].validation.kind(), "dtls-fingerprint");
    }

    mod conversation_link {
        use super::*;
        use crate::ids::{ConversationId, SessionId, TenantId};

        fn key(seed: u8) -> ConversationLinkKey {
            ConversationLinkKey::from_bytes([seed; 32])
        }

        #[test]
        fn hmac_sha256_matches_rfc_4231_test_cases() {
            let tag = hmac_sha256(&[0x0b; 20], b"Hi There");
            assert_eq!(
                tag.iter().map(|b| format!("{b:02x}")).collect::<String>(),
                "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
            );
            // Key longer than the block size is hashed first (test case 6).
            let tag = hmac_sha256(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First",
            );
            assert_eq!(
                tag.iter().map(|b| format!("{b:02x}")).collect::<String>(),
                "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
            );
        }

        #[test]
        fn sibling_sessions_share_a_conversation_handle() {
            let tenant = TenantId::from_string("tenant-a");
            let conversation = ConversationId::from_string("conv-1");
            let voice = VconConversationLink::derive(
                &key(1),
                &tenant,
                &conversation,
                &SessionId::from_string("voice"),
            );
            let chat = VconConversationLink::derive(
                &key(1),
                &tenant,
                &conversation,
                &SessionId::from_string("chat"),
            );
            assert!(voice.same_conversation(&chat));
            assert_ne!(voice.session_handle(), chat.session_handle());
            assert_eq!(voice.version(), CONVERSATION_EXTENSION_VERSION);
        }

        #[test]
        fn colliding_local_ids_in_other_tenants_are_unlinkable() {
            let conversation = ConversationId::from_string("conv-1");
            let session = SessionId::from_string("sess-1");
            let a = VconConversationLink::derive(
                &key(1),
                &TenantId::from_string("tenant-a"),
                &conversation,
                &session,
            );
            let b_own_key = VconConversationLink::derive(
                &key(2),
                &TenantId::from_string("tenant-b"),
                &conversation,
                &session,
            );
            // Even a key shared by mistake stays tenant-bound.
            let b_shared_key = VconConversationLink::derive(
                &key(1),
                &TenantId::from_string("tenant-b"),
                &conversation,
                &session,
            );
            for other in [&b_own_key, &b_shared_key] {
                assert!(!a.same_conversation(other));
                assert_ne!(a.session_handle(), other.session_handle());
            }
        }

        #[test]
        fn length_prefixing_prevents_field_boundary_collisions() {
            let session = SessionId::from_string("s");
            let a = VconConversationLink::derive(
                &key(1),
                &TenantId::from_string("ab"),
                &ConversationId::from_string("c"),
                &session,
            );
            let b = VconConversationLink::derive(
                &key(1),
                &TenantId::from_string("a"),
                &ConversationId::from_string("bc"),
                &session,
            );
            assert!(!a.same_conversation(&b));
        }

        #[test]
        fn debug_output_redacts_key_and_handles() {
            let link = VconConversationLink::derive(
                &key(7),
                &TenantId::from_string("tenant-secret"),
                &ConversationId::from_string("conv-secret"),
                &SessionId::from_string("sess-secret"),
            );
            let key_debug = format!("{:?}", key(7));
            assert!(!key_debug.contains('7'));
            let link_debug = format!("{link:?}");
            assert!(!link_debug.contains(link.conversation_handle()));
            assert!(!link_debug.contains(link.session_handle()));
        }

        #[cfg(feature = "vcon")]
        fn session_vcon(link: &VconConversationLink) -> rvoip_vcon::Vcon {
            let builder = DefaultVconBuilder::new();
            let participant_id = ParticipantId::new();
            builder.add_party(VconParty {
                participant_id: participant_id.clone(),
                display_name: Some("Alice".into()),
                did: None,
                stir: None,
                validation: IdentityAssurance::Anonymous,
            });
            builder.add_dialog(VconDialog {
                kind: VconDialogKind::Text,
                stream_id: None,
                started: Utc::now(),
                ended: None,
                parties: vec![participant_id],
                mediatype: Some("text/plain".into()),
                body: Some(Bytes::from_static(b"hello")),
                url: None,
                content_hash: None,
            });
            let bytes = encode_snapshot_with_conversation_link(&builder.snapshot(), link)
                .expect("encode with link");
            serde_json::from_slice(&bytes).expect("decode vcon")
        }

        #[cfg(feature = "vcon")]
        #[test]
        fn link_is_emitted_as_a_declared_non_critical_extension() {
            let link = VconConversationLink::derive(
                &key(1),
                &TenantId::from_string("tenant-a"),
                &ConversationId::from_string("conv-1"),
                &SessionId::from_string("sess-1"),
            );
            let vcon = session_vcon(&link);
            assert_eq!(vcon.extensions, vec![CONVERSATION_EXTENSION.to_owned()]);
            assert!(vcon.critical.is_empty());
            let json = serde_json::to_value(&vcon).unwrap();
            assert!(json.get("group").is_none());
            let object = &json[CONVERSATION_PARAMETER];
            assert_eq!(object["version"], 1);
            assert_eq!(object["conversation"], link.conversation_handle());
            assert!(object.get("related").is_none());
            // Nothing local leaks into the exported document.
            let text = json.to_string();
            for local in ["tenant-a", "conv-1", "sess-1"] {
                assert!(!text.contains(local), "{local} leaked");
            }
            assert_eq!(
                VconConversationLink::from_vcon(&vcon).unwrap().as_ref(),
                Some(&link)
            );
        }

        #[cfg(feature = "vcon")]
        #[test]
        fn documents_resolve_to_one_conversation_in_any_order_and_after_redaction() {
            let tenant = TenantId::from_string("tenant-a");
            let conversation = ConversationId::from_string("conv-1");
            let links = ["voice", "sms", "email"].map(|session| {
                VconConversationLink::derive(
                    &key(1),
                    &tenant,
                    &conversation,
                    &SessionId::from_string(session),
                )
            });
            let mut documents: Vec<Vec<u8>> = links
                .iter()
                .map(|link| serde_json::to_vec(&session_vcon(link)).unwrap())
                .collect();

            // Redacted successor of the voice vCon references its
            // predecessor and keeps the same link.
            let original: rvoip_vcon::Vcon = serde_json::from_slice(&documents[0]).unwrap();
            let original_hash = rvoip_vcon::content_hash(&documents[0]);
            let mut redacted = original.clone();
            redacted.uuid = Uuid::new_v4();
            redacted.dialog[0].body = None;
            redacted.dialog[0].encoding = None;
            redacted.redacted = Some(rvoip_vcon::Redacted {
                uuid: Some(original.uuid),
                kind: "pii".into(),
                ..rvoip_vcon::Redacted::default()
            });
            VconConversationLink::from_vcon(&original)
                .unwrap()
                .unwrap()
                .with_related(original_hash.clone())
                .apply_to(&mut redacted)
                .unwrap();
            redacted.validate().unwrap();
            documents.push(serde_json::to_vec(&redacted).unwrap());

            // Partial, reordered export: drop the SMS vCon, reverse.
            documents.remove(1);
            documents.reverse();
            let parsed: Vec<VconConversationLink> = documents
                .iter()
                .map(|bytes| {
                    let vcon: rvoip_vcon::Vcon = serde_json::from_slice(bytes).unwrap();
                    VconConversationLink::from_vcon(&vcon).unwrap().unwrap()
                })
                .collect();
            assert!(parsed.iter().all(|link| link.same_conversation(&links[0])));
            let successor = &parsed[0];
            assert_eq!(successor.session_handle(), links[0].session_handle());
            assert_eq!(successor.related(), &[original_hash]);
        }

        #[cfg(feature = "vcon")]
        #[test]
        fn link_changes_alter_the_signed_payload_bytes() {
            // JWS signs the serialized vCon, so the link is covered by any
            // signature over it: changing the handle changes those bytes.
            let link = VconConversationLink::derive(
                &key(1),
                &TenantId::from_string("t"),
                &ConversationId::from_string("c"),
                &SessionId::from_string("s"),
            );
            let mut vcon = session_vcon(&link);
            let before = serde_json::to_vec(&vcon).unwrap();
            VconConversationLink::derive(
                &key(1),
                &TenantId::from_string("t"),
                &ConversationId::from_string("other"),
                &SessionId::from_string("s"),
            )
            .apply_to(&mut vcon)
            .unwrap();
            assert_eq!(vcon.extensions.len(), 1);
            assert_ne!(before, serde_json::to_vec(&vcon).unwrap());
        }

        #[cfg(feature = "vcon")]
        #[test]
        fn malformed_links_are_rejected() {
            let link = VconConversationLink::derive(
                &key(1),
                &TenantId::from_string("t"),
                &ConversationId::from_string("c"),
                &SessionId::from_string("s"),
            );
            let good = session_vcon(&link);
            let cases: Vec<Box<dyn Fn(&mut rvoip_vcon::Vcon)>> = vec![
                Box::new(|v| v.extensions.clear()),
                Box::new(|v| {
                    v.extra.get_mut(CONVERSATION_PARAMETER).unwrap()["version"] = 2.into();
                }),
                Box::new(|v| {
                    v.extra.get_mut(CONVERSATION_PARAMETER).unwrap()["conversation"] =
                        "short".into();
                }),
                Box::new(|v| {
                    v.extra.get_mut(CONVERSATION_PARAMETER).unwrap()["session"] = 5.into();
                }),
                Box::new(|v| {
                    v.extra.get_mut(CONVERSATION_PARAMETER).unwrap()["related"] =
                        serde_json::json!(["sha256-abc"]);
                }),
                Box::new(|v| {
                    let hash = rvoip_vcon::content_hash(b"x");
                    v.extra.get_mut(CONVERSATION_PARAMETER).unwrap()["related"] =
                        serde_json::json!([hash, hash]);
                }),
                Box::new(|v| {
                    let many: Vec<String> = (0..=MAX_RELATED_HASHES)
                        .map(|i| rvoip_vcon::content_hash(i.to_string()))
                        .collect();
                    v.extra.get_mut(CONVERSATION_PARAMETER).unwrap()["related"] = many.into();
                }),
                Box::new(|v| {
                    v.extra
                        .insert(CONVERSATION_PARAMETER.into(), serde_json::json!("x"));
                }),
            ];
            for (index, mutate) in cases.iter().enumerate() {
                let mut vcon = good.clone();
                mutate(&mut vcon);
                assert!(
                    VconConversationLink::from_vcon(&vcon).is_err(),
                    "case {index} accepted"
                );
            }
            let mut without = good.clone();
            without.extra.remove(CONVERSATION_PARAMETER);
            assert!(VconConversationLink::from_vcon(&without).unwrap().is_none());
        }
    }
}
