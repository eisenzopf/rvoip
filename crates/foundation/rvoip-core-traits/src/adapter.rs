use crate::capability::CapabilityDescriptor;
use crate::connection::{Connection, Direction, Transport};
use crate::data::DataMessage;
use crate::identity::{AuthenticatedPrincipal, IdentityAssurance, Jwk, PrincipalOwnershipKey};
use crate::ids::{ConnectionId, ParticipantId, PlaybackId, SessionId, TransferAttemptId};
use crate::stream::QualitySnapshot;
use std::any::Any;
use std::fmt;
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::oneshot;
use zeroize::Zeroize;

/// Maximum UTF-8 size of an adapter-owned inbound routing hint.
pub const MAX_INBOUND_ROUTING_HINT_BYTES: usize = 2_048;
/// Maximum number of ordered metadata fields retained for one inbound leg.
pub const MAX_INBOUND_METADATA_FIELDS: usize = 32;
/// Maximum UTF-8 size of one inbound metadata field name.
pub const MAX_INBOUND_METADATA_NAME_BYTES: usize = 128;
/// Maximum UTF-8 size of one inbound metadata field value.
pub const MAX_INBOUND_METADATA_VALUE_BYTES: usize = 4_096;
/// Maximum aggregate UTF-8 size of inbound metadata names and values.
pub const MAX_INBOUND_METADATA_BYTES: usize = 16 * 1_024;
/// Maximum UTF-8 size of a trusted signaling identity assertion.
pub const MAX_INBOUND_ASSERTED_IDENTITY_BYTES: usize = 4_096;
/// Maximum number of adapter-owned external identifiers on one activation.
pub const MAX_EXTERNAL_CONNECTION_REFERENCES: usize = 16;
/// Maximum UTF-8 size of an external identifier namespace.
pub const MAX_EXTERNAL_REFERENCE_KIND_BYTES: usize = 64;
/// Maximum UTF-8 size of one external identifier value.
pub const MAX_EXTERNAL_REFERENCE_VALUE_BYTES: usize = 4_096;

/// Validation failure for an adapter-owned external connection reference.
///
/// Variants deliberately contain no adapter-provided text so formatting an
/// error cannot disclose identifier values.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum ExternalConnectionReferenceError {
    #[error("the external reference kind is empty")]
    EmptyKind,
    #[error("the external reference kind is too large")]
    KindTooLarge,
    #[error("the external reference kind is not a valid token")]
    InvalidKind,
    #[error("the external reference value is empty")]
    EmptyValue,
    #[error("the external reference value is too large")]
    ValueTooLarge,
    #[error("the external reference value contains forbidden control characters")]
    InvalidValue,
    #[error("there are too many external connection references")]
    TooManyReferences,
}

/// Validation failure for adapter-supplied inbound connection context.
///
/// Variants deliberately contain no user-controlled text so formatting an
/// error cannot disclose a routing secret or signaling metadata value.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum InboundContextError {
    #[error("the authenticated principal has no tenant")]
    MissingTenant,
    #[error("the authenticated principal has expired")]
    ExpiredPrincipal,
    #[error("the inbound routing hint is empty")]
    EmptyRoutingHint,
    #[error("the inbound routing hint is too large")]
    RoutingHintTooLarge,
    #[error("the inbound routing hint contains forbidden control characters")]
    InvalidRoutingHint,
    #[error("there are too many inbound metadata fields")]
    TooManyMetadataFields,
    #[error("an inbound metadata name is invalid")]
    InvalidMetadataName,
    #[error("an inbound metadata name is too large")]
    MetadataNameTooLarge,
    #[error("an inbound metadata value is too large")]
    MetadataValueTooLarge,
    #[error("an inbound metadata value contains forbidden characters")]
    InvalidMetadataValue,
    #[error("the aggregate inbound metadata is too large")]
    MetadataTooLarge,
}

/// Trust boundary that authenticated an inbound signaling assertion.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TrustedSignalingProvenance {
    /// SIP peer admitted by the adapter's explicit trusted-trunk policy.
    SipTrustedTrunk,
}

/// A signaling identity accepted only after authenticating its trust domain.
///
/// The value is deliberately separate from generic signaling metadata and is
/// redacted from `Debug`. Consumers must preserve the provenance when using it
/// for policy, display, or audit decisions.
#[derive(Eq, PartialEq)]
pub struct InboundAssertedIdentity {
    value: String,
    provenance: TrustedSignalingProvenance,
}

impl InboundAssertedIdentity {
    pub fn new(
        value: impl Into<String>,
        provenance: TrustedSignalingProvenance,
    ) -> Result<Self, InboundContextError> {
        let value = value.into();
        if value.is_empty() {
            return Err(InboundContextError::InvalidMetadataValue);
        }
        if value.len() > MAX_INBOUND_ASSERTED_IDENTITY_BYTES {
            return Err(InboundContextError::MetadataValueTooLarge);
        }
        if value.chars().any(char::is_control) {
            return Err(InboundContextError::InvalidMetadataValue);
        }
        Ok(Self { value, provenance })
    }

    pub fn expose_value(&self) -> &str {
        &self.value
    }

    pub const fn provenance(&self) -> TrustedSignalingProvenance {
        self.provenance
    }
}

impl fmt::Debug for InboundAssertedIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InboundAssertedIdentity")
            .field("provenance", &self.provenance)
            .field("value", &"[redacted]")
            .finish()
    }
}

impl Drop for InboundAssertedIdentity {
    fn drop(&mut self) {
        self.value.zeroize();
    }
}

/// Allowlisted private signaling fields accepted at a named trust boundary.
pub struct TrustedSignalingMetadata {
    provenance: TrustedSignalingProvenance,
    fields: InboundSignalingMetadata,
}

impl TrustedSignalingMetadata {
    pub fn new(provenance: TrustedSignalingProvenance, fields: InboundSignalingMetadata) -> Self {
        Self { provenance, fields }
    }

    pub const fn provenance(&self) -> TrustedSignalingProvenance {
        self.provenance
    }

    pub fn fields(&self) -> &InboundSignalingMetadata {
        &self.fields
    }
}

impl fmt::Debug for TrustedSignalingMetadata {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TrustedSignalingMetadata")
            .field("provenance", &self.provenance)
            .field("field_count", &self.fields.len())
            .finish()
    }
}

/// Opaque, redacted routing material captured before an inbound adapter
/// normalizes its signaling event.
///
/// This value intentionally implements neither `Display` nor serialization.
/// Callers must explicitly opt in to reading it through [`Self::expose_secret`].
#[derive(Eq, PartialEq)]
pub struct InboundRoutingHint(String);

impl InboundRoutingHint {
    pub fn new(value: impl Into<String>) -> Result<Self, InboundContextError> {
        let value = value.into();
        if value.is_empty() {
            return Err(InboundContextError::EmptyRoutingHint);
        }
        if value.len() > MAX_INBOUND_ROUTING_HINT_BYTES {
            return Err(InboundContextError::RoutingHintTooLarge);
        }
        if value.chars().any(char::is_control) {
            return Err(InboundContextError::InvalidRoutingHint);
        }
        Ok(Self(value))
    }

    /// Reveal the routing hint to the policy layer that will consume it.
    /// Avoid formatting or logging the returned value.
    pub fn expose_secret(&self) -> &str {
        &self.0
    }

    /// Transfer the owned routing material to the policy layer.
    ///
    /// The returned `String` remains sensitive and its final owner must
    /// zeroize it. The wrapper's `Drop` implementation clears any value that
    /// is not explicitly transferred.
    pub fn into_secret(mut self) -> String {
        std::mem::take(&mut self.0)
    }
}

