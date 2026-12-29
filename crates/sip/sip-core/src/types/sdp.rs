use crate::error::{Error, Result};
#[cfg(feature = "sdp")]
use crate::sdp::attributes::rid::{RidAttribute, RidDirection};
#[cfg(feature = "sdp")]
use crate::sdp::attributes::MediaDirection;
#[cfg(feature = "sdp")]
use crate::sdp::parser::parse_sdp;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

// Provide local definitions of types used from sdp module when the feature is not enabled
#[cfg(not(feature = "sdp"))]
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum MediaDirection {
    /// Both send and receive
    SendRecv,
    /// Send only
    SendOnly,
    /// Receive only
    RecvOnly,
    /// Neither send nor receive
    Inactive,
}

#[cfg(not(feature = "sdp"))]
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum RidDirection {
    /// Send direction
    Send,
    /// Receive direction
    Recv,
}

#[cfg(not(feature = "sdp"))]
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct RidAttribute {
    /// The RID identifier
    pub id: String,
    /// The direction (send/recv)
    pub direction: RidDirection,
    /// Format restrictions
    pub formats: Option<Vec<String>>,
    /// Payload type restrictions
    pub pt: Option<Vec<String>>,
    /// Additional parameters
    pub params: HashMap<String, String>,
}

#[cfg(not(feature = "sdp"))]
impl fmt::Debug for RidAttribute {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RidAttribute")
            .field("id_bytes", &self.id.len())
            .field("direction", &self.direction)
            .field("format_count", &self.formats.as_ref().map_or(0, Vec::len))
            .field("payload_type_count", &self.pt.as_ref().map_or(0, Vec::len))
            .field("parameter_count", &self.params.len())
            .finish()
    }
}

// Now all references to these types should work regardless of whether the sdp feature is enabled

// --- Placeholder Attribute Structs ---
/// Represents an RTP Map attribute (a=rtpmap)
///
/// Maps RTP payload types to media encoding names, clock rates, and encoding parameters.
/// Format: `a=rtpmap:<payload type> <encoding name>/<clock rate>[/<encoding parameters>]`
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct RtpMapAttribute {
    /// RTP payload type (numeric)
    pub payload_type: u8,
    /// Encoding name (e.g., "PCMU", "H264")
    pub encoding_name: String,
    /// Clock rate in Hertz
    pub clock_rate: u32,
    /// Optional encoding parameters (e.g., number of channels)
    pub encoding_params: Option<String>,
}

impl fmt::Debug for RtpMapAttribute {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RtpMapAttribute")
            .field("payload_type", &self.payload_type)
            .field("encoding_name_bytes", &self.encoding_name.len())
            .field("clock_rate", &self.clock_rate)
            .field("encoding_params_present", &self.encoding_params.is_some())
            .field(
                "encoding_params_bytes",
                &self.encoding_params.as_ref().map_or(0, String::len),
            )
            .finish()
    }
}

/// Represents a Format Parameters attribute (a=fmtp)
///
/// Provides additional parameters for a specified format.
/// Format: `a=fmtp:<format> <parameters>`
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct FmtpAttribute {
    /// Format identifier (typically the payload type from rtpmap)
    pub format: String,
    /// Format-specific parameters as a raw string
    pub parameters: String,
}

impl fmt::Debug for FmtpAttribute {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FmtpAttribute")
            .field("format_bytes", &self.format.len())
            .field("parameter_bytes", &self.parameters.len())
            .finish()
    }
}

/// Represents a parsed ICE Candidate attribute (RFC 5245 / 8445 / 8839).
///
/// Format: `a=candidate:<foundation> <component-id> <transport> <priority>
/// <connection-address> <port> typ <candidate-type>
/// [raddr <related-address>] [rport <related-port>] [...]`
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateAttribute {
    /// Unique identifier for this candidate
    pub foundation: String,
    /// Component ID (1 for RTP, 2 for RTCP)
    pub component_id: u32,
    /// Transport protocol (e.g., "UDP", "TCP")
    pub transport: String,
    /// Candidate priority
    pub priority: u32,
    /// Connection address (IP or FQDN)
    pub connection_address: String,
    /// Port number
    pub port: u16,
    /// Candidate type (e.g., "host", "srflx", "prflx", "relay")
    pub candidate_type: String,
    /// Related address for reflexive/relay candidates
    pub related_address: Option<String>,
    /// Related port for reflexive/relay candidates
    pub related_port: Option<u16>,
    /// Additional extension attributes as key-value pairs
    pub extensions: Vec<(String, Option<String>)>,
}

fn ice_transport_class(value: &str) -> &'static str {
    if value.eq_ignore_ascii_case("udp") {
        "udp"
    } else if value.eq_ignore_ascii_case("tcp") {
        "tcp"
    } else {
        "other"
    }
}

fn ice_candidate_type_class(value: &str) -> &'static str {
    if value.eq_ignore_ascii_case("host") {
        "host"
    } else if value.eq_ignore_ascii_case("srflx") {
        "server-reflexive"
    } else if value.eq_ignore_ascii_case("prflx") {
        "peer-reflexive"
    } else if value.eq_ignore_ascii_case("relay") {
        "relay"
    } else {
        "other"
    }
}

impl fmt::Debug for CandidateAttribute {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CandidateAttribute")
            .field("foundation_bytes", &self.foundation.len())
            .field("component_id", &self.component_id)
            .field("transport", &ice_transport_class(&self.transport))
            .field("priority", &self.priority)
            .field("address_bytes", &self.connection_address.len())
            .field("port", &self.port)
            .field(
                "candidate_type",
                &ice_candidate_type_class(&self.candidate_type),
            )
            .field("related_address_present", &self.related_address.is_some())
            .field(
                "related_address_bytes",
                &self.related_address.as_ref().map_or(0, String::len),
            )
            .field("related_port_present", &self.related_port.is_some())
            .field("extension_count", &self.extensions.len())
            .finish()
    }
}

/// ICE remote-candidates attribute (RFC 8839).
///
/// Format: `a=remote-candidates:<component-id> <connection-address> <port> ...`
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCandidateAttribute {
    pub component_id: u32,
    pub connection_address: String,
    pub port: u16,
}

impl fmt::Debug for RemoteCandidateAttribute {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RemoteCandidateAttribute")
            .field("component_id", &self.component_id)
            .field("address_bytes", &self.connection_address.len())
            .field("port", &self.port)
            .finish()
    }
}

/// Represents a parsed SSRC attribute (RFC 5576).
///
/// Format: `a=ssrc:<ssrc-id> <attribute>[:<value>]`
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SsrcAttribute {
    /// SSRC identifier
    pub ssrc_id: u32,
    /// Attribute name
    pub attribute: String,
    /// Optional attribute value
    pub value: Option<String>,
}

impl fmt::Debug for SsrcAttribute {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SsrcAttribute")
            .field("attribute_bytes", &self.attribute.len())
            .field("value_present", &self.value.is_some())
            .field("value_bytes", &self.value.as_ref().map_or(0, String::len))
            .finish()
    }
}

/// Represents an RTCP attribute (RFC 3605 / WebRTC SDP usage).
///
/// Format: `a=rtcp:<port> [<nettype> <addrtype> <connection-address>]`
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RtcpAttribute {
    pub port: u16,
    pub net_type: Option<String>,
    pub addr_type: Option<String>,
    pub connection_address: Option<String>,
}

impl fmt::Debug for RtcpAttribute {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RtcpAttribute")
            .field("port", &self.port)
            .field("network_type_present", &self.net_type.is_some())
            .field("address_type_present", &self.addr_type.is_some())
            .field("address_present", &self.connection_address.is_some())
            .field(
                "address_bytes",
                &self.connection_address.as_ref().map_or(0, String::len),
            )
            .finish()
    }
}

/// Represents an `a=ssrc-group:` attribute (RFC 5576).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SsrcGroupAttribute {
    pub semantics: String,
    pub ssrcs: Vec<u32>,
}

impl fmt::Debug for SsrcGroupAttribute {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SsrcGroupAttribute")
            .field("semantics_bytes", &self.semantics.len())
            .field("ssrc_count", &self.ssrcs.len())
            .finish()
    }
}

/// One RID alternative in a simulcast stream version.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimulcastAlternative {
    pub rid: String,
    pub paused: bool,
}

impl fmt::Debug for SimulcastAlternative {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SimulcastAlternative")
            .field("rid_bytes", &self.rid.len())
            .field("paused", &self.paused)
            .finish()
    }
}

/// One semicolon-delimited simulcast stream version.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimulcastVersion {
    pub alternatives: Vec<SimulcastAlternative>,
}

impl fmt::Debug for SimulcastVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SimulcastVersion")
            .field("alternative_count", &self.alternatives.len())
            .finish()
    }
}

/// Directional simulcast description preserving versions, alternatives, and paused markers.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimulcastDescription {
    pub direction: RidDirection,
    pub versions: Vec<SimulcastVersion>,
}

impl fmt::Debug for SimulcastDescription {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SimulcastDescription")
            .field("direction", &self.direction)
            .field("version_count", &self.versions.len())
            .finish()
    }
}

/// RFC 8864 data channel mapping attribute.
///
/// Format: `a=dcmap:<stream-id> [label="..."] [subprotocol="..."] ...`
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DcMapAttribute {
    pub stream_id: u16,
    pub parameters: Vec<(String, Option<String>)>,
}

impl fmt::Debug for DcMapAttribute {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let parameter_bytes = self
            .parameters
            .iter()
            .map(|(name, value)| name.len() + value.as_ref().map_or(0, String::len))
            .sum::<usize>();
        formatter
            .debug_struct("DcMapAttribute")
            .field("stream_id", &self.stream_id)
            .field("parameter_count", &self.parameters.len())
            .field("parameter_bytes", &parameter_bytes)
            .finish()
    }
}

/// RFC 8864 data channel subprotocol attribute.
///
/// Format: `a=dcsa:<stream-id> <attribute-line-without-a=>`
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DcsaAttribute {
    pub stream_id: u16,
    pub attribute: String,
}

impl fmt::Debug for DcsaAttribute {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DcsaAttribute")
            .field("stream_id", &self.stream_id)
            .field("attribute_bytes", &self.attribute.len())
            .finish()
    }
}

