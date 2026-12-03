//! RFC 8489 STUN codec, complete enough for ICE connectivity checks.
//!
//! Bytes in, bytes out — no sockets. The parser borrows the datagram and
//! verifies FINGERPRINT during parse (it is syntactic); MESSAGE-INTEGRITY
//! verification is a separate call because it needs a password the caller
//! resolves from the USERNAME, per the RFC 8489 §9.2.4 ordering.
//!
//! Only attributes the integrity HMAC covers are honoured. RFC 8489 §14.5
//! and §14.6 require a receiver to ignore everything that follows
//! MESSAGE-INTEGRITY (except MESSAGE-INTEGRITY-SHA256 and FINGERPRINT) and
//! everything that follows MESSAGE-INTEGRITY-SHA256 (except FINGERPRINT).
//! [`parse`] enforces that, so an on-path party cannot append USE-CANDIDATE,
//! PRIORITY, ICE-CONTROLLING/CONTROLLED, USERNAME or an address to a genuine
//! check and have it read as authenticated. FINGERPRINT must be the last
//! attribute; anything after it makes the message malformed.

use hmac::{Hmac, KeyInit, Mac};
use sha1::Sha1;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// RFC 8489 §5 magic cookie.
pub const MAGIC_COOKIE: u32 = 0x2112_A442;
/// Fixed STUN header length.
pub const HEADER_LEN: usize = 20;
/// Transaction id length.
pub const TXN_ID_LEN: usize = 12;

const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_USERNAME: u16 = 0x0006;
const ATTR_MESSAGE_INTEGRITY: u16 = 0x0008;
const ATTR_ERROR_CODE: u16 = 0x0009;
const ATTR_UNKNOWN_ATTRIBUTES: u16 = 0x000A;
const ATTR_MESSAGE_INTEGRITY_SHA256: u16 = 0x001C;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
const ATTR_PRIORITY: u16 = 0x0024;
const ATTR_USE_CANDIDATE: u16 = 0x0025;
const ATTR_SOFTWARE: u16 = 0x8022;
const ATTR_FINGERPRINT: u16 = 0x8028;
const ATTR_ICE_CONTROLLED: u16 = 0x8029;
const ATTR_ICE_CONTROLLING: u16 = 0x802A;

/// RFC 8489 §14.7: the CRC-32 is XORed with this before transmission.
const FINGERPRINT_XOR: u32 = 0x5354_554E;

/// Longest USERNAME value, in bytes, that [`StunMessage::try_encode`]
/// writes.
///
/// RFC 8489 §14.3 keeps USERNAME to a few hundred bytes. An ICE check's
/// USERNAME is `remote_ufrag:local_ufrag`, and RFC 8445 §5.3 allows each
/// ufrag up to 256 characters, so the longest legal ICE username is
/// 256 + 1 + 256 = 513 bytes. The cap is that: every pair of legal ICE
/// credentials encodes, and nothing longer is put on the wire.
pub const MAX_USERNAME_LEN: usize = 513;

/// STUN message class.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MessageClass {
    /// Binding request — a connectivity check or keepalive-with-consent.
    Request,
    /// Binding indication — a keepalive that expects no response.
    Indication,
    /// Success response to a request.
    SuccessResponse,
    /// Error response to a request.
    ErrorResponse,
}

/// A STUN transaction id: random per request, echoed in the response.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub struct TransactionId(pub [u8; TXN_ID_LEN]);

impl TransactionId {
    /// A fresh random transaction id.
    #[must_use]
    pub fn random() -> Self {
        let mut id = [0_u8; TXN_ID_LEN];
        rand::RngExt::fill(&mut rand::rng(), &mut id[..]);
        Self(id)
    }
}

impl std::fmt::Debug for TransactionId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Correlation material, not payload: show it, it is not a secret.
        for byte in self.0 {
            write!(formatter, "{byte:02x}")?;
        }
        Ok(())
    }
}

/// Codec-level failures. `NotStun` specifically means "hand this datagram to
/// whatever else shares the socket" rather than "protocol error".
#[derive(Debug, thiserror::Error, Eq, PartialEq)]
pub enum StunError {
    /// The datagram is not a STUN message at all.
    #[error("not a STUN message")]
    NotStun,
    /// A STUN message, but malformed.
    #[error("malformed STUN message: {0}")]
    Malformed(&'static str),
    /// FINGERPRINT was present and did not match.
    #[error("STUN fingerprint mismatch")]
    FingerprintMismatch,
}

/// One attribute a message under construction carries, in order.
#[derive(Clone, Debug)]
pub enum Attribute {
    /// USERNAME — `receiver_ufrag:sender_ufrag` for ICE checks.
    Username(String),
    /// PRIORITY — the prflx priority the check's source would have.
    Priority(u32),
    /// USE-CANDIDATE — the controlling agent nominates this pair.
    UseCandidate,
    /// ICE-CONTROLLING with the sender's tie-breaker.
    IceControlling(u64),
    /// ICE-CONTROLLED with the sender's tie-breaker.
    IceControlled(u64),
    /// XOR-MAPPED-ADDRESS — the source address the server saw.
    XorMappedAddress(SocketAddr),
    /// ERROR-CODE with a reason phrase.
    ErrorCode {
        /// Numeric code, e.g. 487.
        code: u16,
        /// Human-readable reason.
        reason: String,
    },
    /// SOFTWARE — diagnostic only.
    Software(String),
    /// UNKNOWN-ATTRIBUTES for 420 responses.
    UnknownAttributes(Vec<u16>),
}

/// A STUN message under construction.
#[derive(Debug)]
pub struct StunMessage {
    class: MessageClass,
    transaction_id: TransactionId,
    attributes: Vec<Attribute>,
}

impl StunMessage {
    /// Start a Binding message of the given class.
    #[must_use]
    pub fn binding(class: MessageClass, transaction_id: TransactionId) -> Self {
        Self {
            class,
            transaction_id,
            attributes: Vec::new(),
        }
    }