impl Drop for InboundRoutingHint {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl fmt::Debug for InboundRoutingHint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("InboundRoutingHint([redacted])")
    }
}

/// Ordered, duplicate-preserving signaling metadata captured for an inbound
/// connection. Field values are redacted from `Debug` output.
#[derive(Default, Eq, PartialEq)]
pub struct InboundSignalingMetadata {
    entries: Vec<(String, String)>,
}

impl InboundSignalingMetadata {
    pub fn new<I, N, V>(entries: I) -> Result<Self, InboundContextError>
    where
        I: IntoIterator<Item = (N, V)>,
        N: Into<String>,
        V: Into<String>,
    {
        let entries = entries
            .into_iter()
            .map(|(name, value)| (name.into(), value.into()))
            .collect::<Vec<_>>();
        if entries.len() > MAX_INBOUND_METADATA_FIELDS {
            return Err(InboundContextError::TooManyMetadataFields);
        }

        let mut aggregate_bytes = 0usize;
        let mut normalized = Vec::with_capacity(entries.len());
        for (name, value) in entries {
            if name.len() > MAX_INBOUND_METADATA_NAME_BYTES {
                return Err(InboundContextError::MetadataNameTooLarge);
            }
            if name.is_empty() || !name.bytes().all(is_metadata_name_byte) {
                return Err(InboundContextError::InvalidMetadataName);
            }
            if value.len() > MAX_INBOUND_METADATA_VALUE_BYTES {
                return Err(InboundContextError::MetadataValueTooLarge);
            }
            if value
                .chars()
                .any(|character| character != '\t' && character.is_control())
            {
                return Err(InboundContextError::InvalidMetadataValue);
            }
            aggregate_bytes = aggregate_bytes
                .checked_add(name.len())
                .and_then(|total| total.checked_add(value.len()))
                .ok_or(InboundContextError::MetadataTooLarge)?;
            if aggregate_bytes > MAX_INBOUND_METADATA_BYTES {
                return Err(InboundContextError::MetadataTooLarge);
            }
            normalized.push((name.to_ascii_lowercase(), value));
        }
        Ok(Self {
            entries: normalized,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Iterate over metadata values. Avoid formatting or logging the values.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&str, &str)> {
        self.entries
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }

    pub fn values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.entries.iter().filter_map(move |(candidate, value)| {
            candidate
                .eq_ignore_ascii_case(name)
                .then_some(value.as_str())
        })
    }
}

impl fmt::Debug for InboundSignalingMetadata {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InboundSignalingMetadata")
            .field("field_count", &self.entries.len())
            .finish()
    }
}

impl Drop for InboundSignalingMetadata {
    fn drop(&mut self) {
        for (name, value) in &mut self.entries {
            name.zeroize();
            value.zeroize();
        }
    }
}

const fn is_metadata_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

/// The audio format an adapter committed for one live connection, after an
/// offer/answer exchange completed.
///
/// It carries only the negotiated shape and security posture: no SDP, no
/// addresses and no key material. `codec`, `payload_type`, `clock_rate` and
/// `channels` name what the answer selected (in SIP, the same session-store
/// values the media layer encodes with); `media_profile`, `keying` and
/// `crypto_suite` use the fixed vocabulary accepted by [`Self::valid`].
///
/// `revision` increases monotonically for one connection's lifetime. An
/// adapter publishes this when media is first committed and again when a
/// renegotiation or security setup changes it; consumers keep the highest
/// revision they have seen. A repeated revision carries the same value.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct CommittedAudioMedia {
    /// Monotonic per-connection revision, starting at 1.
    pub revision: u64,
    /// Codec name, upper case (for example `PCMU`, `OPUS`).
    pub codec: String,
    /// Negotiated RTP payload type (0-127).
    pub payload_type: u8,
    /// RTP clock rate in hertz.
    pub clock_rate: u32,
    /// Channel count.
    pub channels: u8,
    /// Transport profile both sides agreed for the audio stream, for example
    /// `RTP/AVP` or `RTP/SAVP`. `None` when the adapter cannot state one.
    #[serde(default)]
    pub media_profile: Option<String>,
    /// Media key exchange: `sdes` or `dtls_srtp`. `None` for plaintext RTP.
    #[serde(default)]
    pub keying: Option<String>,
    /// SRTP crypto suite, for example `AES_CM_128_HMAC_SHA1_80`.
    #[serde(default)]
    pub crypto_suite: Option<String>,
    /// Whether the SRTP contexts for this selection are installed.
    #[serde(default)]
    pub security_contexts_installed: bool,
}

impl CommittedAudioMedia {
    /// A plaintext selection with no stated media profile.
    pub fn new(
        revision: u64,
        codec: impl Into<String>,
        payload_type: u8,
        clock_rate: u32,
        channels: u8,
    ) -> Self {
        Self {
            revision,
            codec: codec.into(),
            payload_type,
            clock_rate,
            channels,
            media_profile: None,
            keying: None,
            crypto_suite: None,
            security_contexts_installed: false,
        }
    }

    /// State the agreed transport profile (`RTP/AVP` or `RTP/AVPF` for
    /// plaintext).
    pub fn with_media_profile(mut self, profile: impl Into<String>) -> Self {
        self.media_profile = Some(profile.into());
        self
    }

    /// State an SRTP selection: its profile, keying (`sdes` or `dtls_srtp`),
    /// crypto suite, and whether its contexts are installed.
    pub fn with_security(
        mut self,
        profile: impl Into<String>,
        keying: impl Into<String>,
        crypto_suite: impl Into<String>,
        contexts_installed: bool,
    ) -> Self {
        self.media_profile = Some(profile.into());
        self.keying = Some(keying.into());
        self.crypto_suite = Some(crypto_suite.into());
        self.security_contexts_installed = contexts_installed;
        self
    }

    /// Whether every field is inside the bounded public vocabulary. Adapters
    /// publish and core forwards only valid values.
    ///
    /// Security fields are all absent (plaintext), a plaintext profile alone
    /// (`RTP/AVP`, `RTP/AVPF`), or a profile, keying and suite that belong
    /// together (`RTP/SAVP[F]` with `sdes`, `UDP/TLS/RTP/SAVP[F]` with
    /// `dtls_srtp`). Installed contexts require an SRTP selection.
    pub fn valid(&self) -> bool {
        self.revision > 0
            && self.revision <= i64::MAX.unsigned_abs()
            && self.payload_type <= 127
            && (1..=192_000).contains(&self.clock_rate)
            && (1..=8).contains(&self.channels)
            && !self.codec.is_empty()
            && self.codec.len() <= 32
            && self
                .codec
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            && match (&self.media_profile, &self.keying, &self.crypto_suite) {
                (None, None, None) => !self.security_contexts_installed,
                (Some(profile), None, None) => {
                    matches!(profile.as_str(), "RTP/AVP" | "RTP/AVPF")
                        && !self.security_contexts_installed
                }
                (Some(profile), Some(keying), Some(suite)) => {
                    matches!(
                        (profile.as_str(), keying.as_str()),
                        ("RTP/SAVP" | "RTP/SAVPF", "sdes")
                            | ("UDP/TLS/RTP/SAVP" | "UDP/TLS/RTP/SAVPF", "dtls_srtp")
                    ) && matches!(
                        suite.as_str(),
                        "AES_CM_128_HMAC_SHA1_80"
                            | "AES_CM_128_HMAC_SHA1_32"
                            | "AES_256_CM_HMAC_SHA1_80"
                            | "AES_256_CM_HMAC_SHA1_32"
                    )
                }
                _ => false,
            }
    }
}