/// RFC 8866 `z=` time-zone adjustment line.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeZoneAdjustment {
    pub raw: String,
}

impl fmt::Debug for TimeZoneAdjustment {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TimeZoneAdjustment")
            .field("value_bytes", &self.raw.len())
            .finish()
    }
}

/// RFC 8866 `k=` encryption key line.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncryptionKey {
    pub raw: String,
}

impl fmt::Debug for EncryptionKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EncryptionKey")
            .field("present", &!self.raw.is_empty())
            .field("value_bytes", &self.raw.len())
            .finish()
    }
}

/// SDES crypto suites (RFC 4568 §6.2.1, RFC 6188 for AES-256 names).
///
/// Listed in rough order of carrier preference. The string forms below
/// are the wire-format names used in `a=crypto:<tag> <suite> ...`. A
/// peer may offer or accept any combination; a UAC typically lists its
/// supported suites in preferred order so the answerer can pick.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CryptoSuite {
    /// AES-128 counter mode + HMAC-SHA1 80-bit auth tag (RFC 4568 §6.2.1).
    /// Default suite — accepted everywhere SDES is supported.
    AesCm128HmacSha1_80,
    /// AES-128 counter mode + HMAC-SHA1 32-bit auth tag (RFC 4568 §6.2.1).
    /// Lower bandwidth overhead; a few legacy carriers prefer this.
    AesCm128HmacSha1_32,
    /// AES-256 counter mode + HMAC-SHA1 80-bit auth tag (RFC 6188 §6.1).
    /// Stronger key; less commonly negotiated.
    AesCm256HmacSha1_80,
    /// AES-256 counter mode + HMAC-SHA1 32-bit auth tag (RFC 6188 §6.1).
    AesCm256HmacSha1_32,
}

impl CryptoSuite {
    /// Wire-format name used in `a=crypto:<tag> <suite> ...`.
    pub fn as_str(&self) -> &'static str {
        match self {
            CryptoSuite::AesCm128HmacSha1_80 => "AES_CM_128_HMAC_SHA1_80",
            CryptoSuite::AesCm128HmacSha1_32 => "AES_CM_128_HMAC_SHA1_32",
            CryptoSuite::AesCm256HmacSha1_80 => "AES_256_CM_HMAC_SHA1_80",
            CryptoSuite::AesCm256HmacSha1_32 => "AES_256_CM_HMAC_SHA1_32",
        }
    }
}

impl std::fmt::Display for CryptoSuite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for CryptoSuite {
    type Err = crate::error::Error;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        let normalized = s.to_ascii_uppercase();
        match normalized.as_str() {
            "AES_CM_128_HMAC_SHA1_80" => Ok(CryptoSuite::AesCm128HmacSha1_80),
            "AES_CM_128_HMAC_SHA1_32" => Ok(CryptoSuite::AesCm128HmacSha1_32),
            // RFC 6188 names are AES_256_CM_..., but accept the old
            // AES_CM_256_... spelling for compatibility with earlier rvoip.
            "AES_256_CM_HMAC_SHA1_80" | "AES_CM_256_HMAC_SHA1_80" => {
                Ok(CryptoSuite::AesCm256HmacSha1_80)
            }
            "AES_256_CM_HMAC_SHA1_32" | "AES_CM_256_HMAC_SHA1_32" => {
                Ok(CryptoSuite::AesCm256HmacSha1_32)
            }
            other => Err(crate::error::Error::ParseError(format!(
                "unknown SRTP crypto-suite: {}",
                other
            ))),
        }
    }
}

/// A single SDES `a=crypto:` attribute (RFC 4568 §9.1).
///
/// Wire format:
/// ```text
/// a=crypto:<tag> <crypto-suite> inline:<base64-key>[|<lifetime>][|<mki>:<mki_len>] [<session-params>]
/// ```
///
/// - `tag` is a small integer (1..) that the answerer echoes back to
///   indicate which offered suite it accepted.
/// - `suite` is the chosen SRTP profile.
/// - `key_inline` is the base64-encoded master key + master salt (30 bytes
///   for AES-128, 46 bytes for AES-256). RFC 4568 §6.1.
/// - `lifetime` and `mki` are optional rekeying knobs; most SIP carriers
///   leave them off.
/// - `session_params` is a free-form list of `KEY=value` pairs (e.g.
///   `UNENCRYPTED_SRTCP`); rarely populated outside WebRTC.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CryptoAttribute {
    /// Crypto-suite tag (small positive integer, unique per `m=` section).
    pub tag: u32,
    /// Negotiated SRTP profile.
    pub suite: CryptoSuite,
    /// Base64-encoded inline key (master key + master salt concatenated).
    /// The caller is responsible for generating and encoding the key — sip-core
    /// stays out of the crypto path.
    pub key_inline: String,
    /// Optional `|lifetime` parameter (max packets a key may protect; most
    /// senders omit this).
    pub key_lifetime: Option<String>,
    /// Optional `|MKI:MKI_LENGTH` parameter (master key identifier);
    /// rarely populated outside WebRTC.
    pub key_mki: Option<(u32, u32)>,
    /// Optional session-params (e.g. `UNENCRYPTED_SRTP`,
    /// `UNAUTHENTICATED_SRTP`, `UNENCRYPTED_SRTCP`, `KDR=N`).
    pub session_params: Vec<String>,
}

impl fmt::Debug for CryptoAttribute {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CryptoAttribute")
            .field("tag", &self.tag)
            .field("suite", &self.suite)
            .field("key_present", &!self.key_inline.is_empty())
            .field("key_bytes", &self.key_inline.len())
            .field("lifetime_present", &self.key_lifetime.is_some())
            .field(
                "lifetime_bytes",
                &self.key_lifetime.as_ref().map_or(0, String::len),
            )
            .field("mki_present", &self.key_mki.is_some())
            .field("session_parameter_count", &self.session_params.len())
            .field(
                "session_parameter_bytes",
                &self.session_params.iter().map(String::len).sum::<usize>(),
            )
            .finish()
    }
}

impl CryptoAttribute {
    /// Construct a minimal `a=crypto:` attribute carrying just a tag,
    /// suite, and inline key. Lifetime, MKI, and session-params default
    /// to absent — the common case for SIP-trunk SDES.
    pub fn new(tag: u32, suite: CryptoSuite, key_inline: impl Into<String>) -> Self {
        Self {
            tag,
            suite,
            key_inline: key_inline.into(),
            key_lifetime: None,
            key_mki: None,
            session_params: Vec::new(),
        }
    }
}

impl std::fmt::Display for CryptoAttribute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Wire format: a=crypto:<tag> <suite> inline:<key>[|<lifetime>][|<mki>:<mki_len>] [params...]
        write!(
            f,
            "a=crypto:{} {} inline:{}",
            self.tag, self.suite, self.key_inline
        )?;
        if let Some(lifetime) = &self.key_lifetime {
            write!(f, "|{}", lifetime)?;
        }
        if let Some((mki, mki_len)) = self.key_mki {
            write!(f, "|{}:{}", mki, mki_len)?;
        }
        for param in &self.session_params {
            write!(f, " {}", param)?;
        }
        Ok(())
    }
}