    /// Append an attribute (order is preserved on the wire).
    #[must_use]
    pub fn with(mut self, attribute: Attribute) -> Self {
        self.attributes.push(attribute);
        self
    }

    /// Encode, optionally appending MESSAGE-INTEGRITY (HMAC-SHA1 with
    /// `integrity_key`, the short-term-credential password) and FINGERPRINT.
    ///
    /// Returns an empty buffer when the message cannot be encoded (see
    /// [`Self::try_encode`] for the cases and the reason); a caller that
    /// needs to tell that apart from a sent message should use
    /// [`Self::try_encode`].
    #[must_use]
    pub fn encode(&self, integrity_key: Option<&[u8]>, fingerprint: bool) -> Vec<u8> {
        self.try_encode(integrity_key, fingerprint)
            .unwrap_or_default()
    }

    /// Encode, optionally appending MESSAGE-INTEGRITY (HMAC-SHA1 with
    /// `integrity_key`, the short-term-credential password) and FINGERPRINT.
    ///
    /// ICE connectivity checks require both; plain server-discovery Binding
    /// requests carry neither. The two length-field rewrites this performs
    /// are the RFC 8489 §14.5/§14.7 rules: the integrity HMAC is computed as
    /// if MESSAGE-INTEGRITY were the final attribute, and the fingerprint
    /// CRC as if FINGERPRINT were.
    ///
    /// # Errors
    ///
    /// [`StunError::Malformed`] when the message would not be valid on the
    /// wire: a USERNAME longer than [`MAX_USERNAME_LEN`] bytes, an
    /// ERROR-CODE outside 300-699, an attribute value too long for its
    /// 16-bit length field, or a message body too long for the header's
    /// 16-bit length field. Nothing is truncated or wrapped.
    pub fn try_encode(
        &self,
        integrity_key: Option<&[u8]>,
        fingerprint: bool,
    ) -> Result<Vec<u8>, StunError> {
        let mut buffer = Vec::with_capacity(128);
        let type_code: u16 = match self.class {
            MessageClass::Request => 0x0001,
            MessageClass::Indication => 0x0011,
            MessageClass::SuccessResponse => 0x0101,
            MessageClass::ErrorResponse => 0x0111,
        };
        buffer.extend_from_slice(&type_code.to_be_bytes());
        buffer.extend_from_slice(&0_u16.to_be_bytes());
        buffer.extend_from_slice(&MAGIC_COOKIE.to_be_bytes());
        buffer.extend_from_slice(&self.transaction_id.0);

        for attribute in &self.attributes {
            encode_attribute(&mut buffer, &self.transaction_id, attribute)?;
        }
        // Every length written below is at most the final body length, so
        // checking that one value up front covers all three rewrites.
        let trailer_len = usize::from(integrity_key.is_some()) * 24 + usize::from(fingerprint) * 8;
        body_length(buffer.len() - HEADER_LEN + trailer_len)?;

        if let Some(key) = integrity_key {
            let length_through_integrity = body_length(buffer.len() - HEADER_LEN + 24)?;
            buffer[2..4].copy_from_slice(&length_through_integrity.to_be_bytes());
            let mut mac = Hmac::<Sha1>::new_from_slice(key).expect("HMAC accepts any key length");
            mac.update(&buffer);
            let tag = mac.finalize().into_bytes();
            buffer.extend_from_slice(&ATTR_MESSAGE_INTEGRITY.to_be_bytes());
            buffer.extend_from_slice(&20_u16.to_be_bytes());
            buffer.extend_from_slice(&tag);
        }

        if fingerprint {
            // The CRC is computed over a header whose length already counts
            // the FINGERPRINT attribute itself (RFC 8489 §14.7).
            let length_through_fingerprint = body_length(buffer.len() - HEADER_LEN + 8)?;
            buffer[2..4].copy_from_slice(&length_through_fingerprint.to_be_bytes());
            let crc = crc32(&buffer) ^ FINGERPRINT_XOR;
            buffer.extend_from_slice(&ATTR_FINGERPRINT.to_be_bytes());
            buffer.extend_from_slice(&4_u16.to_be_bytes());
            buffer.extend_from_slice(&crc.to_be_bytes());
        } else {
            // No fingerprint: the header length is simply what was written.
            let final_length = body_length(buffer.len() - HEADER_LEN)?;
            buffer[2..4].copy_from_slice(&final_length.to_be_bytes());
        }
        Ok(buffer)
    }
}

/// The header's message-length field: the body must fit in 16 bits.
fn body_length(len: usize) -> Result<u16, StunError> {
    u16::try_from(len).map_err(|_| StunError::Malformed("message too long"))
}

fn encode_attribute(
    buffer: &mut Vec<u8>,
    txn: &TransactionId,
    attribute: &Attribute,
) -> Result<(), StunError> {
    let (attr_type, value): (u16, Vec<u8>) = match attribute {
        Attribute::Username(name) => {
            if name.len() > MAX_USERNAME_LEN {
                return Err(StunError::Malformed("USERNAME too long"));
            }
            (ATTR_USERNAME, name.as_bytes().to_vec())
        }
        Attribute::Priority(priority) => (ATTR_PRIORITY, priority.to_be_bytes().to_vec()),
        Attribute::UseCandidate => (ATTR_USE_CANDIDATE, Vec::new()),
        Attribute::IceControlling(tie) => (ATTR_ICE_CONTROLLING, tie.to_be_bytes().to_vec()),
        Attribute::IceControlled(tie) => (ATTR_ICE_CONTROLLED, tie.to_be_bytes().to_vec()),
        Attribute::XorMappedAddress(addr) => (ATTR_XOR_MAPPED_ADDRESS, encode_xor_addr(addr, txn)),
        Attribute::ErrorCode { code, reason } => {
            // RFC 8489 §14.8: a 3-bit class (3-6) and a number (0-99). A
            // code outside 300-699 has no encoding; casting it would write
            // some other code.
            let (true, Ok(class), Ok(number)) = (
                (300..700).contains(code),
                u8::try_from(code / 100),
                u8::try_from(code % 100),
            ) else {
                return Err(StunError::Malformed("ERROR-CODE out of range"));
            };
            let mut value = vec![0, 0, class, number];
            value.extend_from_slice(reason.as_bytes());
            (ATTR_ERROR_CODE, value)
        }
        Attribute::Software(software) => (ATTR_SOFTWARE, software.as_bytes().to_vec()),
        Attribute::UnknownAttributes(types) => (
            ATTR_UNKNOWN_ATTRIBUTES,
            types.iter().flat_map(|t| t.to_be_bytes()).collect(),
        ),
    };
    // The attribute length field is 16 bits (RFC 8489 §14); a longer value
    // would wrap it and desynchronise every attribute that follows.
    let value_len =
        u16::try_from(value.len()).map_err(|_| StunError::Malformed("attribute too long"))?;
    buffer.extend_from_slice(&attr_type.to_be_bytes());
    buffer.extend_from_slice(&value_len.to_be_bytes());
    buffer.extend_from_slice(&value);
    // Attributes are padded to 32-bit boundaries; padding bytes are ignored
    // by receivers, zero is the conventional fill. The length field above
    // carries the unpadded length.
    let padding = (4 - value.len() % 4) % 4;
    buffer.extend_from_slice(&[0_u8; 3][..padding]);
    Ok(())
}

fn encode_xor_addr(addr: &SocketAddr, txn: &TransactionId) -> Vec<u8> {
    let xor_port = addr.port() ^ (MAGIC_COOKIE >> 16) as u16;
    match addr.ip() {
        IpAddr::V4(ip) => {
            let xored = u32::from(ip) ^ MAGIC_COOKIE;
            let mut value = vec![0, 0x01];
            value.extend_from_slice(&xor_port.to_be_bytes());
            value.extend_from_slice(&xored.to_be_bytes());
            value
        }
        IpAddr::V6(ip) => {
            let mut mask = [0_u8; 16];
            mask[..4].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
            mask[4..].copy_from_slice(&txn.0);
            let raw = ip.octets();
            let mut xored = [0_u8; 16];
            for index in 0..16 {
                xored[index] = raw[index] ^ mask[index];
            }
            let mut value = vec![0, 0x02];
            value.extend_from_slice(&xor_port.to_be_bytes());
            value.extend_from_slice(&xored);
            value
        }
    }
}

/// A parsed STUN message borrowing the datagram it came from.
///
/// FINGERPRINT, when present, was already verified by [`parse`]; integrity
/// is verified separately with [`ParsedMessage::verify_integrity`] once the
/// caller has resolved the password for the USERNAME.
///
/// Every field reflects only attributes that precede MESSAGE-INTEGRITY (or
/// MESSAGE-INTEGRITY-SHA256), i.e. the span the HMAC covers. Attributes that
/// follow it are ignored, as RFC 8489 §14.5/§14.6 require.
#[derive(Debug)]
pub struct ParsedMessage<'a> {
    raw: &'a [u8],
    /// Message class.
    pub class: MessageClass,
    /// Transaction id.
    pub transaction_id: TransactionId,
    /// USERNAME attribute, when present and valid UTF-8.
    pub username: Option<&'a str>,
    /// PRIORITY attribute.
    pub priority: Option<u32>,
    /// USE-CANDIDATE presence.
    pub use_candidate: bool,
    /// ICE-CONTROLLING tie-breaker, when present.
    pub controlling: Option<u64>,
    /// ICE-CONTROLLED tie-breaker, when present.
    pub controlled: Option<u64>,
    /// XOR-MAPPED-ADDRESS, decoded.
    pub xor_mapped_address: Option<SocketAddr>,
    /// ERROR-CODE, when present.
    pub error: Option<(u16, String)>,
    /// Whether MESSAGE-INTEGRITY was present (and not preceded by
    /// MESSAGE-INTEGRITY-SHA256, which would put it outside the honoured
    /// span).
    pub has_integrity: bool,
    integrity_offset: Option<usize>,
}