/// Where an adapter observed an [`ObservedCallerNumber`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ObservedCallerSource {
    /// The identity a trusted peer asserted for the caller (in SIP, the
    /// `P-Asserted-Identity` of a peer admitted by trusted-trunk policy).
    TrustedAssertedIdentity,
    /// The caller-supplied originator (in SIP, the `From` URI) of a request
    /// from an admitted trusted peer that asserted no usable identity.
    AdmittedFrom,
}

impl ObservedCallerSource {
    /// Stable lowercase name, suitable for logs and records.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TrustedAssertedIdentity => "trusted_asserted_identity",
            Self::AdmittedFrom => "admitted_from",
        }
    }
}

/// The caller number an adapter observed on an inbound connection, in E.164
/// form (`+` and 7 to 15 digits, no leading zero).
///
/// This is a presentation hint, for example the number to show an agent or
/// to record as the caller. It is never an authenticated identity or a
/// routing selector: [`ObservedCallerSource`] says how much it can be
/// relied on, and adapters only produce it for peers their own policy
/// admitted. The number is redacted from `Debug`.
#[derive(Clone, Eq, PartialEq)]
pub struct ObservedCallerNumber {
    number: String,
    source: ObservedCallerSource,
}

impl ObservedCallerNumber {
    /// Accepts only an E.164 number: `+` followed by 7 to 15 ASCII digits,
    /// the first of which is not `0`.
    pub fn new(
        number: impl Into<String>,
        source: ObservedCallerSource,
    ) -> Result<Self, InboundContextError> {
        let number = number.into();
        let valid = number.strip_prefix('+').is_some_and(|digits| {
            (7..=15).contains(&digits.len())
                && !digits.starts_with('0')
                && digits.bytes().all(|byte| byte.is_ascii_digit())
        });
        if !valid {
            return Err(InboundContextError::InvalidMetadataValue);
        }
        Ok(Self { number, source })
    }

    /// The E.164 number, including its leading `+`.
    pub fn number(&self) -> &str {
        &self.number
    }

    pub const fn source(&self) -> ObservedCallerSource {
        self.source
    }
}

impl fmt::Debug for ObservedCallerNumber {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ObservedCallerNumber")
            .field("source", &self.source)
            .field("number", &"[redacted]")
            .finish()
    }
}

/// Principal- and transport-bound context for one inbound connection.
///
/// Adapters may expose this exactly once. The Orchestrator retains it until
/// an authenticated owner consumes it or the connection terminates.
pub struct InboundConnectionContext {
    connection_id: ConnectionId,
    transport: Transport,
    owner: PrincipalOwnershipKey,
    routing_hint: Option<InboundRoutingHint>,
    metadata: InboundSignalingMetadata,
    asserted_identity: Option<InboundAssertedIdentity>,
    trusted_signaling: Option<TrustedSignalingMetadata>,
    observed_peer_address: Option<std::net::IpAddr>,
    observed_caller_number: Option<ObservedCallerNumber>,
}

impl InboundConnectionContext {
    pub fn new(
        connection_id: ConnectionId,
        transport: Transport,
        principal: &AuthenticatedPrincipal,
        routing_hint: Option<InboundRoutingHint>,
        metadata: InboundSignalingMetadata,
    ) -> Result<Self, InboundContextError> {
        if principal.tenant.as_deref().is_none_or(str::is_empty) {
            return Err(InboundContextError::MissingTenant);
        }
        if principal.is_expired() {
            return Err(InboundContextError::ExpiredPrincipal);
        }
        Ok(Self {
            connection_id,
            transport,
            owner: principal.ownership_key(),
            routing_hint,
            metadata,
            asserted_identity: None,
            trusted_signaling: None,
            observed_peer_address: None,
            observed_caller_number: None,
        })
    }

    /// Attach identity and private fields already authenticated by an adapter
    /// trust boundary. Generic metadata remains untrusted application context.
    pub fn with_trusted_signaling(
        mut self,
        asserted_identity: Option<InboundAssertedIdentity>,
        trusted_signaling: Option<TrustedSignalingMetadata>,
    ) -> Self {
        self.asserted_identity = asserted_identity;
        self.trusted_signaling = trusted_signaling;
        self
    }

    /// Attach the network address the adapter's transport observed the
    /// peer at, for example the source IP of the connection or datagram
    /// that carried the request. Never take it from a signaling header.
    ///
    /// The address is evidence for policy that already trusts this
    /// transport (such as matching a carrier's address against the trunk
    /// its dialed number belongs to), not an identity.
    pub fn with_observed_peer_address(mut self, address: Option<std::net::IpAddr>) -> Self {
        self.observed_peer_address = address;
        self
    }

    /// The transport-observed peer address, if the adapter attached one.
    pub const fn observed_peer_address(&self) -> Option<std::net::IpAddr> {
        self.observed_peer_address
    }

    /// Attach the caller number the adapter observed for presentation.
    pub fn with_observed_caller_number(mut self, number: Option<ObservedCallerNumber>) -> Self {
        self.observed_caller_number = number;
        self
    }

    /// The observed caller number, if the adapter attached one.
    pub fn observed_caller_number(&self) -> Option<&ObservedCallerNumber> {
        self.observed_caller_number.as_ref()
    }

    pub fn connection_id(&self) -> &ConnectionId {
        &self.connection_id
    }

    pub const fn transport(&self) -> Transport {
        self.transport
    }

    pub fn routing_hint(&self) -> Option<&InboundRoutingHint> {
        self.routing_hint.as_ref()
    }

    /// Take the routing hint exactly once for an owning policy boundary.
    /// Untaken routing material is zeroized when this context is dropped.
    pub fn take_routing_hint(&mut self) -> Option<InboundRoutingHint> {
        self.routing_hint.take()
    }

    pub fn metadata(&self) -> &InboundSignalingMetadata {
        &self.metadata
    }

    pub fn asserted_identity(&self) -> Option<&InboundAssertedIdentity> {
        self.asserted_identity.as_ref()
    }

    pub fn trusted_signaling(&self) -> Option<&TrustedSignalingMetadata> {
        self.trusted_signaling.as_ref()
    }

    pub fn is_bound_to(
        &self,
        connection_id: &ConnectionId,
        transport: Transport,
        principal: &AuthenticatedPrincipal,
    ) -> bool {
        !principal.is_expired()
            && self.connection_id == *connection_id
            && self.transport == transport
            && self.owner == principal.ownership_key()
    }
}

impl fmt::Debug for InboundConnectionContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InboundConnectionContext")
            .field("connection_id", &self.connection_id)
            .field("transport", &self.transport)
            .field("owner", &"[redacted]")
            .field("has_routing_hint", &self.routing_hint.is_some())
            .field("metadata_field_count", &self.metadata.len())
            .field(
                "asserted_identity_present",
                &self.asserted_identity.is_some(),
            )
            .field(
                "observed_peer_address_present",
                &self.observed_peer_address.is_some(),
            )
            .field(
                "observed_caller_number",
                &self.observed_caller_number.as_ref().map(|n| n.source()),
            )
            .field(
                "trusted_signaling_field_count",
                &self
                    .trusted_signaling
                    .as_ref()
                    .map_or(0, |signaling| signaling.fields().len()),
            )
            .finish()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdapterKind {
    /// UCTP-native (QUIC, WebTransport, WebSocket).
    Substrate,
    /// Gateway to a foreign protocol (SIP, WebRTC).
    Interop,
}

/// Opaque adapter-owned options for one outbound originate operation.
///
/// Core transports this value without inspecting it. An adapter defines its
/// own context type and recovers it with [`Self::downcast_ref`] or
/// [`Self::downcast_arc`]. The concrete type and value are intentionally
/// omitted from `Debug`; this type implements neither `Display` nor
/// serialization.
#[derive(Clone, Default)]
pub struct OriginateContext {
    inner: Option<Arc<dyn Any + Send + Sync>>,
}