/// A parsed attribute, identified by its type
#[derive(PartialEq, Clone, Serialize, Deserialize)]
pub enum ParsedAttribute {
    /// RTP format parameters, corresponds to `a=rtpmap:<payload type> <encoding name>/<clock rate>[/<encoding parameters>]`
    RtpMap(RtpMapAttribute),
    /// Format parameters, corresponds to `a=fmtp:<format> <format specific parameters>`
    Fmtp(FmtpAttribute),
    /// Media direction attributes: a=sendrecv, a=sendonly, a=recvonly, a=inactive
    Direction(MediaDirection),
    /// Packetization time, corresponds to `a=ptime:<packet time>`
    Ptime(u64),
    /// Maximum packetization time, corresponds to `a=maxptime:<maximum packet time>`
    MaxPtime(u64),
    /// ICE candidate, corresponds to `a=candidate:<foundation> <component-id> <transport> <priority> <connection-address> <port> typ <cand-type> [raddr <rel-addr>] [rport <rel-port>] [tcptype <tcp-type>] [generation <generation>]`
    Candidate(CandidateAttribute),
    /// SSRC attribute, corresponds to `a=ssrc:<ssrc-id> <attribute>[:value]`
    Ssrc(SsrcAttribute),
    /// ICE username fragment, corresponds to `a=ice-ufrag:<username>`
    IceUfrag(String),
    /// ICE password, corresponds to `a=ice-pwd:<password>`
    IcePwd(String),
    /// ICE options-lite marker, corresponds to `a=ice-lite`
    IceLite,
    /// ICE remote candidates, corresponds to `a=remote-candidates:...`
    RemoteCandidates(Vec<RemoteCandidateAttribute>),
    /// DTLS fingerprint, corresponds to `a=fingerprint:<hash-function> <fingerprint>`
    Fingerprint(String, String),
    /// DTLS setup role, corresponds to `a=setup:<role>`
    Setup(String),
    /// DTLS association identifier, corresponds to `a=tls-id:<id>`
    TlsId(String),
    /// SDES crypto attribute (RFC 4568 §9.1) for SRTP key exchange,
    /// corresponds to `a=crypto:<tag> <crypto-suite> <key-params> [<session-params>]`.
    /// One per offered/accepted crypto-suite — typically 1–4 lines per `m=`
    /// section, ranked by sender preference.
    Crypto(CryptoAttribute),
    /// Media identification, corresponds to `a=mid:<identification-tag>`
    Mid(String),
    /// Media grouping, corresponds to `a=group:<semantics> <id> <id>` ...
    Group(String, Vec<String>),
    /// BUNDLE-only marker, corresponds to `a=bundle-only`
    BundleOnly,
    /// MSID semantic declaration, corresponds to `a=msid-semantic:<semantic> [token]...`
    MsidSemantic(String, Vec<String>),
    /// RTCP port/address, corresponds to `a=rtcp:<port> [<nettype> <addrtype> <address>]`
    Rtcp(RtcpAttribute),
    /// RTCP multiplexing, corresponds to a=rtcp-mux
    RtcpMux,
    /// Reduced-size RTCP, corresponds to a=rtcp-rsize
    RtcpRsize,
    /// RTCP feedback, corresponds to `a=rtcp-fb:<payload type> <feedback type> [<feedback parameter>]`
    RtcpFb(String, String, Option<String>),
    /// Header extension, corresponds to `a=extmap:<id>[/<direction>] <URI> [<params>]`
    ExtMap(u8, Option<String>, String, Option<String>),
    /// Extmap mixed one-byte/two-byte marker, corresponds to `a=extmap-allow-mixed`
    ExtMapAllowMixed,
    /// Media stream identification, corresponds to `a=msid:<stream id> [<track id>]`
    Msid(String, Option<String>),
    /// Bandwidth information, corresponds to `b=<bwtype>:<bandwidth>`
    Bandwidth(String, u64),
    /// Restriction identifier, corresponds to `a=rid:<id> <direction> [pt=<formats>] [;<key=value>*]`
    Rid(RidAttribute),
    /// Simulcast attribute, corresponds to `a=simulcast:<send list> <recv list>`
    Simulcast(Vec<String>, Vec<String>),
    /// Structured simulcast attribute preserving alternatives and paused state.
    SimulcastStructured(Vec<SimulcastDescription>),
    /// SSRC grouping, corresponds to `a=ssrc-group:<semantics> <ssrc-id>...`
    SsrcGroup(SsrcGroupAttribute),
    /// ICE options, corresponds to `a=ice-options:<option-tag> [<option-tag>]`*
    IceOptions(Vec<String>),
    /// End of candidates, corresponds to a=end-of-candidates
    EndOfCandidates,
    /// SCTP port, corresponds to `a=sctp-port:<port>`
    SctpPort(u16),
    /// Max message size, corresponds to `a=max-message-size:<size>`
    MaxMessageSize(u64),
    /// SCTP map, corresponds to `a=sctpmap:<number> <app> <max-num-of-streams>`
    SctpMap(u16, String, u16),
    /// Data channel map, corresponds to `a=dcmap:<stream-id> ...`
    DcMap(DcMapAttribute),
    /// Data channel subprotocol attribute, corresponds to `a=dcsa:<stream-id> <attribute>`
    Dcsa(DcsaAttribute),
    /// Standard RFC 8866 category attribute, corresponds to `a=cat:<category>`
    Category(String),
    /// Standard RFC 8866 keywords attribute, corresponds to `a=keywds:<keywords>`
    Keywords(String),
    /// Standard RFC 8866 tool attribute, corresponds to `a=tool:<tool>`
    Tool(String),
    /// Standard RFC 8866 orientation attribute, corresponds to `a=orient:<orientation>`
    Orientation(String),
    /// Standard RFC 8866 conference type attribute, corresponds to `a=type:<conference-type>`
    ConferenceType(String),
    /// Standard RFC 8866 charset attribute, corresponds to `a=charset:<charset>`
    Charset(String),
    /// Standard RFC 8866 SDP language attribute, corresponds to `a=sdplang:<language-tag>`
    SdpLanguage(String),
    /// Standard RFC 8866 media language attribute, corresponds to `a=lang:<language-tag>`
    Language(String),
    /// Standard RFC 8866 framerate attribute, corresponds to `a=framerate:<rate>`
    Framerate(String),
    /// Standard RFC 8866 quality attribute, corresponds to `a=quality:<0-10>`
    Quality(u8),
    /// Flag attribute, corresponds to `a=<flag>`
    Flag(String),
    /// Value attribute, corresponds to `a=<n>:<value>`
    Value(String, String),
    /// Other attribute, corresponds to `a=<n>[:<value>]`
    Other(String, Option<String>),
}

fn setup_role_class(value: &str) -> &'static str {
    if value.eq_ignore_ascii_case("active") {
        "active"
    } else if value.eq_ignore_ascii_case("passive") {
        "passive"
    } else if value.eq_ignore_ascii_case("actpass") {
        "actpass"
    } else if value.eq_ignore_ascii_case("holdconn") {
        "holdconn"
    } else {
        "other"
    }
}

impl fmt::Debug for ParsedAttribute {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = formatter.debug_struct("ParsedAttribute");
        match self {
            Self::RtpMap(value) => {
                debug.field("kind", &"rtpmap").field("value", value);
            }
            Self::Fmtp(value) => {
                debug.field("kind", &"fmtp").field("value", value);
            }
            Self::Direction(value) => {
                debug.field("kind", &"direction").field("direction", value);
            }
            Self::Ptime(value) => {
                debug.field("kind", &"ptime").field("milliseconds", value);
            }
            Self::MaxPtime(value) => {
                debug
                    .field("kind", &"maxptime")
                    .field("milliseconds", value);
            }
            Self::Candidate(value) => {
                debug.field("kind", &"candidate").field("value", value);
            }
            Self::Ssrc(value) => {
                debug.field("kind", &"ssrc").field("value", value);
            }
            Self::IceUfrag(value) => {
                debug
                    .field("kind", &"ice-ufrag")
                    .field("value_present", &!value.is_empty())
                    .field("value_bytes", &value.len());
            }
            Self::IcePwd(value) => {
                debug
                    .field("kind", &"ice-pwd")
                    .field("value_present", &!value.is_empty())
                    .field("value_bytes", &value.len());
            }
            Self::IceLite => {
                debug.field("kind", &"ice-lite");
            }
            Self::RemoteCandidates(values) => {
                debug
                    .field("kind", &"remote-candidates")
                    .field("candidate_count", &values.len());
            }
            Self::Fingerprint(algorithm, fingerprint) => {
                debug
                    .field("kind", &"fingerprint")
                    .field("algorithm_bytes", &algorithm.len())
                    .field("fingerprint_present", &!fingerprint.is_empty())
                    .field("fingerprint_bytes", &fingerprint.len());
            }
            Self::Setup(value) => {
                debug
                    .field("kind", &"setup")
                    .field("role", &setup_role_class(value));
            }
            Self::TlsId(value) => {
                debug
                    .field("kind", &"tls-id")
                    .field("value_bytes", &value.len());
            }
            Self::Crypto(value) => {
                debug.field("kind", &"crypto").field("value", value);
            }
            Self::Mid(value) => {
                debug
                    .field("kind", &"mid")
                    .field("value_bytes", &value.len());
            }
            Self::Group(semantics, ids) => {
                debug
                    .field("kind", &"group")
                    .field("semantics_bytes", &semantics.len())
                    .field("id_count", &ids.len());
            }
            Self::BundleOnly => {
                debug.field("kind", &"bundle-only");
            }
            Self::MsidSemantic(semantic, ids) => {
                debug
                    .field("kind", &"msid-semantic")
                    .field("semantic_bytes", &semantic.len())
                    .field("id_count", &ids.len());
            }
            Self::Rtcp(value) => {
                debug.field("kind", &"rtcp").field("value", value);
            }
            Self::RtcpMux => {
                debug.field("kind", &"rtcp-mux");
            }
            Self::RtcpRsize => {
                debug.field("kind", &"rtcp-rsize");
            }
            Self::RtcpFb(payload, feedback_type, parameter) => {
                debug
                    .field("kind", &"rtcp-fb")
                    .field("payload_bytes", &payload.len())
                    .field("feedback_type_bytes", &feedback_type.len())
                    .field("parameter_present", &parameter.is_some())
                    .field(
                        "parameter_bytes",
                        &parameter.as_ref().map_or(0, String::len),
                    );
            }
            Self::ExtMap(id, direction, uri, params) => {
                debug
                    .field("kind", &"extmap")
                    .field("id", id)
                    .field("direction_present", &direction.is_some())
                    .field("uri_bytes", &uri.len())
                    .field("parameters_present", &params.is_some())
                    .field("parameter_bytes", &params.as_ref().map_or(0, String::len));
            }
            Self::ExtMapAllowMixed => {
                debug.field("kind", &"extmap-allow-mixed");
            }
            Self::Msid(stream, track) => {
                debug
                    .field("kind", &"msid")
                    .field("stream_id_bytes", &stream.len())
                    .field("track_id_present", &track.is_some())
                    .field("track_id_bytes", &track.as_ref().map_or(0, String::len));
            }
            Self::Bandwidth(kind, value) => {
                debug
                    .field("kind", &"bandwidth")
                    .field("type_bytes", &kind.len())
                    .field("value", value);
            }
            Self::Rid(value) => {
                debug.field("kind", &"rid").field("value", value);
            }
            Self::Simulcast(send, receive) => {
                debug
                    .field("kind", &"simulcast")
                    .field("send_count", &send.len())
                    .field("receive_count", &receive.len());
            }
            Self::SimulcastStructured(values) => {
                debug
                    .field("kind", &"simulcast-structured")
                    .field("description_count", &values.len());
            }
            Self::SsrcGroup(value) => {
                debug.field("kind", &"ssrc-group").field("value", value);
            }
            Self::IceOptions(values) => {
                debug
                    .field("kind", &"ice-options")
                    .field("option_count", &values.len())
                    .field(
                        "option_bytes",
                        &values.iter().map(String::len).sum::<usize>(),
                    );
            }
            Self::EndOfCandidates => {
                debug.field("kind", &"end-of-candidates");
            }
            Self::SctpPort(value) => {
                debug.field("kind", &"sctp-port").field("port", value);
            }
            Self::MaxMessageSize(value) => {
                debug
                    .field("kind", &"max-message-size")
                    .field("bytes", value);
            }
            Self::SctpMap(port, application, streams) => {
                debug
                    .field("kind", &"sctpmap")
                    .field("port", port)
                    .field("application_bytes", &application.len())
                    .field("stream_count", streams);
            }
            Self::DcMap(value) => {
                debug.field("kind", &"dcmap").field("value", value);
            }
            Self::Dcsa(value) => {
                debug.field("kind", &"dcsa").field("value", value);
            }
            Self::Category(value) => {
                debug
                    .field("kind", &"category")
                    .field("value_bytes", &value.len());
            }
            Self::Keywords(value) => {
                debug
                    .field("kind", &"keywords")
                    .field("value_bytes", &value.len());
            }
            Self::Tool(value) => {
                debug
                    .field("kind", &"tool")
                    .field("value_bytes", &value.len());
            }
            Self::Orientation(value) => {
                debug
                    .field("kind", &"orientation")
                    .field("value_bytes", &value.len());
            }
            Self::ConferenceType(value) => {
                debug
                    .field("kind", &"conference-type")
                    .field("value_bytes", &value.len());
            }
            Self::Charset(value) => {
                debug
                    .field("kind", &"charset")
                    .field("value_bytes", &value.len());
            }
            Self::SdpLanguage(value) => {
                debug
                    .field("kind", &"sdp-language")
                    .field("value_bytes", &value.len());
            }
            Self::Language(value) => {
                debug
                    .field("kind", &"language")
                    .field("value_bytes", &value.len());
            }
            Self::Framerate(value) => {
                debug
                    .field("kind", &"framerate")
                    .field("value_bytes", &value.len());
            }
            Self::Quality(value) => {
                debug.field("kind", &"quality").field("value", value);
            }
            Self::Flag(name) => {
                debug
                    .field("kind", &"flag")
                    .field("name_bytes", &name.len());
            }
            Self::Value(name, value) => {
                debug
                    .field("kind", &"value")
                    .field("name_bytes", &name.len())
                    .field("value_bytes", &value.len());
            }
            Self::Other(name, value) => {
                debug
                    .field("kind", &"other")
                    .field("name_bytes", &name.len())
                    .field("value_present", &value.is_some())
                    .field("value_bytes", &value.as_ref().map_or(0, String::len));
            }
        }
        debug.finish()
    }
}