/// Parse one datagram as STUN.
///
/// # Errors
///
/// [`StunError::NotStun`] when the datagram is not STUN (share-the-socket
/// case), [`StunError::Malformed`] for structural violations, and
/// [`StunError::FingerprintMismatch`] when a present FINGERPRINT fails —
/// which per RFC 8489 §7.3 means the packet must be discarded silently.
pub fn parse(data: &[u8]) -> Result<ParsedMessage<'_>, StunError> {
    if data.len() < HEADER_LEN || data[0] & 0b1100_0000 != 0 {
        return Err(StunError::NotStun);
    }
    if data[4..8] != MAGIC_COOKIE.to_be_bytes() {
        return Err(StunError::NotStun);
    }
    let type_code = u16::from_be_bytes([data[0], data[1]]);
    let class = match type_code {
        0x0001 => MessageClass::Request,
        0x0011 => MessageClass::Indication,
        0x0101 => MessageClass::SuccessResponse,
        0x0111 => MessageClass::ErrorResponse,
        _ => return Err(StunError::NotStun),
    };
    let length = u16::from_be_bytes([data[2], data[3]]) as usize;
    if !length.is_multiple_of(4) || HEADER_LEN + length != data.len() {
        return Err(StunError::Malformed("length does not match datagram"));
    }
    let mut transaction_id = [0_u8; TXN_ID_LEN];
    transaction_id.copy_from_slice(&data[8..20]);

    let mut message = ParsedMessage {
        raw: data,
        class,
        transaction_id: TransactionId(transaction_id),
        username: None,
        priority: None,
        use_candidate: false,
        controlling: None,
        controlled: None,
        xor_mapped_address: None,
        error: None,
        has_integrity: false,
        integrity_offset: None,
    };

    let mut cursor = HEADER_LEN;
    let mut fingerprint_offset: Option<usize> = None;
    // RFC 8489 §14.5/§14.6: once MESSAGE-INTEGRITY (or
    // MESSAGE-INTEGRITY-SHA256) has been seen, nothing that follows is
    // covered by the HMAC, so nothing that follows may be honoured. The one
    // exception is FINGERPRINT, which is itself verified below.
    let mut past_integrity = false;
    let mut past_integrity_sha256 = false;
    while cursor + 4 <= data.len() {
        let attr_type = u16::from_be_bytes([data[cursor], data[cursor + 1]]);
        let attr_len = u16::from_be_bytes([data[cursor + 2], data[cursor + 3]]) as usize;
        let value_start = cursor + 4;
        let value_end = value_start + attr_len;
        // Attributes are padded to a 32-bit boundary (RFC 8489 §14); the
        // padded end must still lie inside the datagram.
        let padded_end = value_end + (4 - attr_len % 4) % 4;
        if padded_end > data.len() {
            return Err(StunError::Malformed("attribute overruns datagram"));
        }
        if fingerprint_offset.is_some() {
            return Err(StunError::Malformed("attribute after FINGERPRINT"));
        }
        let value = &data[value_start..value_end];
        cursor = padded_end;

        if attr_type == ATTR_FINGERPRINT {
            if attr_len != 4 {
                return Err(StunError::Malformed("FINGERPRINT length"));
            }
            let advertised = u32::from_be_bytes([value[0], value[1], value[2], value[3]]);
            let computed = crc32(&data[..value_start - 4]) ^ FINGERPRINT_XOR;
            if advertised != computed {
                return Err(StunError::FingerprintMismatch);
            }
            fingerprint_offset = Some(value_start - 4);
            continue;
        }
        if past_integrity_sha256 {
            // Only FINGERPRINT may follow MESSAGE-INTEGRITY-SHA256 — not
            // even MESSAGE-INTEGRITY (RFC 8489 §14.6).
            continue;
        }
        if attr_type == ATTR_MESSAGE_INTEGRITY_SHA256 {
            // Not verified by this codec (ICE uses MESSAGE-INTEGRITY), but
            // it still ends the span whose attributes may be honoured.
            past_integrity_sha256 = true;
            continue;
        }
        if past_integrity {
            // Outside the HMAC: an on-path party could have added it.
            continue;
        }

        match attr_type {
            ATTR_USERNAME => message.username = std::str::from_utf8(value).ok(),
            ATTR_PRIORITY => {
                if attr_len == 4 {
                    message.priority =
                        Some(u32::from_be_bytes([value[0], value[1], value[2], value[3]]));
                }
            }
            ATTR_USE_CANDIDATE => message.use_candidate = true,
            ATTR_ICE_CONTROLLING => {
                if attr_len == 8 {
                    let mut tie = [0_u8; 8];
                    tie.copy_from_slice(value);
                    message.controlling = Some(u64::from_be_bytes(tie));
                }
            }
            ATTR_ICE_CONTROLLED => {
                if attr_len == 8 {
                    let mut tie = [0_u8; 8];
                    tie.copy_from_slice(value);
                    message.controlled = Some(u64::from_be_bytes(tie));
                }
            }
            ATTR_XOR_MAPPED_ADDRESS | ATTR_MAPPED_ADDRESS => {
                message.xor_mapped_address = decode_addr(
                    value,
                    &message.transaction_id,
                    attr_type == ATTR_XOR_MAPPED_ADDRESS,
                );
            }
            ATTR_ERROR_CODE => message.error = decode_error_code(value),
            ATTR_MESSAGE_INTEGRITY => {
                if attr_len != 20 {
                    return Err(StunError::Malformed("MESSAGE-INTEGRITY length"));
                }
                message.has_integrity = true;
                message.integrity_offset = Some(value_start - 4);
                past_integrity = true;
            }
            _ => {}
        }
    }
    Ok(message)
}