impl OriginateContext {
    /// Wrap adapter-owned, immutable originate options.
    pub fn new<T>(value: T) -> Self
    where
        T: Any + Send + Sync,
    {
        Self {
            inner: Some(Arc::new(value)),
        }
    }

    /// Whether this request carries no adapter-owned options.
    pub fn is_empty(&self) -> bool {
        self.inner.is_none()
    }

    /// Borrow the adapter-owned options when their concrete type matches.
    pub fn downcast_ref<T>(&self) -> Option<&T>
    where
        T: Any + Send + Sync,
    {
        self.inner.as_deref()?.downcast_ref::<T>()
    }

    /// Clone the shared adapter-owned options when their concrete type
    /// matches. A failed downcast does not consume or reveal the context.
    pub fn downcast_arc<T>(&self) -> Option<Arc<T>>
    where
        T: Any + Send + Sync,
    {
        Arc::clone(self.inner.as_ref()?).downcast::<T>().ok()
    }
}

impl fmt::Debug for OriginateContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OriginateContext")
            .field("present", &self.inner.is_some())
            .finish()
    }
}

#[derive(Clone)]
pub struct OriginateRequest {
    pub session_id: SessionId,
    pub participant_id: ParticipantId,
    pub target: String,
    pub direction: Direction,
    pub capabilities: CapabilityDescriptor,
    /// P6 — transport selector. When `Some`, the Orchestrator
    /// dispatches the originate through the adapter registered for
    /// this transport. When `None`, the "first registered adapter"
    /// fallback applies (single-adapter deployments).
    pub transport: Option<Transport>,
    /// Opaque, typed options interpreted only by the selected adapter.
    pub context: OriginateContext,
}

impl OriginateRequest {
    /// Build a transport-neutral outbound request with no adapter context.
    /// Select a transport with [`Self::with_transport`] when more than one
    /// adapter is registered.
    pub fn new(
        session_id: SessionId,
        participant_id: ParticipantId,
        target: impl Into<String>,
        direction: Direction,
        capabilities: CapabilityDescriptor,
    ) -> Self {
        Self {
            session_id,
            participant_id,
            target: target.into(),
            direction,
            capabilities,
            transport: None,
            context: OriginateContext::default(),
        }
    }

    /// Select the adapter transport for this request.
    pub fn with_transport(mut self, transport: Transport) -> Self {
        self.transport = Some(transport);
        self
    }

    /// Attach options owned and interpreted by the selected adapter.
    pub fn with_context<T>(mut self, context: T) -> Self
    where
        T: Any + Send + Sync,
    {
        self.context = OriginateContext::new(context);
        self
    }

    /// Attach an already type-erased adapter context.
    pub fn with_originate_context(mut self, context: OriginateContext) -> Self {
        self.context = context;
        self
    }
}

impl fmt::Debug for OriginateRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OriginateRequest")
            .field("session_id", &self.session_id)
            .field("participant_id", &self.participant_id)
            .field("target", &"[redacted]")
            .field("direction", &self.direction)
            .field("capabilities", &self.capabilities)
            .field("transport", &self.transport)
            .field("context_present", &!self.context.is_empty())
            .finish()
    }
}

/// A stable external identifier learned while activating an outbound route.
///
/// The identifier namespace is adapter-owned (for example an adapter may use
/// `sip.call-id`). Core treats both namespace and value as opaque. The value
/// is deliberately available only through [`Self::expose_secret`], and
/// formatting never reveals either component.
#[derive(Clone, Eq, Hash, PartialEq)]
pub struct ExternalConnectionReference {
    kind: Arc<str>,
    value: Arc<str>,
}

impl ExternalConnectionReference {
    pub fn new(
        kind: impl Into<Arc<str>>,
        value: impl Into<Arc<str>>,
    ) -> Result<Self, ExternalConnectionReferenceError> {
        let kind = kind.into();
        if kind.is_empty() {
            return Err(ExternalConnectionReferenceError::EmptyKind);
        }
        if kind.len() > MAX_EXTERNAL_REFERENCE_KIND_BYTES {
            return Err(ExternalConnectionReferenceError::KindTooLarge);
        }
        let mut kind_bytes = kind.bytes();
        if !kind_bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
            || !kind_bytes
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
        {
            return Err(ExternalConnectionReferenceError::InvalidKind);
        }

        let value = value.into();
        if value.is_empty() {
            return Err(ExternalConnectionReferenceError::EmptyValue);
        }
        if value.len() > MAX_EXTERNAL_REFERENCE_VALUE_BYTES {
            return Err(ExternalConnectionReferenceError::ValueTooLarge);
        }
        if value.chars().any(char::is_control) {
            return Err(ExternalConnectionReferenceError::InvalidValue);
        }
        Ok(Self { kind, value })
    }

    /// Adapter-owned identifier namespace. Do not derive routing policy from
    /// this untrusted string without an exact allowlist.
    pub fn kind(&self) -> &str {
        &self.kind
    }

    /// Explicitly reveal the external identifier to its durable owner.
    /// Avoid formatting or logging the returned value.
    pub fn expose_secret(&self) -> &str {
        &self.value
    }
}

impl fmt::Debug for ExternalConnectionReference {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ExternalConnectionReference([redacted])")
    }
}

/// Adapter receipt produced only after outbound activation succeeds.
///
/// A receipt may contain more than one adapter-owned external identifier.
/// Core retains it unchanged and does not interpret identifier namespaces.
#[derive(Clone, Default, Eq, PartialEq)]
pub struct OutboundActivation {
    external_references: Arc<[ExternalConnectionReference]>,
}

impl OutboundActivation {
    pub fn new(
        external_references: impl IntoIterator<Item = ExternalConnectionReference>,
    ) -> Result<Self, ExternalConnectionReferenceError> {
        let mut bounded = Vec::with_capacity(MAX_EXTERNAL_CONNECTION_REFERENCES);
        for external_reference in external_references {
            if bounded.len() == MAX_EXTERNAL_CONNECTION_REFERENCES {
                return Err(ExternalConnectionReferenceError::TooManyReferences);
            }
            bounded.push(external_reference);
        }
        Ok(Self {
            external_references: bounded.into(),
        })
    }

    pub fn with_external_reference(external_reference: ExternalConnectionReference) -> Self {
        Self {
            external_references: Arc::from([external_reference]),
        }
    }

    pub fn external_references(&self) -> &[ExternalConnectionReference] {
        &self.external_references
    }

    pub fn is_empty(&self) -> bool {
        self.external_references.is_empty()
    }
}

impl fmt::Debug for OutboundActivation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OutboundActivation")
            .field("external_reference_count", &self.external_references.len())
            .finish()
    }
}

#[derive(Clone)]
pub struct ConnectionHandle {
    pub connection: Connection,
    outbound_activation: OutboundActivation,
}

impl ConnectionHandle {
    /// Construct the provisional handle returned by
    /// `ConnectionAdapter::originate`.
    pub fn new(connection: Connection) -> Self {
        Self {
            connection,
            outbound_activation: OutboundActivation::default(),
        }
    }

    /// Receipt made visible by core only after outbound activation and all
    /// post-activation liveness checks complete.
    pub fn outbound_activation(&self) -> &OutboundActivation {
        &self.outbound_activation
    }

    /// Core-only activation receipt attachment. This is public because
    /// `rvoip-core` and `rvoip-core-traits` are separate crates; adapters
    /// should construct provisional handles with [`Self::new`].
    #[doc(hidden)]
    pub fn attach_outbound_activation(&mut self, activation: OutboundActivation) {
        self.outbound_activation = activation;
    }