/// Represents the Origin (o=) field in an SDP message.
///
/// Format: `o=<username> <sess-id> <sess-version> <nettype> <addrtype> <unicast-address>`
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    /// Username of the originator (often "-")
    pub username: String,
    /// Session ID (unique identifier for this session)
    pub sess_id: String, // Often u64, but spec allows more flexibility
    /// Session version (increments when session is modified)
    pub sess_version: String, // Often u64
    /// Network type (typically "IN" for Internet)
    pub net_type: String,
    /// Address type ("IP4" or "IP6")
    pub addr_type: String,
    /// Unicast address (hostname or IP address)
    pub unicast_address: String,
}

fn network_type_class(value: &str) -> &'static str {
    if value.eq_ignore_ascii_case("in") {
        "internet"
    } else {
        "other"
    }
}

fn address_type_class(value: &str) -> &'static str {
    if value.eq_ignore_ascii_case("ip4") {
        "ipv4"
    } else if value.eq_ignore_ascii_case("ip6") {
        "ipv6"
    } else {
        "other"
    }
}

impl fmt::Debug for Origin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Origin")
            .field("username_bytes", &self.username.len())
            .field("session_id_bytes", &self.sess_id.len())
            .field("session_version_bytes", &self.sess_version.len())
            .field("network_type", &network_type_class(&self.net_type))
            .field("address_type", &address_type_class(&self.addr_type))
            .field("address_bytes", &self.unicast_address.len())
            .finish()
    }
}

/// Represents the Connection Data (c=) field in an SDP message.
///
/// Format: `c=<nettype> <addrtype> <connection-address>`
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionData {
    /// Network type (typically "IN" for Internet)
    pub net_type: String,
    /// Address type ("IP4" or "IP6")
    pub addr_type: String,
    /// Connection address (IP address or FQDN)
    pub connection_address: String,
    /// Time-to-live for multicast (IPv4 only)
    pub ttl: Option<u8>,
    /// Number of addresses in multicast group
    pub multicast_count: Option<u32>,
}

impl fmt::Debug for ConnectionData {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConnectionData")
            .field("network_type", &network_type_class(&self.net_type))
            .field("address_type", &address_type_class(&self.addr_type))
            .field("address_bytes", &self.connection_address.len())
            .field("ttl_present", &self.ttl.is_some())
            .field("multicast_count_present", &self.multicast_count.is_some())
            .finish()
    }
}

/// Represents a Time Description (t=) field in an SDP message.
///
/// Format: `t=<start-time> <stop-time>`
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeDescription {
    /// Start time (NTP timestamp, 0 means session is permanent)
    pub start_time: String,
    /// Stop time (NTP timestamp, 0 means open-ended)
    pub stop_time: String,
    /// Associated repeat times (r= lines)
    pub repeat_times: Vec<RepeatTime>,
}

impl fmt::Debug for TimeDescription {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TimeDescription")
            .field("start_time_bytes", &self.start_time.len())
            .field("stop_time_bytes", &self.stop_time.len())
            .field("repeat_count", &self.repeat_times.len())
            .finish()
    }
}

/// Represents a Repeat Time (r=) field in an SDP message.
///
/// Format: `r=<repeat-interval> <active-duration> <list-of-offsets-from-start-time>`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepeatTime {
    /// Repeat interval in seconds
    pub repeat_interval: u64,
    /// Active duration in seconds
    pub active_duration: u64,
    /// Offsets from start time in seconds
    pub offsets: Vec<u64>,
}

/// Represents a complete SDP session with all its components.
///
/// An SDP session defines a multimedia session including connection information,
/// timing, and media descriptions for audio, video, and other streams.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct SdpSession {
    /// SDP protocol version (v=)
    pub version: String,
    /// Session origin information (o=)
    pub origin: Origin,
    /// Session name (s=)
    pub session_name: String,
    /// Session information/description (i=)
    pub session_info: Option<String>,
    /// Session URI (u=)
    pub uri: Option<String>,
    /// Contact email address (e=)
    pub email: Option<String>,
    /// All contact email address lines (e=). `email` mirrors the first entry.
    pub emails: Vec<String>,
    /// Contact phone number (p=)
    pub phone: Option<String>,
    /// All contact phone number lines (p=). `phone` mirrors the first entry.
    pub phones: Vec<String>,
    /// Optional connection information (c=)
    pub connection_info: Option<ConnectionData>,
    /// Time descriptions (t=)
    pub time_descriptions: Vec<TimeDescription>,
    /// Time-zone adjustment lines (z=)
    pub time_zones: Vec<TimeZoneAdjustment>,
    /// Session-level encryption key line (k=)
    pub encryption_key: Option<EncryptionKey>,
    /// Media descriptions (m=)
    pub media_descriptions: Vec<MediaDescription>,
    /// Session-level media direction
    pub direction: Option<MediaDirection>,
    /// Session-level attributes (a=)
    pub generic_attributes: Vec<ParsedAttribute>,
}

impl fmt::Debug for SdpSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SdpSession")
            .field("version_bytes", &self.version.len())
            .field("origin", &self.origin)
            .field("session_name_bytes", &self.session_name.len())
            .field("session_info_present", &self.session_info.is_some())
            .field(
                "session_info_bytes",
                &self.session_info.as_ref().map_or(0, String::len),
            )
            .field("uri_present", &self.uri.is_some())
            .field("uri_bytes", &self.uri.as_ref().map_or(0, String::len))
            .field("email_count", &self.emails.len())
            .field("phone_count", &self.phones.len())
            .field("connection_present", &self.connection_info.is_some())
            .field("time_description_count", &self.time_descriptions.len())
            .field("time_zone_count", &self.time_zones.len())
            .field("encryption_key_present", &self.encryption_key.is_some())
            .field("media_count", &self.media_descriptions.len())
            .field("direction", &self.direction)
            .field("attribute_count", &self.generic_attributes.len())
            .finish()
    }
}

impl SdpSession {
    /// Creates a new SdpSession with mandatory origin and session name.
    ///
    /// Version defaults to 0, TimeDescription defaults to t=0 0 (permanent session).
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip_core::types::sdp::{SdpSession, Origin};
    /// let origin = Origin {
    ///     username: "-".to_string(),
    ///     sess_id: "1234567890".to_string(),
    ///     sess_version: "2".to_string(),
    ///     net_type: "IN".to_string(),
    ///     addr_type: "IP4".to_string(),
    ///     unicast_address: "192.168.1.100".to_string(),
    /// };
    ///
    /// let session = SdpSession::new(origin, "SIP Call");
    /// ```
    pub fn new(origin: Origin, session_name: impl Into<String>) -> Self {
        Self {
            version: "0".to_string(),
            origin,
            session_name: session_name.into(),
            session_info: None,
            uri: None,
            email: None,
            emails: Vec::new(),
            phone: None,
            phones: Vec::new(),
            connection_info: None,
            time_descriptions: Vec::new(),
            time_zones: Vec::new(),
            encryption_key: None,
            media_descriptions: Vec::new(),
            direction: None,
            generic_attributes: Vec::new(),
        }
    }

    /// Adds a media description to the session.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip_core::types::sdp::{SdpSession, Origin, MediaDescription};
    /// # let origin = Origin {
    /// #    username: "-".to_string(),
    /// #    sess_id: "1234567890".to_string(),
    /// #    sess_version: "2".to_string(),
    /// #    net_type: "IN".to_string(),
    /// #    addr_type: "IP4".to_string(),
    /// #    unicast_address: "192.168.1.100".to_string(),
    /// # };
    /// # let mut session = SdpSession::new(origin, "SIP Call");
    /// let audio_media = MediaDescription::new("audio", 49170, "RTP/AVP", vec!["0".to_string(), "8".to_string()]);
    /// session.add_media(audio_media);
    /// ```
    pub fn add_media(&mut self, media: MediaDescription) {
        self.media_descriptions.push(media);
    }

    /// Sets session-level connection data.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip_core::types::sdp::{SdpSession, Origin, ConnectionData};
    /// # let origin = Origin {
    /// #    username: "-".to_string(),
    /// #    sess_id: "1234567890".to_string(),
    /// #    sess_version: "2".to_string(),
    /// #    net_type: "IN".to_string(),
    /// #    addr_type: "IP4".to_string(),
    /// #    unicast_address: "192.168.1.100".to_string(),
    /// # };
    /// # let session = SdpSession::new(origin, "SIP Call");
    /// let conn = ConnectionData {
    ///     net_type: "IN".to_string(),
    ///     addr_type: "IP4".to_string(),
    ///     connection_address: "192.168.1.100".to_string(),
    ///     ttl: None,                // Optional TTL for multicast (IPv4 only)
    ///     multicast_count: None,    // Optional number of addresses in multicast group
    /// };
    /// let session = session.with_connection_data(conn);
    /// ```
    pub fn with_connection_data(mut self, conn: ConnectionData) -> Self {
        self.connection_info = Some(conn);
        self
    }