impl ParsedMessage<'_> {
    /// Verify MESSAGE-INTEGRITY with the short-term-credential password.
    ///
    /// Returns `false` when the attribute is absent or the HMAC mismatches.
    /// The HMAC input has the header length rewritten as if
    /// MESSAGE-INTEGRITY were the final attribute (RFC 8489 §14.5), which
    /// is why this recomputes over a copy.
    #[must_use]
    pub fn verify_integrity(&self, key: &[u8]) -> bool {
        let Some(offset) = self.integrity_offset else {
            return false;
        };
        let mut covered = self.raw[..offset].to_vec();
        let patched_length = (offset - HEADER_LEN + 24) as u16;
        covered[2..4].copy_from_slice(&patched_length.to_be_bytes());
        let mut mac = Hmac::<Sha1>::new_from_slice(key).expect("HMAC accepts any key length");
        mac.update(&covered);
        let expected = &self.raw[offset + 4..offset + 24];
        mac.verify_slice(expected).is_ok()
    }
}

/// ERROR-CODE (RFC 8489 §14.8): 21 reserved bits, a 3-bit class (3-6) and
/// a number (0-99), then a reason phrase. A value outside those ranges is
/// dropped rather than folded into some other code: class 3 with number
/// 187 must not read as 487.
fn decode_error_code(value: &[u8]) -> Option<(u16, String)> {
    if value.len() < 4 {
        return None;
    }
    let class = value[2] & 0x07;
    let number = value[3];
    if !(3..=6).contains(&class) || number >= 100 {
        return None;
    }
    let code = u16::from(class) * 100 + u16::from(number);
    let reason = String::from_utf8_lossy(&value[4..]).into_owned();
    Some((code, reason))
}