    /// Discard any receipt attached before core has activated the route.
    #[doc(hidden)]
    pub fn clear_outbound_activation(&mut self) {
        self.outbound_activation = OutboundActivation::default();
    }
}

impl fmt::Debug for ConnectionHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConnectionHandle")
            .field("connection", &self.connection)
            .field(
                "external_reference_count",
                &self.outbound_activation.external_references.len(),
            )
            .finish()
    }
}

#[derive(Clone)]
pub enum RejectReason {
    Busy,
    Decline,
    NotFound,
    Forbidden,
    NotAcceptable,
    ServerError,
    Custom {
        code: u16,
        phrase: String,
    },
    /// The server is temporarily unable to take new calls (SIP `503 Service
    /// Unavailable`, RFC 3261 §21.5.4), with an optional `Retry-After` in
    /// seconds (§20.33). Transports without such a header ignore it.
    ServiceUnavailable {
        retry_after_secs: Option<u32>,
    },
}

impl fmt::Debug for RejectReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => formatter.write_str("Busy"),
            Self::Decline => formatter.write_str("Decline"),
            Self::NotFound => formatter.write_str("NotFound"),
            Self::Forbidden => formatter.write_str("Forbidden"),
            Self::NotAcceptable => formatter.write_str("NotAcceptable"),
            Self::ServerError => formatter.write_str("ServerError"),
            Self::Custom { code, phrase } => formatter
                .debug_struct("Custom")
                .field("code", code)
                .field("phrase_present", &!phrase.is_empty())
                .field("phrase_bytes", &phrase.len())
                .finish(),
            Self::ServiceUnavailable { retry_after_secs } => formatter
                .debug_struct("ServiceUnavailable")
                .field("retry_after_secs", retry_after_secs)
                .finish(),
        }
    }
}

#[derive(Clone)]
pub enum EndReason {
    Normal,
    Cancelled,
    Failed { detail: String },
    Timeout,
    BridgeTorn,
}

impl fmt::Debug for EndReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Normal => formatter.write_str("Normal"),
            Self::Cancelled => formatter.write_str("Cancelled"),
            Self::Failed { detail } => formatter
                .debug_struct("Failed")
                .field("detail_present", &!detail.is_empty())
                .field("detail_bytes", &detail.len())
                .finish(),
            Self::Timeout => formatter.write_str("Timeout"),
            Self::BridgeTorn => formatter.write_str("BridgeTorn"),
        }
    }
}

#[derive(Clone)]
pub enum TransferTarget {
    Uri(String),
    Connection(ConnectionId),
    Session(SessionId),
}

impl fmt::Debug for TransferTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Uri(_) => "Uri([redacted])",
            Self::Connection(_) => "Connection([redacted])",
            Self::Session(_) => "Session([redacted])",
        })
    }
}

/// Transport-neutral asynchronous transfer status.
///
/// Returning successfully from an adapter's `transfer` operation means only
/// that it submitted the transfer request. Protocols such
/// as SIP report authoritative progress and completion later (for example via
/// REFER NOTIFY sipfrags); adapters surface those reports with
/// [`AdapterEvent::TransferStatus`].
#[derive(Clone, Eq, PartialEq)]
#[non_exhaustive]
pub enum TransferStatus {
    /// The remote endpoint accepted responsibility for processing the transfer.
    Accepted,
    /// A provisional status was reported for the transfer target.
    Progress { status_code: u16, reason: String },
    /// A final successful status was reported.
    Completed { status_code: u16, reason: String },
    /// A final failure status was reported.
    Failed { status_code: u16, reason: String },
}

impl fmt::Debug for TransferStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Accepted => formatter.write_str("Accepted"),
            Self::Progress {
                status_code,
                reason,
            } => formatter
                .debug_struct("Progress")
                .field("status_code", status_code)
                .field("reason", &"[redacted]")
                .field("reason_bytes", &reason.len())
                .finish(),
            Self::Completed {
                status_code,
                reason,
            } => formatter
                .debug_struct("Completed")
                .field("status_code", status_code)
                .field("reason", &"[redacted]")
                .field("reason_bytes", &reason.len())
                .finish(),
            Self::Failed {
                status_code,
                reason,
            } => formatter
                .debug_struct("Failed")
                .field("status_code", status_code)
                .field("reason", &"[redacted]")
                .field("reason_bytes", &reason.len())
                .finish(),
        }
    }
}

/// Handle returned by adapter playback paths that lets callers stop an
/// in-flight playback.
pub struct PlaybackHandle {
    id: PlaybackId,
    cancel_tx: Option<oneshot::Sender<()>>,
    completion_rx: Option<oneshot::Receiver<PlaybackOutcome>>,
}

/// Terminal result of a completion-aware playback.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PlaybackOutcome {
    /// The source reached its natural end and every frame was accepted by the
    /// transport-facing stream.
    Completed,
    /// The owner explicitly cancelled playback.
    Cancelled,
    /// Playback stopped because synthesis, decoding, or media delivery could
    /// not continue.
    Failed,
}

/// Fixed, payload-free failure returned while waiting for playback.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum PlaybackWaitError {
    /// The adapter used the legacy cancellation-only constructor.
    #[error("playback completion is not tracked by this adapter")]
    NotTracked,
    /// The playback task exited without publishing a terminal result.
    #[error("playback ended without a completion result")]
    CompletionLost,
}

/// Adapter-owned sender for one completion-aware playback.
///
/// Dropping this without calling [`Self::finish`] makes a waiter fail closed
/// with [`PlaybackWaitError::CompletionLost`].
pub struct PlaybackCompletionSender {
    completion_tx: Option<oneshot::Sender<PlaybackOutcome>>,
}

impl PlaybackCompletionSender {
    /// Publish the one terminal result. Later calls are impossible because the
    /// sender is consumed.
    pub fn finish(mut self, outcome: PlaybackOutcome) {
        if let Some(sender) = self.completion_tx.take() {
            let _ = sender.send(outcome);
        }
    }
}

impl fmt::Debug for PlaybackHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PlaybackHandle")
            .field("id", &self.id)
            .field(
                "cancel_closed",
                &self
                    .cancel_tx
                    .as_ref()
                    .is_none_or(oneshot::Sender::is_closed),
            )
            .field("completion_tracked", &self.completion_rx.is_some())
            .finish()
    }
}

impl PlaybackHandle {
    /// Adapter helper: build a handle + the matching cancel receiver.
    pub fn new(id: PlaybackId) -> (Self, oneshot::Receiver<()>) {
        let (tx, rx) = oneshot::channel();
        (
            Self {
                id,
                cancel_tx: Some(tx),
                completion_rx: None,
            },
            rx,
        )
    }

    /// Adapter helper: build a cancellation handle plus a matching completion
    /// sender. New playback implementations should use this constructor so a
    /// policy engine can prove an announcement completed before proceeding.
    pub fn new_tracked(id: PlaybackId) -> (Self, oneshot::Receiver<()>, PlaybackCompletionSender) {
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let (completion_tx, completion_rx) = oneshot::channel();
        (
            Self {
                id,
                cancel_tx: Some(cancel_tx),
                completion_rx: Some(completion_rx),
            },
            cancel_rx,
            PlaybackCompletionSender {
                completion_tx: Some(completion_tx),
            },
        )
    }

    pub fn id(&self) -> &PlaybackId {
        &self.id
    }