    /// Adds a session-level email contact line (`e=`).
    pub fn with_email(mut self, email: impl Into<String>) -> Self {
        let email = email.into();
        if self.email.is_none() {
            self.email = Some(email.clone());
        }
        self.emails.push(email);
        self
    }

    /// Adds a session-level phone contact line (`p=`).
    pub fn with_phone(mut self, phone: impl Into<String>) -> Self {
        let phone = phone.into();
        if self.phone.is_none() {
            self.phone = Some(phone.clone());
        }
        self.phones.push(phone);
        self
    }

    /// Adds a session-level attribute.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip_core::types::sdp::{SdpSession, Origin, ParsedAttribute};
    /// # let origin = Origin {
    /// #    username: "-".to_string(),
    /// #    sess_id: "1234567890".to_string(),
    /// #    sess_version: "2".to_string(),
    /// #    net_type: "IN".to_string(),
    /// #    addr_type: "IP4".to_string(),
    /// #    unicast_address: "192.168.1.100".to_string(),
    /// # };
    /// # let session = SdpSession::new(origin, "SIP Call");
    /// let session = session.with_attribute(ParsedAttribute::Flag("ice-lite".to_string()));
    /// ```
    pub fn with_attribute(mut self, attr: ParsedAttribute) -> Self {
        // TODO: Handle setting dedicated fields vs adding to generic?
        self.generic_attributes.push(attr);
        self
    }

    /// Get the media direction (if set)
    pub fn get_direction(&self) -> Option<MediaDirection> {
        self.direction.clone()
    }

    /// Finds all session-level rtpmap attributes.
    ///
    /// Returns an iterator over references to all RtpMapAttribute values.
    pub fn rtpmaps(&self) -> impl Iterator<Item = &RtpMapAttribute> {
        self.generic_attributes.iter().filter_map(|a| match a {
            ParsedAttribute::RtpMap(rtpmap) => Some(rtpmap),
            _ => None,
        })
    }

    /// Finds the first session-level rtpmap attribute for a given payload type.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip_core::types::sdp::{SdpSession, Origin};
    /// # let session = SdpSession::new(
    /// #    Origin {
    /// #        username: "-".to_string(),
    /// #        sess_id: "1234567890".to_string(),
    /// #        sess_version: "2".to_string(),
    /// #        net_type: "IN".to_string(),
    /// #        addr_type: "IP4".to_string(),
    /// #        unicast_address: "192.168.1.100".to_string(),
    /// #    },
    /// #    "SIP Call"
    /// # );
    /// // Get the rtpmap for PCMU (payload type 0)
    /// if let Some(rtpmap) = session.get_rtpmap(0) {
    ///     println!("Encoding: {}, Clock rate: {}", rtpmap.encoding_name, rtpmap.clock_rate);
    /// }
    /// ```
    pub fn get_rtpmap(&self, payload_type: u8) -> Option<&RtpMapAttribute> {
        self.rtpmaps().find(|r| r.payload_type == payload_type)
    }

    /// Finds all session-level fmtp attributes.
    ///
    /// Returns an iterator over references to all FmtpAttribute values.
    pub fn fmtps(&self) -> impl Iterator<Item = &FmtpAttribute> {
        self.generic_attributes.iter().filter_map(|a| match a {
            ParsedAttribute::Fmtp(fmtp) => Some(fmtp),
            _ => None,
        })
    }

    /// Finds the first session-level fmtp attribute for a given format.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip_core::types::sdp::{SdpSession, Origin};
    /// # let session = SdpSession::new(
    /// #    Origin {
    /// #        username: "-".to_string(),
    /// #        sess_id: "1234567890".to_string(),
    /// #        sess_version: "2".to_string(),
    /// #        net_type: "IN".to_string(),
    /// #        addr_type: "IP4".to_string(),
    /// #        unicast_address: "192.168.1.100".to_string(),
    /// #    },
    /// #    "SIP Call"
    /// # );
    /// // Get fmtp parameters for payload type 96
    /// if let Some(fmtp) = session.get_fmtp("96") {
    ///     println!("Parameters: {}", fmtp.parameters);
    /// }
    /// ```
    pub fn get_fmtp(&self, format: &str) -> Option<&FmtpAttribute> {
        self.fmtps().find(|f| f.format == format)
    }

    /// Gets the value of a generic session-level attribute by key.
    ///
    /// Returns:
    /// - `Some(Some(value))` for attributes with values
    /// - `Some(None)` for flag attributes
    /// - `None` if the attribute doesn't exist
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip_core::types::sdp::{SdpSession, Origin, ParsedAttribute};
    /// # let mut session = SdpSession::new(
    /// #    Origin {
    /// #        username: "-".to_string(),
    /// #        sess_id: "1234567890".to_string(),
    /// #        sess_version: "2".to_string(),
    /// #        net_type: "IN".to_string(),
    /// #        addr_type: "IP4".to_string(),
    /// #        unicast_address: "192.168.1.100".to_string(),
    /// #    },
    /// #    "SIP Call"
    /// # );
    /// # session = session.with_attribute(ParsedAttribute::Value("group".to_string(), "BUNDLE audio video".to_string()));
    /// if let Some(Some(value)) = session.get_generic_attribute_value("group") {
    ///     println!("Group attribute: {}", value);
    /// }
    /// ```
    pub fn get_generic_attribute_value(&self, key: &str) -> Option<Option<&str>> {
        self.generic_attributes.iter().find_map(|a| match a {
            ParsedAttribute::Value(k, v) if k.eq_ignore_ascii_case(key) => Some(Some(v.as_str())),
            ParsedAttribute::Flag(k) if k.eq_ignore_ascii_case(key) => Some(None),
            ParsedAttribute::Other(k, v) if k.eq_ignore_ascii_case(key) => Some(v.as_deref()),
            // Add checks for dedicated fields if applicable at session level
            ParsedAttribute::Direction(_)
                if key.eq_ignore_ascii_case(
                    self.direction
                        .map(|d| d.to_string())
                        .as_deref()
                        .unwrap_or(""),
                ) =>
            {
                Some(None)
            }
            _ => None,
        })
    }
}

/// Represents an SDP Media Description section (m=...)
///
/// A media description defines a single media stream (audio, video, etc.)
/// with its transport information and attributes.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaDescription {
    /// Media type (e.g., "audio", "video", "application")
    pub media: String,
    /// Transport port number
    pub port: u16,
    /// Optional number of ports from `m=<media> <port>/<number-of-ports> ...`
    pub port_count: Option<u16>,
    /// Transport protocol (e.g., "RTP/AVP", "RTP/SAVP", "UDP/TLS/RTP/SAVP")
    pub protocol: String,
    /// Media format descriptions (payload types or format identifiers)
    pub formats: Vec<String>,
    /// Media-specific connection information (overrides session-level)
    pub connection_info: Option<ConnectionData>,
    /// All media-level connection lines. `connection_info` mirrors the first entry.
    pub connection_infos: Vec<ConnectionData>,
    /// Media-level information line (i=)
    pub media_info: Option<String>,
    /// Media-level encryption key line (k=)
    pub encryption_key: Option<EncryptionKey>,

    // --- Media-level Attributes ---
    /// Packetization time in milliseconds (a=ptime)
    pub ptime: Option<u32>,
    /// Media direction attribute
    pub direction: Option<MediaDirection>,
    // Add others like: pub rtcp_port: Option<u16>, pub mid: Option<String>, etc.
    /// Other media-level attributes
    pub generic_attributes: Vec<ParsedAttribute>,
}

fn media_type_class(value: &str) -> &'static str {
    if value.eq_ignore_ascii_case("audio") {
        "audio"
    } else if value.eq_ignore_ascii_case("video") {
        "video"
    } else if value.eq_ignore_ascii_case("application") {
        "application"
    } else if value.eq_ignore_ascii_case("message") {
        "message"
    } else if value.eq_ignore_ascii_case("text") {
        "text"
    } else {
        "other"
    }
}

fn media_protocol_class(value: &str) -> &'static str {
    if value.eq_ignore_ascii_case("RTP/AVP") {
        "rtp-avp"
    } else if value.eq_ignore_ascii_case("RTP/AVPF") {
        "rtp-avpf"
    } else if value.eq_ignore_ascii_case("RTP/SAVP") {
        "rtp-savp"
    } else if value.eq_ignore_ascii_case("RTP/SAVPF") {
        "rtp-savpf"
    } else if value.eq_ignore_ascii_case("UDP/TLS/RTP/SAVP") {
        "dtls-srtp-savp"
    } else if value.eq_ignore_ascii_case("UDP/TLS/RTP/SAVPF") {
        "dtls-srtp-savpf"
    } else if value.eq_ignore_ascii_case("UDP/DTLS/SCTP") {
        "dtls-sctp"
    } else if value.eq_ignore_ascii_case("TCP/DTLS/SCTP") {
        "dtls-sctp-tcp"
    } else {
        "other"
    }
}

impl fmt::Debug for MediaDescription {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MediaDescription")
            .field("media_type", &media_type_class(&self.media))
            .field("port", &self.port)
            .field("port_count", &self.port_count)
            .field("protocol", &media_protocol_class(&self.protocol))
            .field("format_count", &self.formats.len())
            .field("connection_present", &self.connection_info.is_some())
            .field("connection_count", &self.connection_infos.len())
            .field("media_info_present", &self.media_info.is_some())
            .field(
                "media_info_bytes",
                &self.media_info.as_ref().map_or(0, String::len),
            )
            .field("encryption_key_present", &self.encryption_key.is_some())
            .field("ptime", &self.ptime)
            .field("direction", &self.direction)
            .field("attribute_count", &self.generic_attributes.len())
            .finish()
    }
}

impl MediaDescription {
    /// Creates a new MediaDescription.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip_core::types::sdp::MediaDescription;
    /// // Create an audio media section for RTP/AVP with PCMU (0) and PCMA (8)
    /// let audio = MediaDescription::new(
    ///     "audio",
    ///     49170,
    ///     "RTP/AVP",
    ///     vec!["0".to_string(), "8".to_string()]
    /// );
    ///
    /// // Create a video media section for RTP/AVP with H264 (96)
    /// let video = MediaDescription::new(
    ///     "video",
    ///     49174,
    ///     "RTP/AVP",
    ///     vec!["96".to_string()]
    /// );
    /// ```
    pub fn new(
        media: impl Into<String>,
        port: u16,
        protocol: impl Into<String>,
        formats: Vec<String>,
    ) -> Self {
        Self {
            media: media.into(),
            port,
            port_count: None,
            protocol: protocol.into(),
            formats,
            connection_info: None,
            connection_infos: Vec::new(),
            media_info: None,
            encryption_key: None,
            ptime: None,
            direction: None,
            generic_attributes: Vec::new(),
        }
    }