fn decode_addr(value: &[u8], txn: &TransactionId, xored: bool) -> Option<SocketAddr> {
    if value.len() < 8 {
        return None;
    }
    let family = value[1];
    let raw_port = u16::from_be_bytes([value[2], value[3]]);
    let port = if xored {
        raw_port ^ (MAGIC_COOKIE >> 16) as u16
    } else {
        raw_port
    };
    match family {
        0x01 => {
            let raw = u32::from_be_bytes([value[4], value[5], value[6], value[7]]);
            let ip = if xored { raw ^ MAGIC_COOKIE } else { raw };
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip)), port))
        }
        0x02 if value.len() >= 20 => {
            let mut octets = [0_u8; 16];
            octets.copy_from_slice(&value[4..20]);
            if xored {
                let mut mask = [0_u8; 16];
                mask[..4].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
                mask[4..].copy_from_slice(&txn.0);
                for index in 0..16 {
                    octets[index] ^= mask[index];
                }
            }
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(octets)), port))
        }
        _ => None,
    }
}

/// CRC-32 (ISO-HDLC), table-driven. Implemented here rather than pulling a
/// dependency: FINGERPRINT is its only caller.
fn crc32(data: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0_u32; 256];
        let mut index = 0;
        while index < 256 {
            let mut crc = index as u32;
            let mut bit = 0;
            while bit < 8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
                bit += 1;
            }
            table[index] = crc;
            index += 1;
        }
        table
    };
    let mut crc = 0xFFFF_FFFF_u32;
    for byte in data {
        crc = (crc >> 8) ^ TABLE[((crc ^ u32::from(*byte)) & 0xFF) as usize];
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 5769 §2.1 — sample request. The vector is self-validating: the
    /// FINGERPRINT covers every byte before it and the HMAC everything
    /// before *it*, so a transcription error cannot silently pass.
    const RFC5769_REQUEST: &[u8] = &[
        0x00, 0x01, 0x00, 0x58, 0x21, 0x12, 0xa4, 0x42, 0xb7, 0xe7, 0xa7, 0x01, 0xbc, 0x34, 0xd6,
        0x86, 0xfa, 0x87, 0xdf, 0xae, 0x80, 0x22, 0x00, 0x10, 0x53, 0x54, 0x55, 0x4e, 0x20, 0x74,
        0x65, 0x73, 0x74, 0x20, 0x63, 0x6c, 0x69, 0x65, 0x6e, 0x74, 0x00, 0x24, 0x00, 0x04, 0x6e,
        0x00, 0x01, 0xff, 0x80, 0x29, 0x00, 0x08, 0x93, 0x2f, 0xf9, 0xb1, 0x51, 0x26, 0x3b, 0x36,
        0x00, 0x06, 0x00, 0x09, 0x65, 0x76, 0x74, 0x6a, 0x3a, 0x68, 0x36, 0x76, 0x59, 0x20, 0x20,
        0x20, 0x00, 0x08, 0x00, 0x14, 0x9a, 0xea, 0xa7, 0x0c, 0xbf, 0xd8, 0xcb, 0x56, 0x78, 0x1e,
        0xf2, 0xb5, 0xb2, 0xd3, 0xf2, 0x49, 0xc1, 0xb5, 0x71, 0xa2, 0x80, 0x28, 0x00, 0x04, 0xe5,
        0x7a, 0x3b, 0xcf,
    ];

    /// RFC 5769 §2.2 — sample IPv4 response.
    const RFC5769_RESPONSE: &[u8] = &[
        0x01, 0x01, 0x00, 0x3c, 0x21, 0x12, 0xa4, 0x42, 0xb7, 0xe7, 0xa7, 0x01, 0xbc, 0x34, 0xd6,
        0x86, 0xfa, 0x87, 0xdf, 0xae, 0x80, 0x22, 0x00, 0x0b, 0x74, 0x65, 0x73, 0x74, 0x20, 0x76,
        0x65, 0x63, 0x74, 0x6f, 0x72, 0x20, 0x00, 0x20, 0x00, 0x08, 0x00, 0x01, 0xa1, 0x47, 0xe1,
        0x12, 0xa6, 0x43, 0x00, 0x08, 0x00, 0x14, 0x2b, 0x91, 0xf5, 0x99, 0xfd, 0x9e, 0x90, 0xc3,
        0x8c, 0x74, 0x89, 0xf9, 0x2a, 0xf9, 0xba, 0x53, 0xf0, 0x6b, 0xe7, 0xd7, 0x80, 0x28, 0x00,
        0x04, 0xc0, 0x7d, 0x4c, 0x96,
    ];

    const RFC5769_PASSWORD: &[u8] = b"VOkJxbRl1RmTxUk/WvJxBt";

    #[test]
    fn rfc5769_request_parses_and_authenticates() {
        let message = parse(RFC5769_REQUEST).expect("fingerprint must verify during parse");
        assert_eq!(message.class, MessageClass::Request);
        assert_eq!(message.username, Some("evtj:h6vY"));
        assert_eq!(message.priority, Some(0x6e00_01ff));
        assert_eq!(message.controlled, Some(0x932f_f9b1_5126_3b36));
        assert!(message.verify_integrity(RFC5769_PASSWORD));
        assert!(
            !message.verify_integrity(b"wrong password"),
            "a wrong password must not verify"
        );
    }

    #[test]
    fn rfc5769_response_parses_and_authenticates() {
        let message = parse(RFC5769_RESPONSE).expect("parse");
        assert_eq!(message.class, MessageClass::SuccessResponse);
        assert_eq!(
            message.xor_mapped_address,
            Some("192.0.2.1:32853".parse().unwrap())
        );
        assert!(message.verify_integrity(RFC5769_PASSWORD));
    }

    #[test]
    fn a_flipped_byte_fails_the_fingerprint_and_is_discarded() {
        let mut tampered = RFC5769_REQUEST.to_vec();
        tampered[45] ^= 0x01; // inside PRIORITY
        assert!(matches!(
            parse(&tampered),
            Err(StunError::FingerprintMismatch)
        ));
    }

    #[test]
    fn ice_check_roundtrip_encodes_and_authenticates() {
        let txn = TransactionId::random();
        let encoded = StunMessage::binding(MessageClass::Request, txn)
            .with(Attribute::Username("aBcD:eFgH".into()))
            .with(Attribute::Priority(0x1234_5678))
            .with(Attribute::IceControlling(42))
            .with(Attribute::UseCandidate)
            .encode(Some(b"the-short-term-password"), true);
        let parsed = parse(&encoded).expect("roundtrip parse");
        assert_eq!(parsed.class, MessageClass::Request);
        assert_eq!(parsed.username, Some("aBcD:eFgH"));
        assert_eq!(parsed.priority, Some(0x1234_5678));
        assert_eq!(parsed.controlling, Some(42));
        assert!(parsed.use_candidate);
        assert!(parsed.verify_integrity(b"the-short-term-password"));
        assert!(!parsed.verify_integrity(b"not-it"));
    }

    #[test]
    fn xor_mapped_address_roundtrips_for_both_families() {
        for addr in ["203.0.113.7:49152", "[2001:db8::7]:5004"] {
            let addr: SocketAddr = addr.parse().unwrap();
            let txn = TransactionId::random();
            let encoded = StunMessage::binding(MessageClass::SuccessResponse, txn)
                .with(Attribute::XorMappedAddress(addr))
                .encode(Some(b"pw"), true);
            let parsed = parse(&encoded).expect("parse");
            assert_eq!(parsed.xor_mapped_address, Some(addr));
        }
    }

    #[test]
    fn error_response_roundtrips_a_role_conflict() {
        let txn = TransactionId::random();
        let encoded = StunMessage::binding(MessageClass::ErrorResponse, txn)
            .with(Attribute::ErrorCode {
                code: 487,
                reason: "Role Conflict".into(),
            })
            .encode(Some(b"pw"), true);
        let parsed = parse(&encoded).expect("parse");
        assert_eq!(parsed.error, Some((487, "Role Conflict".into())));
    }

    fn request_with(attribute: Attribute) -> StunMessage {
        StunMessage::binding(MessageClass::Request, TransactionId::random()).with(attribute)
    }

    #[test]
    fn the_longest_legal_ice_username_roundtrips() {
        // Two 256-character ufrags (the RFC 8445 maximum) joined by ':'.
        let username = format!("{}:{}", "r".repeat(256), "l".repeat(256));
        assert_eq!(username.len(), MAX_USERNAME_LEN);
        let encoded = request_with(Attribute::Username(username.clone()))
            .try_encode(Some(PWD), true)
            .expect("a legal ICE username encodes");
        let parsed = parse(&encoded).expect("roundtrip parse");
        assert_eq!(parsed.username, Some(username.as_str()));
        assert!(parsed.verify_integrity(PWD));
    }

    #[test]
    fn an_over_long_username_is_rejected_not_written() {
        let username = "u".repeat(MAX_USERNAME_LEN + 1);
        assert_eq!(
            request_with(Attribute::Username(username))
                .try_encode(Some(PWD), true)
                .unwrap_err(),
            StunError::Malformed("USERNAME too long")
        );
        // Past 65535 bytes the old 16-bit cast wrapped the attribute length
        // (65_537 was written as 1) and the message came out malformed.
        let wrapping = request_with(Attribute::Username("u".repeat(65_537)));
        assert_eq!(
            wrapping.try_encode(Some(PWD), true).unwrap_err(),
            StunError::Malformed("USERNAME too long")
        );
        assert!(wrapping.encode(Some(PWD), true).is_empty());
    }

    #[test]
    fn an_attribute_too_long_for_its_length_field_is_rejected() {
        for len in [65_536, 65_537, 70_000] {
            let message = request_with(Attribute::Software("s".repeat(len)));
            assert_eq!(
                message.try_encode(None, false).unwrap_err(),
                StunError::Malformed("attribute too long"),
                "{len}-byte SOFTWARE"
            );
            assert!(message.encode(None, false).is_empty());
        }
        let reason = "r".repeat(65_536);
        assert_eq!(
            request_with(Attribute::ErrorCode { code: 400, reason })
                .try_encode(None, false)
                .unwrap_err(),
            StunError::Malformed("attribute too long")
        );
        let types = vec![0x8000_u16; 32_768];
        assert_eq!(
            request_with(Attribute::UnknownAttributes(types))
                .try_encode(None, false)
                .unwrap_err(),
            StunError::Malformed("attribute too long")
        );
    }

    #[test]
    fn a_body_too_long_for_the_header_length_is_rejected() {
        // Each attribute fits its own length field; together they do not
        // fit the header's.
        let two_halves = request_with(Attribute::Software("a".repeat(40_000)))
            .with(Attribute::Software("b".repeat(40_000)));
        assert_eq!(
            two_halves.try_encode(None, false).unwrap_err(),
            StunError::Malformed("message too long")
        );
        // A body that fits alone but not with MESSAGE-INTEGRITY and
        // FINGERPRINT appended.
        let near_limit = request_with(Attribute::Software("c".repeat(65_532 - 4)));
        let plain = near_limit.try_encode(None, false).expect("exactly fits");
        assert_eq!(plain.len(), HEADER_LEN + 65_532);
        assert_eq!(
            u16::from_be_bytes([plain[2], plain[3]]),
            65_532,
            "the header length is the body length"
        );
        assert_eq!(
            near_limit.try_encode(Some(PWD), true).unwrap_err(),
            StunError::Malformed("message too long")
        );
    }

    #[test]
    fn padding_and_lengths_stay_exact_for_every_value_length() {
        for len in 0..12 {
            let software = "x".repeat(len);
            let encoded = request_with(Attribute::Software(software))
                .try_encode(Some(PWD), true)
                .expect("encode");
            assert_eq!((encoded.len() - HEADER_LEN) % 4, 0);
            // The attribute length field is the unpadded length.
            assert_eq!(
                usize::from(u16::from_be_bytes([
                    encoded[HEADER_LEN + 2],
                    encoded[HEADER_LEN + 3]
                ])),
                len
            );
            let parsed = parse(&encoded).expect("fingerprint and length agree");
            assert!(parsed.verify_integrity(PWD));
        }
    }

    #[test]
    fn error_codes_outside_300_to_699_are_rejected() {
        for code in [0, 299, 700, 1_000, u16::MAX] {
            assert_eq!(
                request_with(Attribute::ErrorCode {
                    code,
                    reason: String::new()
                })
                .try_encode(None, false)
                .unwrap_err(),
                StunError::Malformed("ERROR-CODE out of range"),
                "code {code}"
            );
        }
        for code in [300, 487, 699] {
            let encoded =
                StunMessage::binding(MessageClass::ErrorResponse, TransactionId::random())
                    .with(Attribute::ErrorCode {
                        code,
                        reason: "r".into(),
                    })
                    .try_encode(None, true)
                    .expect("in range");
            assert_eq!(parse(&encoded).unwrap().error, Some((code, "r".into())));
        }
    }

    const PWD: &[u8] = b"the-short-term-password";

    /// Append one attribute (padded) and rewrite the header length, the way
    /// an on-path party would tamper with a captured datagram.
    fn append_attribute(wire: &mut Vec<u8>, attr_type: u16, value: &[u8]) {
        wire.extend_from_slice(&attr_type.to_be_bytes());
        wire.extend_from_slice(&(value.len() as u16).to_be_bytes());
        wire.extend_from_slice(value);
        wire.extend_from_slice(&[0_u8; 3][..(4 - value.len() % 4) % 4]);
        let length = (wire.len() - HEADER_LEN) as u16;
        wire[2..4].copy_from_slice(&length.to_be_bytes());
    }

    /// Append a correct FINGERPRINT. Anyone can compute one: it is a CRC.
    fn append_fingerprint(wire: &mut Vec<u8>) {
        let length = (wire.len() - HEADER_LEN + 8) as u16;
        wire[2..4].copy_from_slice(&length.to_be_bytes());
        let crc = crc32(wire) ^ FINGERPRINT_XOR;
        wire.extend_from_slice(&ATTR_FINGERPRINT.to_be_bytes());
        wire.extend_from_slice(&4_u16.to_be_bytes());
        wire.extend_from_slice(&crc.to_be_bytes());
    }

    fn genuine_check() -> Vec<u8> {
        StunMessage::binding(MessageClass::Request, TransactionId::random())
            .with(Attribute::Username("abcd:efgh".into()))
            .with(Attribute::Priority(1234))
            .with(Attribute::IceControlled(7))
            .encode(Some(PWD), false)
    }

    /// Regression: a genuine check with USE-CANDIDATE appended after
    /// MESSAGE-INTEGRITY by someone without the key, header length fixed.
    #[test]
    fn use_candidate_appended_after_message_integrity_is_ignored() {
        let mut wire = genuine_check();
        let original = parse(&wire).expect("genuine check parses");
        assert!(!original.use_candidate);
        assert!(original.verify_integrity(PWD));

        append_attribute(&mut wire, ATTR_USE_CANDIDATE, &[]);
        let tampered = parse(&wire).expect("trailing attributes are ignored, not fatal");
        assert!(
            !tampered.use_candidate,
            "USE-CANDIDATE outside the HMAC must not be honoured"
        );
        // The HMAC still covers exactly what it covered before.
        assert!(tampered.verify_integrity(PWD));
    }

    #[test]
    fn every_attribute_after_integrity_is_ignored_and_fingerprint_still_verifies() {
        let mut wire = genuine_check();
        let txn = parse(&wire).unwrap().transaction_id;
        append_attribute(&mut wire, ATTR_USE_CANDIDATE, &[]);
        append_attribute(&mut wire, ATTR_PRIORITY, &0xFFFF_FFFF_u32.to_be_bytes());
        append_attribute(&mut wire, ATTR_ICE_CONTROLLING, &u64::MAX.to_be_bytes());
        append_attribute(&mut wire, ATTR_ICE_CONTROLLED, &u64::MAX.to_be_bytes());
        append_attribute(&mut wire, ATTR_USERNAME, b"evil:evil");
        let evil: SocketAddr = "192.0.2.66:6666".parse().unwrap();
        append_attribute(
            &mut wire,
            ATTR_XOR_MAPPED_ADDRESS,
            &encode_xor_addr(&evil, &txn),
        );
        append_attribute(&mut wire, ATTR_ERROR_CODE, &[0, 0, 4, 87]);
        // A second MESSAGE-INTEGRITY with junk: only the first one counts.
        append_attribute(&mut wire, ATTR_MESSAGE_INTEGRITY, &[0xAB; 20]);
        append_fingerprint(&mut wire);

        let parsed = parse(&wire).expect("a correct FINGERPRINT still verifies");
        assert_eq!(parsed.username, Some("abcd:efgh"));
        assert_eq!(parsed.priority, Some(1234));
        assert!(!parsed.use_candidate);
        assert_eq!(parsed.controlling, None);
        assert_eq!(parsed.controlled, Some(7));
        assert_eq!(parsed.xor_mapped_address, None);
        assert_eq!(parsed.error, None);
        assert!(parsed.has_integrity);
        assert!(parsed.verify_integrity(PWD));
    }

    #[test]
    fn a_tampered_fingerprint_after_ignored_attributes_is_still_rejected() {
        let mut wire = genuine_check();
        append_attribute(&mut wire, ATTR_USE_CANDIDATE, &[]);
        append_fingerprint(&mut wire);
        let last = wire.len() - 1;
        wire[last] ^= 0x01;
        assert_eq!(parse(&wire).unwrap_err(), StunError::FingerprintMismatch);
    }

    #[test]
    fn attributes_after_message_integrity_sha256_are_ignored() {
        // MESSAGE-INTEGRITY, then MESSAGE-INTEGRITY-SHA256, then something
        // else: only FINGERPRINT may follow the SHA-256 variant.
        let mut wire = genuine_check();
        append_attribute(&mut wire, ATTR_MESSAGE_INTEGRITY_SHA256, &[0x11; 32]);
        append_attribute(&mut wire, ATTR_USE_CANDIDATE, &[]);
        append_fingerprint(&mut wire);
        let parsed = parse(&wire).expect("parse");
        assert!(!parsed.use_candidate);
        assert!(parsed.verify_integrity(PWD));
    }

    #[test]
    fn message_integrity_after_message_integrity_sha256_is_ignored() {
        // RFC 8489 §14.6: MESSAGE-INTEGRITY may not follow the SHA-256
        // variant, so a request ordered that way carries no integrity this
        // codec honours, and fails closed.
        let txn = TransactionId::random();
        let mut wire = StunMessage::binding(MessageClass::Request, txn)
            .with(Attribute::Username("abcd:efgh".into()))
            .encode(None, false);
        append_attribute(&mut wire, ATTR_MESSAGE_INTEGRITY_SHA256, &[0x22; 32]);
        append_attribute(&mut wire, ATTR_USE_CANDIDATE, &[]);
        // A MESSAGE-INTEGRITY that would otherwise verify.
        let offset = wire.len();
        let length = (offset - HEADER_LEN + 24) as u16;
        wire[2..4].copy_from_slice(&length.to_be_bytes());
        let mut mac = Hmac::<Sha1>::new_from_slice(PWD).unwrap();
        mac.update(&wire);
        let tag = mac.finalize().into_bytes();
        append_attribute(&mut wire, ATTR_MESSAGE_INTEGRITY, &tag);

        let parsed = parse(&wire).expect("parse");
        assert!(!parsed.use_candidate);
        assert!(!parsed.has_integrity);
        assert!(!parsed.verify_integrity(PWD));
    }

    #[test]
    fn fingerprint_that_is_not_last_is_rejected() {
        let mut wire = StunMessage::binding(MessageClass::Request, TransactionId::random())
            .with(Attribute::Username("abcd:efgh".into()))
            .encode(Some(PWD), false);
        // A FINGERPRINT whose CRC is correct for the final header length,
        // followed by one more attribute: still rejected (RFC 8489 §14.7).
        let trailer = b"trailer!";
        let final_length = (wire.len() - HEADER_LEN + 8 + 4 + trailer.len()) as u16;
        wire[2..4].copy_from_slice(&final_length.to_be_bytes());
        let crc = crc32(&wire) ^ FINGERPRINT_XOR;
        wire.extend_from_slice(&ATTR_FINGERPRINT.to_be_bytes());
        wire.extend_from_slice(&4_u16.to_be_bytes());
        wire.extend_from_slice(&crc.to_be_bytes());
        append_attribute(&mut wire, ATTR_SOFTWARE, trailer);
        assert_eq!(usize::from(final_length) + HEADER_LEN, wire.len());
        assert_eq!(
            parse(&wire).unwrap_err(),
            StunError::Malformed("attribute after FINGERPRINT")
        );

        // Appending after an ordinary FINGERPRINT also fails: the CRC no
        // longer matches the rewritten header length.
        let mut wire = StunMessage::binding(MessageClass::Request, TransactionId::random())
            .with(Attribute::Username("abcd:efgh".into()))
            .encode(Some(PWD), true);
        assert!(parse(&wire).is_ok());
        append_attribute(&mut wire, ATTR_USE_CANDIDATE, &[]);
        assert!(parse(&wire).is_err());
    }

    #[test]
    fn out_of_range_error_codes_are_dropped_not_folded() {
        assert_eq!(
            decode_error_code(&[0, 0, 4, 87, b'x']),
            Some((487, "x".into()))
        );
        // Reserved bits above the class are ignored.
        assert_eq!(
            decode_error_code(&[0xFF, 0xFF, 0xFC, 87]),
            Some((487, String::new()))
        );
        // Class 3, number 187 would have read as 487 before.
        assert_eq!(decode_error_code(&[0, 0, 3, 187]), None);
        assert_eq!(decode_error_code(&[0, 0, 7, 0]), None);
        assert_eq!(decode_error_code(&[0, 0, 2, 0]), None);
        assert_eq!(decode_error_code(&[0, 0, 4]), None);
    }

    #[test]
    fn an_attribute_overrunning_the_datagram_is_malformed() {
        let mut wire = genuine_check();
        // Claim the first attribute (USERNAME) is longer than the datagram.
        wire[HEADER_LEN + 2..HEADER_LEN + 4].copy_from_slice(&0xFFFF_u16.to_be_bytes());
        assert_eq!(
            parse(&wire).unwrap_err(),
            StunError::Malformed("attribute overruns datagram")
        );
    }

    /// Every single-byte mutation and every truncation of a real request
    /// parses or errors; none panics (no get-before-check on wire data).
    #[test]
    fn mutated_and_truncated_requests_never_panic() {
        let mut mutated = RFC5769_REQUEST.to_vec();
        for index in 0..mutated.len() {
            let original = mutated[index];
            for byte in [0x00, 0x01, 0x03, 0x7F, 0x80, 0xFE, 0xFF] {
                mutated[index] = byte;
                if let Ok(message) = parse(&mutated) {
                    let _ = message.verify_integrity(RFC5769_PASSWORD);
                }
            }
            mutated[index] = original;
        }
        for end in 0..RFC5769_REQUEST.len() {
            let mut truncated = RFC5769_REQUEST[..end].to_vec();
            if truncated.len() >= HEADER_LEN {
                let length = (truncated.len() - HEADER_LEN) as u16;
                truncated[2..4].copy_from_slice(&length.to_be_bytes());
            }
            if let Ok(message) = parse(&truncated) {
                let _ = message.verify_integrity(RFC5769_PASSWORD);
            }
        }
    }

    #[test]
    fn non_stun_datagrams_are_identified_not_errored() {
        assert!(matches!(
            parse(&[0x80, 0x00, 0x00, 0x00]),
            Err(StunError::NotStun)
        ));
        let rtp_like = [0x80_u8; 24];
        assert!(matches!(parse(&rtp_like), Err(StunError::NotStun)));
    }
}