    /// Best-effort cancellation. Returns `Err` only when the adapter's
    /// playback task already exited.
    pub fn cancel(mut self) -> std::result::Result<(), &'static str> {
        self.cancel_tx
            .take()
            .ok_or("playback already ended")?
            .send(())
            .map_err(|_| "playback already ended")
    }

    /// Wait for natural completion, cancellation, or failure.
    ///
    /// Holding `self` while awaiting deliberately keeps the cancellation
    /// sender alive; waiting cannot accidentally look like cancellation to the
    /// playback task.
    pub async fn wait(mut self) -> std::result::Result<PlaybackOutcome, PlaybackWaitError> {
        let receiver = self
            .completion_rx
            .take()
            .ok_or(PlaybackWaitError::NotTracked)?;
        receiver
            .await
            .map_err(|_| PlaybackWaitError::CompletionLost)
    }
}

#[derive(Clone)]
pub struct SignatureHeaders {
    pub signature: String,
    pub signature_input: String,
    pub signature_key: Option<Jwk>,
    pub signature_agent: Option<Jwk>,
}

impl fmt::Debug for SignatureHeaders {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SignatureHeaders")
            .field("signature_present", &!self.signature.is_empty())
            .field("signature_bytes", &self.signature.len())
            .field("signature_input_present", &!self.signature_input.is_empty())
            .field("signature_input_bytes", &self.signature_input.len())
            .field("signature_key_present", &self.signature_key.is_some())
            .field("signature_agent_present", &self.signature_agent.is_some())
            .finish()
    }
}

/// Adapter-native event surface. `rvoip-core` normalizes these into the
/// orchestration event vocabulary; consumers wanting protocol-native
/// access can subscribe directly to the adapter.
#[derive(Clone)]
#[non_exhaustive]
pub enum AdapterEvent {
    InboundConnection {
        connection: Connection,
    },
    Connected {
        connection_id: ConnectionId,
    },
    /// Connection-scoped provisional signaling reported by an adapter.
    ///
    /// `early_media` is true only when the provisional response established
    /// a usable media description (for SIP, a 183 response carrying SDP).
    /// The raw transport description is intentionally not exposed through
    /// this transport-neutral event.
    Progress {
        connection_id: ConnectionId,
        status_code: u16,
        reason: String,
        early_media: bool,
    },
    Authenticated {
        connection_id: ConnectionId,
        identity_id: String,
        participant_id: String,
        assurance: IdentityAssurance,
    },
    /// Additive full-principal authentication event. The legacy
    /// `Authenticated` variant remains unchanged for source compatibility.
    PrincipalAuthenticated {
        connection_id: ConnectionId,
        participant_id: String,
        principal: AuthenticatedPrincipal,
    },
    Ended {
        connection_id: ConnectionId,
        reason: EndReason,
    },
    Failed {
        connection_id: ConnectionId,
        detail: String,
    },
    Dtmf {
        connection_id: ConnectionId,
        digits: String,
        duration_ms: u32,
    },
    Quality {
        connection_id: ConnectionId,
        snapshot: QualitySnapshot,
    },
    /// The connection's audio offer/answer has committed (or changed). Core
    /// forwards valid values to the operational stream as
    /// `OperationalEventKind::MediaCommitted`.
    MediaCommitted {
        connection_id: ConnectionId,
        media: CommittedAudioMedia,
    },
    Message {
        connection_id: ConnectionId,
        text: String,
    },
    DataMessage {
        connection_id: ConnectionId,
        message: DataMessage,
    },
    /// An asynchronous, protocol-authoritative transfer update.
    TransferStatus {
        connection_id: ConnectionId,
        /// Correlates this update with the exact submitted transfer when the
        /// adapter can provide transaction-safe correlation. Legacy adapters
        /// report `None`.
        attempt_id: Option<TransferAttemptId>,
        status: TransferStatus,
    },
    StepUpResponse {
        connection_id: ConnectionId,
        method: String,
        credential: String,
    },
    Native {
        kind: &'static str,
        detail: String,
    },
}