    /// Sets media-level connection data.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip_core::types::sdp::{MediaDescription, ConnectionData};
    /// # let media = MediaDescription::new("audio", 49170, "RTP/AVP", vec!["0".to_string()]);
    /// let conn = ConnectionData {
    ///     net_type: "IN".to_string(),
    ///     addr_type: "IP4".to_string(),
    ///     connection_address: "192.168.1.100".to_string(),
    ///     ttl: None,                // Optional TTL for multicast (IPv4 only)
    ///     multicast_count: None,    // Optional number of addresses in multicast group
    /// };
    /// let media = media.with_connection_data(conn);
    /// ```
    pub fn with_connection_data(mut self, conn: ConnectionData) -> Self {
        if self.connection_info.is_none() {
            self.connection_info = Some(conn.clone());
        }
        self.connection_infos.push(conn);
        self
    }

    /// Sets the media-level information line (`i=`).
    pub fn with_media_info(mut self, info: impl Into<String>) -> Self {
        self.media_info = Some(info.into());
        self
    }

    /// Sets the media-level encryption key line (`k=`).
    pub fn with_encryption_key(mut self, key: EncryptionKey) -> Self {
        self.encryption_key = Some(key);
        self
    }

    /// Adds a media-level attribute.
    ///
    /// Certain attribute types (ptime, direction) will be stored in dedicated fields.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip_core::types::sdp::{MediaDescription, ParsedAttribute, RtpMapAttribute};
    /// # let media = MediaDescription::new("audio", 49170, "RTP/AVP", vec!["0".to_string()]);
    /// // Add an rtpmap attribute
    /// let rtpmap = RtpMapAttribute {
    ///     payload_type: 0,
    ///     encoding_name: "PCMU".to_string(),
    ///     clock_rate: 8000,
    ///     encoding_params: None,
    /// };
    /// let media = media.with_attribute(ParsedAttribute::RtpMap(rtpmap));
    /// ```
    pub fn with_attribute(mut self, attr: ParsedAttribute) -> Self {
        // Handle setting dedicated fields vs adding to generic collection
        match attr {
            ParsedAttribute::Ptime(v) => {
                self.ptime = Some(v as u32);
            }
            ParsedAttribute::Direction(d) => {
                self.direction = Some(d);
            }
            _ => self.generic_attributes.push(attr),
        }
        self
    }

    /// Get the media direction (if set)
    pub fn get_direction(&self) -> Option<MediaDirection> {
        self.direction.clone()
    }

    /// Gets the media-level ptime attribute, if set.
    pub fn get_ptime(&self) -> Option<u32> {
        self.ptime
    }

    /// Finds all media-level rtpmap attributes.
    ///
    /// Returns an iterator over references to all RtpMapAttribute values.
    pub fn rtpmaps(&self) -> impl Iterator<Item = &RtpMapAttribute> {
        self.generic_attributes.iter().filter_map(|a| match a {
            ParsedAttribute::RtpMap(rtpmap) => Some(rtpmap),
            _ => None,
        })
    }

    /// Finds the first media-level rtpmap attribute for a given payload type.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip_core::types::sdp::MediaDescription;
    /// # let media = MediaDescription::new("audio", 49170, "RTP/AVP", vec!["0".to_string()]);
    /// // Get the rtpmap for payload type 0 (PCMU)
    /// if let Some(rtpmap) = media.get_rtpmap(0) {
    ///     println!("Encoding: {}, Clock rate: {}", rtpmap.encoding_name, rtpmap.clock_rate);
    /// }
    /// ```
    pub fn get_rtpmap(&self, payload_type: u8) -> Option<&RtpMapAttribute> {
        self.rtpmaps().find(|r| r.payload_type == payload_type)
    }

    /// Finds all media-level fmtp attributes.
    ///
    /// Returns an iterator over references to all FmtpAttribute values.
    pub fn fmtps(&self) -> impl Iterator<Item = &FmtpAttribute> {
        self.generic_attributes.iter().filter_map(|a| match a {
            ParsedAttribute::Fmtp(fmtp) => Some(fmtp),
            _ => None,
        })
    }

    /// Finds the first media-level fmtp attribute for a given format.
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip_core::types::sdp::MediaDescription;
    /// # let media = MediaDescription::new("video", 49174, "RTP/AVP", vec!["96".to_string()]);
    /// // Get format parameters for payload type 96 (often H.264)
    /// if let Some(fmtp) = media.get_fmtp("96") {
    ///     println!("H.264 parameters: {}", fmtp.parameters);
    /// }
    /// ```
    pub fn get_fmtp(&self, format: &str) -> Option<&FmtpAttribute> {
        self.fmtps().find(|f| f.format == format)
    }

    /// Finds all media-level ICE candidate attributes.
    ///
    /// Returns an iterator over references to all CandidateAttribute values.
    pub fn candidates(&self) -> impl Iterator<Item = &CandidateAttribute> {
        self.generic_attributes.iter().filter_map(|a| match a {
            ParsedAttribute::Candidate(candidate) => Some(candidate),
            _ => None,
        })
    }

    /// Finds all media-level SSRC attributes.
    ///
    /// Returns an iterator over references to all SsrcAttribute values.
    pub fn ssrcs(&self) -> impl Iterator<Item = &SsrcAttribute> {
        self.generic_attributes.iter().filter_map(|a| match a {
            ParsedAttribute::Ssrc(ssrc) => Some(ssrc),
            _ => None,
        })
    }

    /// Gets the value of a generic media-level attribute by key.
    ///
    /// Returns:
    /// - `Some(Some(value))` for attributes with values
    /// - `Some(None)` for flag attributes
    /// - `None` if the attribute doesn't exist
    ///
    /// # Examples
    ///
    /// ```
    /// # use rvoip_sip_core::types::sdp::{MediaDescription, ParsedAttribute};
    /// # let mut media = MediaDescription::new("audio", 49170, "RTP/AVP", vec!["0".to_string()]);
    /// # media = media.with_attribute(ParsedAttribute::Value("mid".to_string(), "audio".to_string()));
    /// if let Some(Some(value)) = media.get_generic_attribute_value("mid") {
    ///     println!("Media ID: {}", value);
    /// }
    /// ```
    pub fn get_generic_attribute_value(
        &self,
        key: &str,
    ) -> Option<Option<std::borrow::Cow<'_, str>>> {
        use std::borrow::Cow;
        self.generic_attributes.iter().find_map(|a| match a {
            ParsedAttribute::Value(k, v) if k.eq_ignore_ascii_case(key) => {
                Some(Some(Cow::Borrowed(v.as_str())))
            }
            ParsedAttribute::Flag(k) if k.eq_ignore_ascii_case(key) => Some(None),
            ParsedAttribute::Other(k, v) if k.eq_ignore_ascii_case(key) => {
                Some(v.as_deref().map(Cow::Borrowed))
            }
            // A typed value is written out into an owned string.
            ParsedAttribute::Ptime(v) if key.eq_ignore_ascii_case("ptime") => {
                Some(Some(Cow::Owned(v.to_string())))
            }
            ParsedAttribute::Direction(_)
                if key.eq_ignore_ascii_case(
                    self.direction
                        .map(|d| d.to_string())
                        .as_deref()
                        .unwrap_or(""),
                ) =>
            {
                Some(None)
            }
            _ => None,
        })
    }
}

impl FromStr for SdpSession {
    type Err = Error;

    #[cfg(feature = "sdp")]
    fn from_str(s: &str) -> Result<Self> {
        use bytes::Bytes;
        // Use the actual parser when the sdp feature is enabled
        parse_sdp(&Bytes::copy_from_slice(s.as_bytes()))
    }

    #[cfg(not(feature = "sdp"))]
    fn from_str(s: &str) -> Result<Self> {
        // Create an empty session when the feature is not enabled
        Err(Error::SdpError(
            "SDP parsing requires the 'sdp' feature".to_string(),
        ))
    }
}

impl fmt::Display for ParsedAttribute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParsedAttribute::RtpMap(rtpmap) => {
                write!(
                    f,
                    "a=rtpmap:{} {}/{}",
                    rtpmap.payload_type, rtpmap.encoding_name, rtpmap.clock_rate
                )?;
                if let Some(params) = &rtpmap.encoding_params {
                    write!(f, "/{}", params)?;
                }
                Ok(())
            }
            ParsedAttribute::Fmtp(fmtp) => {
                write!(f, "a=fmtp:{} {}", fmtp.format, fmtp.parameters)
            }
            ParsedAttribute::Direction(dir) => match dir {
                MediaDirection::SendRecv => write!(f, "sendrecv"),
                MediaDirection::SendOnly => write!(f, "sendonly"),
                MediaDirection::RecvOnly => write!(f, "recvonly"),
                MediaDirection::Inactive => write!(f, "inactive"),
            },
            ParsedAttribute::Ptime(ptime) => write!(f, "a=ptime:{}", ptime),
            ParsedAttribute::MaxPtime(maxptime) => write!(f, "a=maxptime:{}", maxptime),
            ParsedAttribute::Candidate(candidate) => {
                write!(
                    f,
                    "a=candidate:{} {} {} {} {} {} typ {}",
                    candidate.foundation,
                    candidate.component_id,
                    candidate.transport,
                    candidate.priority,
                    candidate.connection_address,
                    candidate.port,
                    candidate.candidate_type
                )?;
                if let Some(rel_addr) = &candidate.related_address {
                    write!(f, " raddr {}", rel_addr)?;
                }
                if let Some(rel_port) = candidate.related_port {
                    write!(f, " rport {}", rel_port)?;
                }
                // Handle extensions as separate key-value pairs
                for (key, value) in &candidate.extensions {
                    if let Some(v) = value {
                        write!(f, " {} {}", key, v)?;
                    } else {
                        write!(f, " {}", key)?;
                    }
                }
                Ok(())
            }
            ParsedAttribute::Ssrc(ssrc) => {
                write!(f, "a=ssrc:{} {}", ssrc.ssrc_id, ssrc.attribute)?;
                if let Some(value) = &ssrc.value {
                    write!(f, ":{}", value)?;
                }
                Ok(())
            }
            ParsedAttribute::IceUfrag(ufrag) => write!(f, "a=ice-ufrag:{}", ufrag),
            ParsedAttribute::IcePwd(pwd) => write!(f, "a=ice-pwd:{}", pwd),
            ParsedAttribute::IceLite => write!(f, "a=ice-lite"),
            ParsedAttribute::RemoteCandidates(candidates) => {
                write!(f, "a=remote-candidates:")?;
                for (idx, candidate) in candidates.iter().enumerate() {
                    if idx > 0 {
                        write!(f, " ")?;
                    }
                    write!(
                        f,
                        "{} {} {}",
                        candidate.component_id, candidate.connection_address, candidate.port
                    )?;
                }
                Ok(())
            }
            ParsedAttribute::Fingerprint(hash, fingerprint) => {
                write!(f, "a=fingerprint:{} {}", hash, fingerprint)
            }
            ParsedAttribute::Setup(role) => write!(f, "a=setup:{}", role),
            ParsedAttribute::TlsId(id) => write!(f, "a=tls-id:{}", id),
            ParsedAttribute::Crypto(crypto) => write!(f, "{}", crypto),
            ParsedAttribute::Mid(id) => write!(f, "a=mid:{}", id),
            ParsedAttribute::Group(semantics, ids) => {
                write!(f, "a=group:{}", semantics)?;
                for id in ids {
                    write!(f, " {}", id)?;
                }
                Ok(())
            }
            ParsedAttribute::BundleOnly => write!(f, "a=bundle-only"),
            ParsedAttribute::MsidSemantic(semantic, tokens) => {
                write!(f, "a=msid-semantic:{}", semantic)?;
                for token in tokens {
                    write!(f, " {}", token)?;
                }
                Ok(())
            }
            ParsedAttribute::Rtcp(rtcp) => {
                write!(f, "a=rtcp:{}", rtcp.port)?;
                if let (Some(net), Some(addr_type), Some(addr)) =
                    (&rtcp.net_type, &rtcp.addr_type, &rtcp.connection_address)
                {
                    write!(f, " {} {} {}", net, addr_type, addr)?;
                }
                Ok(())
            }
            ParsedAttribute::RtcpMux => write!(f, "a=rtcp-mux"),
            ParsedAttribute::RtcpRsize => write!(f, "a=rtcp-rsize"),
            ParsedAttribute::RtcpFb(pt, feedback_type, param) => {
                write!(f, "a=rtcp-fb:{} {}", pt, feedback_type)?;
                if let Some(p) = param {
                    write!(f, " {}", p)?;
                }
                Ok(())
            }
            ParsedAttribute::ExtMap(id, direction, uri, params) => {
                write!(f, "a=extmap:{}", id)?;
                if let Some(dir_str) = direction {
                    write!(f, "/{}", dir_str)?;
                }
                write!(f, " {}", uri)?;
                if let Some(p) = params {
                    write!(f, " {}", p)?;
                }
                Ok(())
            }
            ParsedAttribute::ExtMapAllowMixed => write!(f, "a=extmap-allow-mixed"),
            ParsedAttribute::Msid(stream_id, track_id) => {
                write!(f, "a=msid:{}", stream_id)?;
                if let Some(id) = track_id {
                    write!(f, " {}", id)?;
                }
                Ok(())
            }
            ParsedAttribute::Rid(rid) => {
                write!(
                    f,
                    "a=rid:{} {}",
                    rid.id,
                    match rid.direction {
                        RidDirection::Send => "send",
                        RidDirection::Recv => "recv",
                    }
                )?;

                // Format payload types
                if !rid.formats.is_empty() {
                    write!(f, " pt={}", rid.formats.join(","))?;
                }

                // Format restrictions
                if !rid.restrictions.is_empty() {
                    for (key, value) in &rid.restrictions {
                        write!(f, ";{}={}", key, value)?;
                    }
                }

                Ok(())
            }
            ParsedAttribute::Simulcast(send, recv) => {
                write!(f, "a=simulcast:")?;
                let mut first = true;

                if !send.is_empty() {
                    write!(f, "send {}", send.join(";"))?;
                    first = false;
                }

                if !recv.is_empty() {
                    if !first {
                        write!(f, " ")?;
                    }
                    write!(f, "recv {}", recv.join(";"))?;
                }

                Ok(())
            }
            ParsedAttribute::SimulcastStructured(descriptions) => {
                write!(f, "a=simulcast:")?;
                for (desc_idx, desc) in descriptions.iter().enumerate() {
                    if desc_idx > 0 {
                        write!(f, " ")?;
                    }
                    let direction = match desc.direction {
                        RidDirection::Send => "send",
                        RidDirection::Recv => "recv",
                    };
                    write!(f, "{} ", direction)?;
                    for (version_idx, version) in desc.versions.iter().enumerate() {
                        if version_idx > 0 {
                            write!(f, ";")?;
                        }
                        for (alt_idx, alt) in version.alternatives.iter().enumerate() {
                            if alt_idx > 0 {
                                write!(f, ",")?;
                            }
                            if alt.paused {
                                write!(f, "~")?;
                            }
                            write!(f, "{}", alt.rid)?;
                        }
                    }
                }
                Ok(())
            }
            ParsedAttribute::SsrcGroup(group) => {
                write!(f, "a=ssrc-group:{}", group.semantics)?;
                for ssrc in &group.ssrcs {
                    write!(f, " {}", ssrc)?;
                }
                Ok(())
            }
            ParsedAttribute::IceOptions(options) => {
                write!(f, "a=ice-options:{}", options.join(" "))
            }
            ParsedAttribute::EndOfCandidates => write!(f, "a=end-of-candidates"),
            ParsedAttribute::SctpPort(port) => write!(f, "a=sctp-port:{}", port),
            ParsedAttribute::MaxMessageSize(size) => write!(f, "a=max-message-size:{}", size),
            ParsedAttribute::SctpMap(number, app, streams) => {
                write!(f, "a=sctpmap:{} {} {}", number, app, streams)
            }
            ParsedAttribute::DcMap(dcmap) => {
                write!(f, "a=dcmap:{}", dcmap.stream_id)?;
                for (key, value) in &dcmap.parameters {
                    write!(f, " {}", key)?;
                    if let Some(value) = value {
                        write!(f, "={}", value)?;
                    }
                }
                Ok(())
            }
            ParsedAttribute::Dcsa(dcsa) => {
                write!(f, "a=dcsa:{} {}", dcsa.stream_id, dcsa.attribute)
            }
            ParsedAttribute::Bandwidth(bwtype, bandwidth) => {
                write!(f, "b={}:{}", bwtype, bandwidth)
            }
            ParsedAttribute::Category(value) => write!(f, "a=cat:{}", value),
            ParsedAttribute::Keywords(value) => write!(f, "a=keywds:{}", value),
            ParsedAttribute::Tool(value) => write!(f, "a=tool:{}", value),
            ParsedAttribute::Orientation(value) => write!(f, "a=orient:{}", value),
            ParsedAttribute::ConferenceType(value) => write!(f, "a=type:{}", value),
            ParsedAttribute::Charset(value) => write!(f, "a=charset:{}", value),
            ParsedAttribute::SdpLanguage(value) => write!(f, "a=sdplang:{}", value),
            ParsedAttribute::Language(value) => write!(f, "a=lang:{}", value),
            ParsedAttribute::Framerate(value) => write!(f, "a=framerate:{}", value),
            ParsedAttribute::Quality(value) => write!(f, "a=quality:{}", value),
            ParsedAttribute::Flag(name) => write!(f, "a={}", name),
            ParsedAttribute::Value(name, value) => write!(f, "a={}:{}", name, value),
            ParsedAttribute::Other(name, value) => {
                if let Some(val) = value {
                    write!(f, "a={}:{}", name, val)
                } else {
                    write!(f, "a={}", name)
                }
            }
        }
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} {} {} {} {}",
            self.username,
            self.sess_id,
            self.sess_version,
            self.net_type,
            self.addr_type,
            self.unicast_address
        )
    }
}

impl fmt::Display for ConnectionData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut address = self.connection_address.clone();

        // Add TTL if present
        if let Some(ttl) = self.ttl {
            address.push_str(&format!("/{}", ttl));

            // Add multicast count if present
            if let Some(count) = self.multicast_count {
                address.push_str(&format!("/{}", count));
            }
        }

        write!(f, "{} {} {}", self.net_type, self.addr_type, address)
    }
}

impl fmt::Display for TimeDescription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.start_time, self.stop_time)
    }
}

impl fmt::Display for RepeatTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.repeat_interval, self.active_duration)?;
        for offset in &self.offsets {
            write!(f, " {}", offset)?;
        }
        Ok(())
    }
}

impl fmt::Display for TimeZoneAdjustment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.raw)
    }
}

impl fmt::Display for EncryptionKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.raw)
    }
}

impl fmt::Display for MediaDescription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // m=
        let port = if let Some(port_count) = self.port_count {
            format!("{}/{}", self.port, port_count)
        } else {
            self.port.to_string()
        };
        write!(
            f,
            "m={} {} {} {}\r\n",
            self.media,
            port,
            self.protocol,
            self.formats.join(" ")
        )?;

        // Optional i=
        if let Some(info) = &self.media_info {
            write!(f, "i={}\r\n", info)?;
        }

        // Optional c=
        if !self.connection_infos.is_empty() {
            for conn in &self.connection_infos {
                write!(f, "c={}\r\n", conn)?;
            }
        } else if let Some(conn) = &self.connection_info {
            write!(f, "c={}\r\n", conn)?;
        }

        // Optional b= lines, which RFC 8866 orders before k= and a=.
        for attr in &self.generic_attributes {
            if matches!(attr, ParsedAttribute::Bandwidth(_, _)) {
                write!(f, "{}\r\n", attr)?;
            }
        }

        // Optional k=
        if let Some(key) = &self.encryption_key {
            write!(f, "k={}\r\n", key)?;
        }

        // Dedicated Attributes for Media
        if let Some(ptime) = self.ptime {
            write!(f, "a=ptime:{}\r\n", ptime)?;
        }
        if let Some(ref direction) = self.direction {
            // RFC 8866 §5 requires CRLF between SDP lines; `writeln!`
            // would emit LF only, so use explicit `\r\n`.
            match direction {
                MediaDirection::SendRecv => write!(f, "a=sendrecv\r\n")?,
                MediaDirection::SendOnly => write!(f, "a=sendonly\r\n")?,
                MediaDirection::RecvOnly => write!(f, "a=recvonly\r\n")?,
                MediaDirection::Inactive => write!(f, "a=inactive\r\n")?,
            }
        }

        // Other attributes for this media
        for attr in &self.generic_attributes {
            // Avoid re-printing attributes handled by dedicated fields
            if matches!(
                attr,
                ParsedAttribute::Ptime(_)
                    | ParsedAttribute::Direction(_)
                    | ParsedAttribute::Bandwidth(_, _)
            ) {
                continue;
            }
            write!(f, "{}\r\n", attr)?;
        }
        Ok(())
    }
}