impl fmt::Debug for AdapterEvent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InboundConnection { .. } => formatter.write_str("InboundConnection"),
            Self::Connected { .. } => formatter.write_str("Connected"),
            Self::Progress {
                status_code,
                reason,
                early_media,
                ..
            } => formatter
                .debug_struct("Progress")
                .field("status_code", status_code)
                .field("reason_present", &!reason.is_empty())
                .field("reason_bytes", &reason.len())
                .field("early_media", early_media)
                .finish(),
            Self::Authenticated { .. } => formatter.write_str("Authenticated"),
            Self::PrincipalAuthenticated { .. } => formatter.write_str("PrincipalAuthenticated"),
            Self::Ended { .. } => formatter.write_str("Ended"),
            Self::Failed { detail, .. } => formatter
                .debug_struct("Failed")
                .field("detail_present", &!detail.is_empty())
                .field("detail_bytes", &detail.len())
                .finish(),
            Self::Dtmf {
                digits,
                duration_ms,
                ..
            } => formatter
                .debug_struct("Dtmf")
                .field("digit_count", &digits.chars().count())
                .field("duration_ms", duration_ms)
                .finish(),
            Self::Quality { .. } => formatter.write_str("Quality"),
            Self::MediaCommitted { media, .. } => formatter
                .debug_struct("MediaCommitted")
                .field("media", media)
                .finish(),
            Self::Message { text, .. } => formatter
                .debug_struct("Message")
                .field("text_present", &!text.is_empty())
                .field("text_bytes", &text.len())
                .finish(),
            Self::DataMessage { message, .. } => formatter
                .debug_struct("DataMessage")
                .field("body_bytes", &message.bytes.len())
                .finish(),
            Self::TransferStatus {
                attempt_id, status, ..
            } => formatter
                .debug_struct("TransferStatus")
                .field("attempt_id_present", &attempt_id.is_some())
                .field("status", status)
                .finish(),
            Self::StepUpResponse {
                method, credential, ..
            } => formatter
                .debug_struct("StepUpResponse")
                .field("method_present", &!method.is_empty())
                .field("method_bytes", &method.len())
                .field("credential_present", &!credential.is_empty())
                .field("credential_bytes", &credential.len())
                .finish(),
            Self::Native { kind, detail } => formatter
                .debug_struct("Native")
                .field("kind", kind)
                .field("detail_present", &!detail.is_empty())
                .field("detail_bytes", &detail.len())
                .finish(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{AuthenticationMethod, IdentityAssurance};

    #[test]
    fn committed_audio_media_vocabulary_is_bounded() {
        let plain = CommittedAudioMedia::new(1, "PCMU", 0, 8000, 1);
        assert!(plain.valid());
        assert!(plain.clone().with_media_profile("RTP/AVP").valid());
        assert!(plain.clone().with_media_profile("RTP/AVPF").valid());
        assert!(!plain.clone().with_media_profile("RTP/SAVP").valid());
        let sdes = plain
            .clone()
            .with_security("RTP/SAVP", "sdes", "AES_CM_128_HMAC_SHA1_80", true);
        assert!(sdes.valid());
        assert!(CommittedAudioMedia::new(2, "OPUS", 111, 48_000, 2)
            .with_security(
                "UDP/TLS/RTP/SAVPF",
                "dtls_srtp",
                "AES_256_CM_HMAC_SHA1_32",
                false
            )
            .valid());
        for invalid in [
            CommittedAudioMedia::new(0, "PCMU", 0, 8000, 1),
            CommittedAudioMedia::new(1, "", 0, 8000, 1),
            CommittedAudioMedia::new(1, "PC MU", 0, 8000, 1),
            CommittedAudioMedia::new(1, "x".repeat(33), 0, 8000, 1),
            CommittedAudioMedia::new(1, "PCMU", 128, 8000, 1),
            CommittedAudioMedia::new(1, "PCMU", 0, 0, 1),
            CommittedAudioMedia::new(1, "PCMU", 0, 8000, 0),
            CommittedAudioMedia::new(1, "PCMU", 0, 8000, 9),
            plain
                .clone()
                .with_security("RTP/SAVP", "dtls_srtp", "AES_CM_128_HMAC_SHA1_80", true),
            plain
                .clone()
                .with_security("RTP/SAVP", "sdes", "NULL_HMAC_SHA1_80", true),
            CommittedAudioMedia {
                security_contexts_installed: true,
                ..plain.clone()
            },
        ] {
            assert!(!invalid.valid(), "{invalid:?}");
        }
        let wire = serde_json::to_value(&sdes).unwrap();
        assert_eq!(wire["keying"], "sdes");
        assert_eq!(
            serde_json::from_value::<CommittedAudioMedia>(wire).unwrap(),
            sdes
        );
    }

    #[test]
    fn observed_caller_number_accepts_only_e164() {
        for valid in [
            "+1408555",
            "+14085551212",
            "+442071838750",
            "+123456789012345",
        ] {
            let number =
                ObservedCallerNumber::new(valid, ObservedCallerSource::AdmittedFrom).unwrap();
            assert_eq!(number.number(), valid);
            assert_eq!(number.source(), ObservedCallerSource::AdmittedFrom);
            assert!(!format!("{number:?}").contains(&valid[1..]));
        }
        for invalid in [
            "",
            "+",
            "14085551212",
            "+0408555121",
            "+140855",
            "+1234567890123456",
            "+1408555121a",
            "+1 408 555 1212",
            "%2B14085551212",
        ] {
            assert!(
                ObservedCallerNumber::new(invalid, ObservedCallerSource::AdmittedFrom).is_err(),
                "{invalid:?}"
            );
        }
        assert_eq!(
            ObservedCallerSource::TrustedAssertedIdentity.as_str(),
            "trusted_asserted_identity"
        );
        assert_eq!(ObservedCallerSource::AdmittedFrom.as_str(), "admitted_from");
    }

    #[test]
    fn observed_peer_and_caller_stay_connection_bound_and_out_of_debug() {
        let connection = ConnectionId::new();
        let owner = AuthenticatedPrincipal {
            subject: "owner".into(),
            tenant: Some("tenant".into()),
            scopes: Vec::new(),
            issuer: None,
            expires_at: None,
            method: AuthenticationMethod::ApiKey,
            assurance: IdentityAssurance::Anonymous,
            trusted_network: None,
        };
        let address: std::net::IpAddr = "192.0.2.24".parse().unwrap();
        let caller = ObservedCallerNumber::new(
            "+14085551212",
            ObservedCallerSource::TrustedAssertedIdentity,
        )
        .unwrap();
        let context = InboundConnectionContext::new(
            connection.clone(),
            Transport::Sip,
            &owner,
            None,
            InboundSignalingMetadata::default(),
        )
        .unwrap();
        assert_eq!(context.observed_peer_address(), None);
        assert!(context.observed_caller_number().is_none());
        let context = context
            .with_observed_peer_address(Some(address))
            .with_observed_caller_number(Some(caller.clone()));
        assert_eq!(context.observed_peer_address(), Some(address));
        assert_eq!(context.observed_caller_number(), Some(&caller));
        assert!(context.is_bound_to(&connection, Transport::Sip, &owner));
        assert!(!context.is_bound_to(&ConnectionId::new(), Transport::Sip, &owner));
        let debug = format!("{context:?}");
        assert!(!debug.contains("192.0.2.24") && !debug.contains("14085551212"));
        assert!(debug.contains("TrustedAssertedIdentity"));
    }

    fn principal(tenant: Option<&str>) -> AuthenticatedPrincipal {
        AuthenticatedPrincipal {
            subject: "routing-owner".into(),
            tenant: tenant.map(str::to_owned),
            scopes: vec!["call:attach".into()],
            issuer: Some("https://issuer.invalid".into()),
            expires_at: None,
            method: AuthenticationMethod::Jwt,
            assurance: IdentityAssurance::Identified {
                credential_kind: crate::identity::CredentialKind::Oidc,
            },
            trusted_network: None,
        }
    }

    #[test]
    fn inbound_context_is_bound_and_debug_redacted() {
        let connection_id = ConnectionId::new();
        let owner = principal(Some("tenant-a"));
        let hint = InboundRoutingHint::new("attachment-secret").unwrap();
        let metadata = InboundSignalingMetadata::new([
            ("X-Correlation-Id", "correlation-secret"),
            ("X-Correlation-Id", "second-secret"),
        ])
        .unwrap();
        let context = InboundConnectionContext::new(
            connection_id.clone(),
            Transport::Sip,
            &owner,
            Some(hint),
            metadata,
        )
        .unwrap()
        .with_trusted_signaling(
            Some(
                InboundAssertedIdentity::new(
                    "sip:asserted-secret@example.invalid",
                    TrustedSignalingProvenance::SipTrustedTrunk,
                )
                .unwrap(),
            ),
            Some(TrustedSignalingMetadata::new(
                TrustedSignalingProvenance::SipTrustedTrunk,
                InboundSignalingMetadata::new([(
                    "P-Charging-Vector",
                    "icid-value=charging-secret",
                )])
                .unwrap(),
            )),
        );

        assert!(context.is_bound_to(&connection_id, Transport::Sip, &owner));
        assert_eq!(
            context.routing_hint().unwrap().expose_secret(),
            "attachment-secret"
        );
        assert_eq!(
            context.asserted_identity().unwrap().provenance(),
            TrustedSignalingProvenance::SipTrustedTrunk
        );
        assert_eq!(
            context
                .trusted_signaling()
                .unwrap()
                .fields()
                .values("p-charging-vector")
                .count(),
            1
        );
        assert_eq!(
            context
                .metadata()
                .values("x-correlation-id")
                .collect::<Vec<_>>(),
            vec!["correlation-secret", "second-secret"]
        );

        let debug = format!("{context:?}");
        assert!(!debug.contains("attachment-secret"));
        assert!(!debug.contains("correlation-secret"));
        assert!(!debug.contains("second-secret"));
        assert!(!debug.contains("asserted-secret"));
        assert!(!debug.contains("charging-secret"));
        assert!(debug.contains("[redacted]"));
    }

    #[test]
    fn inbound_routing_hint_transfers_owned_secret_exactly_once() {
        let connection_id = ConnectionId::new();
        let owner = principal(Some("tenant-a"));
        let mut context = InboundConnectionContext::new(
            connection_id,
            Transport::WebRtc,
            &owner,
            Some(InboundRoutingHint::new("attachment-secret").unwrap()),
            InboundSignalingMetadata::default(),
        )
        .unwrap();

        let mut secret = context.take_routing_hint().unwrap().into_secret();
        assert_eq!(secret, "attachment-secret");
        assert!(context.take_routing_hint().is_none());
        secret.zeroize();
        assert!(secret.is_empty());
    }

    #[test]
    fn inbound_context_rejects_unscoped_or_unsafe_values() {
        assert_eq!(
            InboundConnectionContext::new(
                ConnectionId::new(),
                Transport::Sip,
                &principal(None),
                None,
                InboundSignalingMetadata::default(),
            )
            .unwrap_err(),
            InboundContextError::MissingTenant
        );
        assert_eq!(
            InboundRoutingHint::new("secret\r\nheader").unwrap_err(),
            InboundContextError::InvalidRoutingHint
        );
        assert_eq!(
            InboundSignalingMetadata::new([("x-safe", "unsafe\r\nvalue")]).unwrap_err(),
            InboundContextError::InvalidMetadataValue
        );
    }

    #[derive(Debug)]
    struct AdapterOwnedOptions {
        endpoint: String,
        bearer: String,
    }

    #[test]
    fn originate_context_round_trips_by_type_and_redacts_debug() {
        let context = OriginateContext::new(AdapterOwnedOptions {
            endpoint: "https://private.invalid/session".into(),
            bearer: "private-bearer".into(),
        });
        let cloned = context.clone();

        assert_eq!(
            context
                .downcast_ref::<AdapterOwnedOptions>()
                .unwrap()
                .endpoint,
            "https://private.invalid/session"
        );
        assert!(context.downcast_ref::<String>().is_none());
        let first = context.downcast_arc::<AdapterOwnedOptions>().unwrap();
        let second = cloned.downcast_arc::<AdapterOwnedOptions>().unwrap();
        assert!(Arc::ptr_eq(&first, &second));

        let request = OriginateRequest {
            session_id: SessionId::new(),
            participant_id: ParticipantId::new(),
            target: "sip:private-target@example.invalid".into(),
            direction: Direction::Outbound,
            capabilities: CapabilityDescriptor::default(),
            transport: Some(Transport::Sip),
            context,
        };
        let debug = format!("{request:?}");
        assert!(!debug.contains("private.invalid"));
        assert!(!debug.contains("private-bearer"));
        assert!(!debug.contains("AdapterOwnedOptions"));
        assert!(debug.contains("[redacted]"));
        assert_eq!(first.bearer, "private-bearer");

        let default_context = OriginateContext::default();
        assert!(default_context.is_empty());
        assert!(default_context
            .downcast_ref::<AdapterOwnedOptions>()
            .is_none());
    }

    #[test]
    fn external_references_are_bounded_and_redacted() {
        let reference =
            ExternalConnectionReference::new("sip.call-id", "private-call-id@example.invalid")
                .unwrap();
        assert_eq!(reference.kind(), "sip.call-id");
        assert_eq!(reference.expose_secret(), "private-call-id@example.invalid");
        let debug = format!("{reference:?}");
        assert!(!debug.contains("sip.call-id"));
        assert!(!debug.contains("private-call-id"));
        assert!(debug.contains("[redacted]"));

        let activation = OutboundActivation::new([reference.clone()]).unwrap();
        assert_eq!(activation.external_references(), &[reference.clone()]);
        let debug = format!("{activation:?}");
        assert!(!debug.contains("sip.call-id"));
        assert!(!debug.contains("private-call-id"));
        assert!(debug.contains("external_reference_count: 1"));

        assert_eq!(
            ExternalConnectionReference::new("", "value").unwrap_err(),
            ExternalConnectionReferenceError::EmptyKind
        );
        assert_eq!(
            ExternalConnectionReference::new("-invalid", "value").unwrap_err(),
            ExternalConnectionReferenceError::InvalidKind
        );
        assert_eq!(
            ExternalConnectionReference::new(
                "x".repeat(MAX_EXTERNAL_REFERENCE_KIND_BYTES + 1),
                "value"
            )
            .unwrap_err(),
            ExternalConnectionReferenceError::KindTooLarge
        );
        assert_eq!(
            ExternalConnectionReference::new("provider.id", "").unwrap_err(),
            ExternalConnectionReferenceError::EmptyValue
        );
        assert_eq!(
            ExternalConnectionReference::new(
                "provider.id",
                "x".repeat(MAX_EXTERNAL_REFERENCE_VALUE_BYTES + 1)
            )
            .unwrap_err(),
            ExternalConnectionReferenceError::ValueTooLarge
        );
        assert_eq!(
            ExternalConnectionReference::new("provider.id", "unsafe\r\nvalue").unwrap_err(),
            ExternalConnectionReferenceError::InvalidValue
        );

        let too_many = std::iter::repeat_n(reference, MAX_EXTERNAL_CONNECTION_REFERENCES + 1);
        assert_eq!(
            OutboundActivation::new(too_many).unwrap_err(),
            ExternalConnectionReferenceError::TooManyReferences
        );
    }

    #[test]
    fn signature_and_step_up_debug_never_render_credential_values() {
        const CANARY: &str = "adapter-credential-canary\r\nAuthorization: exposed";
        let headers = SignatureHeaders {
            signature: CANARY.into(),
            signature_input: CANARY.into(),
            signature_key: None,
            signature_agent: None,
        };
        let event = AdapterEvent::StepUpResponse {
            connection_id: ConnectionId::new(),
            method: "bearer".into(),
            credential: CANARY.into(),
        };

        for rendered in [format!("{headers:?}"), format!("{event:?}")] {
            assert!(!rendered.contains(CANARY), "credential leaked: {rendered}");
        }
        assert_eq!(headers.signature, CANARY);
        match event {
            AdapterEvent::StepUpResponse { credential, .. } => assert_eq!(credential, CANARY),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn transfer_status_debug_never_renders_peer_reason() {
        const CANARY: &str = "transfer-reason-canary\r\nAuthorization: exposed";
        let event = AdapterEvent::TransferStatus {
            connection_id: ConnectionId::new(),
            attempt_id: Some(TransferAttemptId::from_string(CANARY)),
            status: TransferStatus::Failed {
                status_code: 503,
                reason: CANARY.into(),
            },
        };

        let rendered = format!("{event:?}");
        assert!(
            !rendered.contains(CANARY),
            "transfer reason leaked: {rendered}"
        );
        assert!(rendered.contains("503"));
        assert!(rendered.contains("[redacted]"));
        assert!(rendered.contains("attempt_id_present"));
    }

    #[test]
    fn service_unavailable_rejection_renders_its_retry_after() {
        assert_eq!(
            format!(
                "{:?}",
                RejectReason::ServiceUnavailable {
                    retry_after_secs: Some(17)
                }
            ),
            "ServiceUnavailable { retry_after_secs: Some(17) }"
        );
        assert_eq!(
            format!(
                "{:?}",
                RejectReason::ServiceUnavailable {
                    retry_after_secs: None
                }
            ),
            "ServiceUnavailable { retry_after_secs: None }"
        );
    }

    #[test]
    fn adapter_control_diagnostics_never_render_peer_values() {
        const CANARY: &str = "adapter-control-canary\r\nAuthorization: exposed";
        let values = [
            format!(
                "{:?}",
                RejectReason::Custom {
                    code: 488,
                    phrase: CANARY.into(),
                }
            ),
            format!(
                "{:?}",
                EndReason::Failed {
                    detail: CANARY.into()
                }
            ),
            format!("{:?}", TransferTarget::Uri(CANARY.into())),
            format!(
                "{:?}",
                TransferTarget::Connection(ConnectionId::from_string(CANARY))
            ),
        ];
        for debug in values {
            assert!(!debug.contains(CANARY));
        }
    }

    #[tokio::test]
    async fn tracked_playback_reports_exact_terminal_outcome() {
        let (handle, _cancel, completion) = PlaybackHandle::new_tracked(PlaybackId::new());
        completion.finish(PlaybackOutcome::Completed);
        assert_eq!(handle.wait().await, Ok(PlaybackOutcome::Completed));
    }

    #[tokio::test]
    async fn tracked_playback_fails_closed_when_task_loses_completion() {
        let (handle, _cancel, completion) = PlaybackHandle::new_tracked(PlaybackId::new());
        drop(completion);
        assert_eq!(handle.wait().await, Err(PlaybackWaitError::CompletionLost));
    }

    #[tokio::test]
    async fn legacy_playback_is_explicitly_not_completion_aware() {
        let (handle, _cancel) = PlaybackHandle::new(PlaybackId::new());
        assert_eq!(handle.wait().await, Err(PlaybackWaitError::NotTracked));
    }
}