impl fmt::Display for SdpSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Mandatory lines
        write!(f, "v={}\r\n", self.version)?;
        write!(f, "o={}\r\n", self.origin)?;
        write!(f, "s={}\r\n", self.session_name)?;

        if let Some(info) = &self.session_info {
            write!(f, "i={}\r\n", info)?;
        }

        if let Some(uri) = &self.uri {
            write!(f, "u={}\r\n", uri)?;
        }

        if !self.emails.is_empty() {
            for email in &self.emails {
                write!(f, "e={}\r\n", email)?;
            }
        } else if let Some(email) = &self.email {
            write!(f, "e={}\r\n", email)?;
        }

        if !self.phones.is_empty() {
            for phone in &self.phones {
                write!(f, "p={}\r\n", phone)?;
            }
        } else if let Some(phone) = &self.phone {
            write!(f, "p={}\r\n", phone)?;
        }

        // Optional session c=
        if let Some(conn) = &self.connection_info {
            write!(f, "c={}\r\n", conn)?;
        }

        // Optional b= lines, which RFC 8866 orders before t=.
        for attr in &self.generic_attributes {
            if matches!(attr, ParsedAttribute::Bandwidth(_, _)) {
                write!(f, "{}\r\n", attr)?;
            }
        }

        // t=
        for time in &self.time_descriptions {
            write!(f, "t={}\r\n", time)?;
            for repeat in &time.repeat_times {
                write!(f, "r={}\r\n", repeat)?;
            }
        }

        for time_zone in &self.time_zones {
            write!(f, "z={}\r\n", time_zone)?;
        }

        if let Some(key) = &self.encryption_key {
            write!(f, "k={}\r\n", key)?;
        }

        // Dedicated Session Attributes
        if let Some(ref direction) = self.direction {
            // RFC 8866 §5 — see note in MediaDescription's Display.
            match direction {
                MediaDirection::SendRecv => write!(f, "a=sendrecv\r\n")?,
                MediaDirection::SendOnly => write!(f, "a=sendonly\r\n")?,
                MediaDirection::RecvOnly => write!(f, "a=recvonly\r\n")?,
                MediaDirection::Inactive => write!(f, "a=inactive\r\n")?,
            }
        }
        // Add other dedicated session attributes here...

        // Other session-level attributes
        for attr in &self.generic_attributes {
            // Avoid re-printing attributes handled by dedicated fields
            if matches!(
                attr,
                ParsedAttribute::Direction(_) | ParsedAttribute::Bandwidth(_, _)
            ) {
                continue;
            }
            write!(f, "{}\r\n", attr)?;
        }

        // Media descriptions
        for media in &self.media_descriptions {
            write!(f, "{}", media)?;
        }

        Ok(())
    }
}

// Add Display implementations for enums when the sdp feature is not enabled
#[cfg(not(feature = "sdp"))]
impl std::fmt::Display for MediaDirection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MediaDirection::SendRecv => write!(f, "sendrecv"),
            MediaDirection::SendOnly => write!(f, "sendonly"),
            MediaDirection::RecvOnly => write!(f, "recvonly"),
            MediaDirection::Inactive => write!(f, "inactive"),
        }
    }
}

#[cfg(not(feature = "sdp"))]
impl std::fmt::Display for RidDirection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RidDirection::Send => write!(f, "send"),
            RidDirection::Recv => write!(f, "recv"),
        }
    }
}

#[cfg(test)]
mod diagnostic_safety_tests {
    use super::*;
    use std::collections::HashMap;

    fn assert_canaries_absent(debug: &str, canaries: &[&str]) {
        for canary in canaries {
            assert!(
                !debug.contains(canary),
                "SDP Debug reflected {canary}: {debug}"
            );
        }
    }

    #[test]
    fn sdp_debug_is_metadata_only_directly_and_through_session_enclosures() {
        const USERNAME: &str = "origin-username-debug-canary";
        const SESSION_ID: &str = "origin-session-id-debug-canary";
        const ADDRESS: &str = "address-debug-canary.invalid";
        const SESSION_NAME: &str = "session-name-debug-canary";
        const CONTACT: &str = "contact-debug-canary@example.invalid";
        const KEY: &str = "inline-srtp-key-debug-canary";
        const ICE_UFRAG: &str = "ice-ufrag-debug-canary";
        const ICE_PWD: &str = "ice-password-debug-canary";
        const FINGERPRINT: &str = "fingerprint-debug-canary";
        const MEDIA_INFO: &str = "media-info-debug-canary";
        const GENERIC: &str = "generic-attribute-debug-canary";
        const RID: &str = "rid-debug-canary";

        let canaries = [
            USERNAME,
            SESSION_ID,
            ADDRESS,
            SESSION_NAME,
            CONTACT,
            KEY,
            ICE_UFRAG,
            ICE_PWD,
            FINGERPRINT,
            MEDIA_INFO,
            GENERIC,
            RID,
        ];

        let origin = Origin {
            username: USERNAME.into(),
            sess_id: SESSION_ID.into(),
            sess_version: "1".into(),
            net_type: "IN".into(),
            addr_type: "IP4".into(),
            unicast_address: ADDRESS.into(),
        };
        let connection = ConnectionData {
            net_type: "IN".into(),
            addr_type: "IP4".into(),
            connection_address: ADDRESS.into(),
            ttl: None,
            multicast_count: None,
        };
        let encryption_key = EncryptionKey { raw: KEY.into() };
        let crypto = CryptoAttribute::new(1, CryptoSuite::AesCm128HmacSha1_80, KEY);
        let candidate = CandidateAttribute {
            foundation: GENERIC.into(),
            component_id: 1,
            transport: "UDP".into(),
            priority: 1,
            connection_address: ADDRESS.into(),
            port: 50_000,
            candidate_type: "host".into(),
            related_address: Some(ADDRESS.into()),
            related_port: Some(50_001),
            extensions: vec![(GENERIC.into(), Some(GENERIC.into()))],
        };
        let rid = RidAttribute {
            id: RID.into(),
            direction: RidDirection::Send,
            formats: vec!["111".into()],
            restrictions: HashMap::from([(GENERIC.into(), GENERIC.into())]),
        };
        let attributes = vec![
            ParsedAttribute::IceUfrag(ICE_UFRAG.into()),
            ParsedAttribute::IcePwd(ICE_PWD.into()),
            ParsedAttribute::Fingerprint("sha-256".into(), FINGERPRINT.into()),
            ParsedAttribute::Crypto(crypto.clone()),
            ParsedAttribute::Candidate(candidate.clone()),
            ParsedAttribute::Rid(rid.clone()),
            ParsedAttribute::Value(GENERIC.into(), GENERIC.into()),
        ];

        let mut media = MediaDescription::new(GENERIC, 49_170, GENERIC, vec![GENERIC.into()])
            .with_connection_data(connection.clone())
            .with_media_info(MEDIA_INFO)
            .with_encryption_key(encryption_key.clone());
        for attribute in attributes.clone() {
            media = media.with_attribute(attribute);
        }

        let mut session = SdpSession::new(origin.clone(), SESSION_NAME)
            .with_connection_data(connection.clone())
            .with_email(CONTACT)
            .with_phone(CONTACT);
        session.uri = Some(CONTACT.into());
        session.time_zones.push(TimeZoneAdjustment {
            raw: GENERIC.into(),
        });
        session.encryption_key = Some(encryption_key.clone());
        session.media_descriptions.push(media.clone());
        session.generic_attributes = attributes.clone();

        for debug in [
            format!("{origin:?}"),
            format!("{connection:?}"),
            format!("{encryption_key:?}"),
            format!("{crypto:?}"),
            format!("{candidate:?}"),
            format!("{rid:?}"),
            format!("{media:?}"),
            format!("{session:?}"),
        ] {
            assert_canaries_absent(&debug, &canaries);
        }
        for attribute in &attributes {
            assert_canaries_absent(&format!("{attribute:?}"), &canaries);
        }

        let wire = session.to_string();
        for expected in [USERNAME, SESSION_ID, ADDRESS, SESSION_NAME, KEY, ICE_PWD] {
            assert!(wire.contains(expected), "wire rendering lost {expected}");
        }
        assert!(serde_json::to_string(&session).unwrap().contains(ICE_UFRAG));
        assert!(crypto.to_string().contains(KEY));
    }

    #[test]
    fn sensitive_sdp_containers_cannot_regain_derived_debug() {
        let source = include_str!("sdp.rs");
        for declaration in [
            "pub struct CandidateAttribute",
            "pub struct RemoteCandidateAttribute",
            "pub struct SsrcAttribute",
            "pub struct RtcpAttribute",
            "pub struct EncryptionKey",
            "pub struct CryptoAttribute",
            "pub enum ParsedAttribute",
            "pub struct Origin",
            "pub struct ConnectionData",
            "pub struct SdpSession",
            "pub struct MediaDescription",
        ] {
            let declaration_offset = source.find(declaration).unwrap();
            let derive_offset = source[..declaration_offset].rfind("#[derive(").unwrap();
            let derive = &source[derive_offset..declaration_offset];
            assert!(
                !derive.contains("Debug"),
                "{declaration} regained raw derived Debug: {derive}"
            );
        }
    }
}
