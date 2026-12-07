//! JWE General JSON Serialization for encrypted vCons (feature `jwe`).
//!
//! The vCon draft encrypts the *signed* form: a [`SignedVcon`] is the JWE
//! plaintext, and the result uses the General JWE JSON Serialization
//! (RFC 7516 §7.2.1) with `cty`, `enc` and `uuid` in the shared
//! unprotected header and `alg` in the recipient header.
//!
//! Encryption is always an explicit operation with a caller-chosen key
//! management algorithm ([`JweAlgorithm`]) and content encryption
//! algorithm ([`JweEncryption`]). Decryption takes a caller-supplied key
//! resolver, so key selection (for example per tenant, or across key
//! rotation by `kid`) stays with the caller; there is no global key store.
//!
//! This version produces and accepts exactly one recipient.
//!
//! Errors are deliberately terse ([`JweError`]): they never include key
//! material, plaintext, or the reason a decryption failed, and every
//! cryptographic failure after key resolution is reported as
//! [`JweError::Decryption`].

use std::collections::BTreeMap;

use aws_lc_rs::aead::{self, Aad, LessSafeKey, Nonce, UnboundKey};
use aws_lc_rs::agreement::{self, PrivateKey, UnparsedPublicKey, ECDH_P256};
use aws_lc_rs::cipher::{
    DecryptionContext, PaddedBlockDecryptingKey, PaddedBlockEncryptingKey, UnboundCipherKey,
    AES_256,
};
use aws_lc_rs::constant_time;
use aws_lc_rs::hmac;
use aws_lc_rs::iv::FixedLength;
use aws_lc_rs::key_wrap::{self, KeyEncryptionKey, KeyWrap};
use aws_lc_rs::rand;
use aws_lc_rs::rsa::{
    OaepAlgorithm, OaepPrivateDecryptingKey, OaepPublicEncryptingKey, PrivateDecryptingKey,
    PublicEncryptingKey, OAEP_SHA1_MGF1SHA1, OAEP_SHA256_MGF1SHA256,
};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::{encode_base64url, SignedVcon, Vcon};

/// Content type placed in the unprotected header, as the vCon draft
/// recommends for an uncompressed vCon.
pub const JWE_CONTENT_TYPE: &str = "application/vcon";

/// Default upper bound on an encrypted vCon accepted for decryption.
pub const DEFAULT_MAX_JWE_BYTES: usize = 64 * 1024 * 1024;

const MIN_RSA_BITS: usize = 2048;
const MAX_ENCRYPTED_KEY_BYTES: usize = 1024;
const MAX_PARTY_INFO_BYTES: usize = 1024;
const P256_COORDINATE_BYTES: usize = 32;

/// JWE key management algorithm (`alg`).
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JweAlgorithm {
    /// `RSA-OAEP` (SHA-1). The vCon draft's recommended value.
    RsaOaep,
    /// `RSA-OAEP-256` (SHA-256).
    RsaOaep256,
    /// `A256KW`: AES-256 key wrap with a shared symmetric key.
    A256Kw,
    /// `ECDH-ES+A256KW` on P-256.
    EcdhEsA256Kw,
    /// `dir`: the shared symmetric key is the content encryption key.
    Direct,
}

impl JweAlgorithm {
    /// Registered JOSE name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RsaOaep => "RSA-OAEP",
            Self::RsaOaep256 => "RSA-OAEP-256",
            Self::A256Kw => "A256KW",
            Self::EcdhEsA256Kw => "ECDH-ES+A256KW",
            Self::Direct => "dir",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "RSA-OAEP" => Self::RsaOaep,
            "RSA-OAEP-256" => Self::RsaOaep256,
            "A256KW" => Self::A256Kw,
            "ECDH-ES+A256KW" => Self::EcdhEsA256Kw,
            "dir" => Self::Direct,
            _ => return None,
        })
    }
}

/// JWE content encryption algorithm (`enc`).
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JweEncryption {
    /// `A256CBC-HS512`. The vCon draft's recommended value.
    A256CbcHs512,
    /// `A256GCM`.
    A256Gcm,
}

impl JweEncryption {
    /// Registered JOSE name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::A256CbcHs512 => "A256CBC-HS512",
            Self::A256Gcm => "A256GCM",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "A256CBC-HS512" => Self::A256CbcHs512,
            "A256GCM" => Self::A256Gcm,
            _ => return None,
        })
    }

    /// Content encryption key length in bytes.
    pub fn key_len(self) -> usize {
        match self {
            Self::A256CbcHs512 => 64,
            Self::A256Gcm => 32,
        }
    }

    fn iv_len(self) -> usize {
        match self {
            Self::A256CbcHs512 => 16,
            Self::A256Gcm => 12,
        }
    }

    fn tag_len(self) -> usize {
        match self {
            Self::A256CbcHs512 => 32,
            Self::A256Gcm => 16,
        }
    }
}

/// Encrypted vCon in General JWE JSON Serialization.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EncryptedVcon {
    /// Base64url-encoded integrity-protected header, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protected: Option<String>,
    /// Shared unprotected header (`cty`, `enc`, `uuid`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unprotected: Option<Map<String, Value>>,
    pub recipients: Vec<JweRecipient>,
    /// Base64url-encoded additional authenticated data, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aad: Option<String>,
    pub iv: String,
    pub ciphertext: String,
    pub tag: String,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// One JWE recipient.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JweRecipient {
    /// Per-recipient unprotected header (`alg`, optional `kid`, `epk`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<Map<String, Value>>,
    /// Base64url-encoded encrypted content encryption key. Absent for `dir`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypted_key: Option<String>,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Header values offered to a decryption key resolver.
#[non_exhaustive]
#[derive(Clone, Debug)]
pub struct JweRecipientInfo<'a> {
    pub algorithm: JweAlgorithm,
    pub encryption: JweEncryption,
    /// `kid`, when the sender included one.
    pub key_id: Option<&'a str>,
    /// UUID of the enclosed vCon, when the sender included one.
    pub uuid: Option<Uuid>,
}

/// Size limits applied before any decoding or decryption.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JweLimits {
    /// Maximum size of the serialized document, or of its encoded members
    /// when an already-parsed [`EncryptedVcon`] is decrypted.
    pub max_document_bytes: usize,
}

impl JweLimits {
    pub fn with_max_document_bytes(mut self, max_document_bytes: usize) -> Self {
        self.max_document_bytes = max_document_bytes;
        self
    }
}

impl Default for JweLimits {
    fn default() -> Self {
        Self {
            max_document_bytes: DEFAULT_MAX_JWE_BYTES,
        }
    }
}

/// JWE failure. Messages never contain key material or plaintext.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum JweError {
    #[error("vcon JWE document is malformed: {0}")]
    Malformed(&'static str),
    #[error("vcon JWE feature is not supported: {0}")]
    Unsupported(&'static str),
    #[error("vcon JWE document exceeds the configured size limit")]
    TooLarge,
    #[error("vcon JWE key resolver returned no key")]
    KeyUnavailable,
    #[error("vcon JWE key does not match the document algorithm")]
    KeyMismatch,
    #[error("vcon JWE key material is invalid")]
    InvalidKey,
    #[error("vcon JWE plaintext is not a valid signed vCon")]
    InvalidPlaintext,
    #[error("vcon JWE encryption failed")]
    Encryption,
    #[error("vcon JWE decryption failed")]
    Decryption,
}

enum PublicMaterial {
    Rsa(OaepPublicEncryptingKey),
    Symmetric(Zeroizing<Vec<u8>>),
    EcP256(Vec<u8>),
}

/// Recipient key used by [`encrypt_jwe`].
pub struct JweEncryptionKey {
    algorithm: JweAlgorithm,
    key_id: Option<String>,
    material: PublicMaterial,
}

impl std::fmt::Debug for JweEncryptionKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JweEncryptionKey")
            .field("algorithm", &self.algorithm)
            .field("key_id_present", &self.key_id.is_some())
            .finish()
    }
}

impl JweEncryptionKey {
    /// RSA public key (DER SubjectPublicKeyInfo) for `RSA-OAEP` or
    /// `RSA-OAEP-256`. Keys shorter than 2048 bits are rejected.
    pub fn rsa_oaep(algorithm: JweAlgorithm, public_key_der: &[u8]) -> Result<Self, JweError> {
        if !matches!(algorithm, JweAlgorithm::RsaOaep | JweAlgorithm::RsaOaep256) {
            return Err(JweError::KeyMismatch);
        }
        let key =
            PublicEncryptingKey::from_der(public_key_der).map_err(|_| JweError::InvalidKey)?;
        if key.key_size_bits() < MIN_RSA_BITS {
            return Err(JweError::InvalidKey);
        }
        let key = OaepPublicEncryptingKey::new(key).map_err(|_| JweError::InvalidKey)?;
        Ok(Self::new(algorithm, PublicMaterial::Rsa(key)))
    }

    /// Shared 256-bit key for `A256KW`.
    pub fn a256kw(key: [u8; 32]) -> Self {
        Self::new(
            JweAlgorithm::A256Kw,
            PublicMaterial::Symmetric(Zeroizing::new(key.to_vec())),
        )
    }

    /// Recipient P-256 public key (uncompressed SEC1 point, 65 bytes) for
    /// `ECDH-ES+A256KW`.
    pub fn ecdh_es_a256kw_p256(public_key: &[u8]) -> Result<Self, JweError> {
        let point = p256_point(public_key)?;
        Ok(Self::new(
            JweAlgorithm::EcdhEsA256Kw,
            PublicMaterial::EcP256(point),
        ))
    }

    /// Shared content encryption key for `dir`. Its length must match the
    /// chosen [`JweEncryption::key_len`].
    pub fn direct(content_encryption_key: Vec<u8>) -> Self {
        Self::new(
            JweAlgorithm::Direct,
            PublicMaterial::Symmetric(Zeroizing::new(content_encryption_key)),
        )
    }

    /// Set the `kid` written into the recipient header.
    pub fn with_key_id(mut self, key_id: impl Into<String>) -> Self {
        self.key_id = Some(key_id.into());
        self
    }

    pub fn algorithm(&self) -> JweAlgorithm {
        self.algorithm
    }

    fn new(algorithm: JweAlgorithm, material: PublicMaterial) -> Self {
        Self {
            algorithm,
            key_id: None,
            material,
        }
    }
}

enum PrivateMaterial {
    Rsa(OaepPrivateDecryptingKey),
    Symmetric(Zeroizing<Vec<u8>>),
    EcP256(PrivateKey),
}

/// Recipient key returned by a decryption key resolver.
pub struct JweDecryptionKey {
    algorithm: JweAlgorithm,
    material: PrivateMaterial,
}

impl std::fmt::Debug for JweDecryptionKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JweDecryptionKey")
            .field("algorithm", &self.algorithm)
            .finish()
    }
}

impl JweDecryptionKey {
    /// RSA private key (DER PKCS#8) for `RSA-OAEP` or `RSA-OAEP-256`.
    pub fn rsa_oaep(algorithm: JweAlgorithm, private_key_pkcs8: &[u8]) -> Result<Self, JweError> {
        if !matches!(algorithm, JweAlgorithm::RsaOaep | JweAlgorithm::RsaOaep256) {
            return Err(JweError::KeyMismatch);
        }
        let key = PrivateDecryptingKey::from_pkcs8(private_key_pkcs8)
            .map_err(|_| JweError::InvalidKey)?;
        if key.key_size_bits() < MIN_RSA_BITS {
            return Err(JweError::InvalidKey);
        }
        let key = OaepPrivateDecryptingKey::new(key).map_err(|_| JweError::InvalidKey)?;
        Ok(Self {
            algorithm,
            material: PrivateMaterial::Rsa(key),
        })
    }

    /// Shared 256-bit key for `A256KW`.
    pub fn a256kw(key: [u8; 32]) -> Self {
        Self {
            algorithm: JweAlgorithm::A256Kw,
            material: PrivateMaterial::Symmetric(Zeroizing::new(key.to_vec())),
        }
    }

    /// Recipient P-256 private key as a 32-byte big-endian scalar, for
    /// `ECDH-ES+A256KW`.
    pub fn ecdh_es_a256kw_p256(private_key: &[u8]) -> Result<Self, JweError> {
        let key = PrivateKey::from_private_key(&ECDH_P256, private_key)
            .map_err(|_| JweError::InvalidKey)?;
        Ok(Self {
            algorithm: JweAlgorithm::EcdhEsA256Kw,
            material: PrivateMaterial::EcP256(key),
        })
    }

    /// Recipient P-256 private key in DER (PKCS#8 or SEC1), for
    /// `ECDH-ES+A256KW`.
    pub fn ecdh_es_a256kw_p256_der(private_key_der: &[u8]) -> Result<Self, JweError> {
        let key = PrivateKey::from_private_key_der(&ECDH_P256, private_key_der)
            .map_err(|_| JweError::InvalidKey)?;
        Ok(Self {
            algorithm: JweAlgorithm::EcdhEsA256Kw,
            material: PrivateMaterial::EcP256(key),
        })
    }

    /// Shared content encryption key for `dir`.
    pub fn direct(content_encryption_key: Vec<u8>) -> Self {
        Self {
            algorithm: JweAlgorithm::Direct,
            material: PrivateMaterial::Symmetric(Zeroizing::new(content_encryption_key)),
        }
    }

    pub fn algorithm(&self) -> JweAlgorithm {
        self.algorithm
    }
}

/// Encrypt a signed vCon for one recipient.
///
/// The signed vCon's payload is decoded and validated first, and its
/// UUID is copied into the unprotected `uuid` header. Signatures are not
/// verified here.
pub fn encrypt_jwe(
    signed: &SignedVcon,
    key: &JweEncryptionKey,
    encryption: JweEncryption,
) -> Result<EncryptedVcon, JweError> {
    let uuid = signed_vcon_uuid(signed)?;
    let plaintext =
        Zeroizing::new(serde_json::to_vec(signed).map_err(|_| JweError::InvalidPlaintext)?);

    let mut header = Map::new();
    header.insert("alg".into(), key.algorithm.as_str().into());
    if let Some(key_id) = &key.key_id {
        header.insert("kid".into(), key_id.clone().into());
    }

    let (cek, encrypted_key) = match (&key.material, key.algorithm) {
        (PublicMaterial::Symmetric(shared), JweAlgorithm::Direct) => {
            if shared.len() != encryption.key_len() {
                return Err(JweError::KeyMismatch);
            }
            (Zeroizing::new(shared.to_vec()), None)
        }
        (PublicMaterial::Symmetric(kek), JweAlgorithm::A256Kw) => {
            let cek = random_bytes(encryption.key_len())?;
            let wrapped = aes_kw_wrap(kek, &cek)?;
            (cek, Some(wrapped))
        }
        (PublicMaterial::Rsa(rsa), algorithm) => {
            let cek = random_bytes(encryption.key_len())?;
            let mut out = vec![0u8; rsa.ciphertext_size()];
            let written = rsa
                .encrypt(oaep(algorithm)?, &cek, &mut out, None)
                .map_err(|_| JweError::Encryption)?
                .len();
            out.truncate(written);
            (cek, Some(out))
        }
        (PublicMaterial::EcP256(recipient), JweAlgorithm::EcdhEsA256Kw) => {
            let ephemeral = PrivateKey::generate(&ECDH_P256).map_err(|_| JweError::Encryption)?;
            let ephemeral_public = ephemeral
                .compute_public_key()
                .map_err(|_| JweError::Encryption)?;
            let point = ephemeral_public.as_ref();
            if point.len() != 1 + 2 * P256_COORDINATE_BYTES || point[0] != 0x04 {
                return Err(JweError::Encryption);
            }
            let mut epk = Map::new();
            epk.insert("kty".into(), "EC".into());
            epk.insert("crv".into(), "P-256".into());
            epk.insert(
                "x".into(),
                encode_base64url(&point[1..1 + P256_COORDINATE_BYTES]).into(),
            );
            epk.insert(
                "y".into(),
                encode_base64url(&point[1 + P256_COORDINATE_BYTES..]).into(),
            );
            header.insert("epk".into(), Value::Object(epk));
            let kek = ecdh_es_kek(&ephemeral, recipient, &[], &[])?;
            let cek = random_bytes(encryption.key_len())?;
            let wrapped = aes_kw_wrap(&kek, &cek)?;
            (cek, Some(wrapped))
        }
        _ => return Err(JweError::KeyMismatch),
    };

    let mut unprotected = Map::new();
    unprotected.insert("cty".into(), JWE_CONTENT_TYPE.into());
    unprotected.insert("enc".into(), encryption.as_str().into());
    unprotected.insert("uuid".into(), uuid.to_string().into());

    // No protected header and no `aad`: the JWE AAD is the empty string.
    let (iv, ciphertext, tag) = content_encrypt(encryption, &cek, b"", &plaintext)?;

    Ok(EncryptedVcon {
        protected: None,
        unprotected: Some(unprotected),
        recipients: vec![JweRecipient {
            header: Some(header),
            encrypted_key: encrypted_key.map(encode_base64url),
            extra: BTreeMap::new(),
        }],
        aad: None,
        iv: encode_base64url(iv),
        ciphertext: encode_base64url(ciphertext),
        tag: encode_base64url(tag),
        extra: BTreeMap::new(),
    })
}

/// Parse and decrypt a serialized encrypted vCon, rejecting input larger
/// than `limits` before parsing.
pub fn decrypt_jwe_slice<F>(
    document: &[u8],
    limits: &JweLimits,
    resolver: F,
) -> Result<SignedVcon, JweError>
where
    F: FnMut(&JweRecipientInfo<'_>) -> Option<JweDecryptionKey>,
{
    if document.len() > limits.max_document_bytes {
        return Err(JweError::TooLarge);
    }
    let encrypted: EncryptedVcon = serde_json::from_slice(document)
        .map_err(|_| JweError::Malformed("not a General JWE JSON document"))?;
    decrypt_jwe_with(&encrypted, limits, resolver)
}

/// Decrypt an encrypted vCon using a key chosen by `resolver`.
///
/// The resolver sees the recipient's algorithms, `kid` and the enclosed
/// vCon UUID, and returns `None` to refuse. The returned key's algorithm
/// must match the document's `alg`. The decrypted [`SignedVcon`] is not
/// signature-verified; pass it to [`crate::verify_jws_with`].
pub fn decrypt_jwe_with<F>(
    encrypted: &EncryptedVcon,
    limits: &JweLimits,
    mut resolver: F,
) -> Result<SignedVcon, JweError>
where
    F: FnMut(&JweRecipientInfo<'_>) -> Option<JweDecryptionKey>,
{
    let encoded_len = [
        encrypted.protected.as_deref().map_or(0, str::len),
        encrypted.aad.as_deref().map_or(0, str::len),
        encrypted.iv.len(),
        encrypted.ciphertext.len(),
        encrypted.tag.len(),
    ]
    .into_iter()
    .chain(
        encrypted
            .recipients
            .iter()
            .map(|recipient| recipient.encrypted_key.as_deref().map_or(0, str::len)),
    )
    .fold(0usize, usize::saturating_add);
    if encoded_len > limits.max_document_bytes {
        return Err(JweError::TooLarge);
    }
    if !encrypted.extra.is_empty() {
        return Err(JweError::Malformed("unknown top-level member"));
    }
    let recipient = match encrypted.recipients.as_slice() {
        [] => return Err(JweError::Malformed("no recipients")),
        [one] => one,
        _ => return Err(JweError::Unsupported("multiple recipients")),
    };
    if !recipient.extra.is_empty() {
        return Err(JweError::Malformed("unknown recipient member"));
    }

    // Merge the three header sources; names must be disjoint (RFC 7516 §7.2.1).
    let protected = match &encrypted.protected {
        Some(encoded) => {
            let bytes = decode(encoded, "protected header is not base64url")?;
            match serde_json::from_slice::<Value>(&bytes) {
                Ok(Value::Object(object)) => object,
                _ => return Err(JweError::Malformed("protected header is not a JSON object")),
            }
        }
        None => Map::new(),
    };
    let mut header = protected;
    for source in [encrypted.unprotected.as_ref(), recipient.header.as_ref()]
        .into_iter()
        .flatten()
    {
        for (name, value) in source {
            if header.insert(name.clone(), value.clone()).is_some() {
                return Err(JweError::Malformed("duplicate header parameter"));
            }
        }
    }
    if header.contains_key("crit") {
        return Err(JweError::Unsupported("critical header parameters"));
    }
    if header.contains_key("zip") {
        return Err(JweError::Unsupported("compressed plaintext"));
    }
    match header.get("cty").map(Value::as_str) {
        None | Some(Some("application/vcon" | "application/vcon+json")) => {}
        Some(Some("application/vcon+gzip")) => {
            return Err(JweError::Unsupported("compressed plaintext"))
        }
        _ => return Err(JweError::Unsupported("content type")),
    }
    let algorithm = header
        .get("alg")
        .and_then(Value::as_str)
        .ok_or(JweError::Malformed("missing alg"))?;
    let algorithm = JweAlgorithm::from_name(algorithm).ok_or(JweError::Unsupported("alg"))?;
    let encryption = header
        .get("enc")
        .and_then(Value::as_str)
        .ok_or(JweError::Malformed("missing enc"))?;
    let encryption = JweEncryption::from_name(encryption).ok_or(JweError::Unsupported("enc"))?;
    let key_id = match header.get("kid") {
        None => None,
        Some(Value::String(kid)) => Some(kid.as_str()),
        Some(_) => return Err(JweError::Malformed("kid is not a string")),
    };
    let uuid = match header.get("uuid") {
        None => None,
        Some(Value::String(uuid)) => {
            Some(Uuid::parse_str(uuid).map_err(|_| JweError::Malformed("uuid is not a UUID"))?)
        }
        Some(_) => return Err(JweError::Malformed("uuid is not a string")),
    };

    let iv = decode(&encrypted.iv, "iv is not base64url")?;
    let tag = decode(&encrypted.tag, "tag is not base64url")?;
    if iv.len() != encryption.iv_len() || tag.len() != encryption.tag_len() {
        return Err(JweError::Malformed("iv or tag has the wrong length"));
    }
    let ciphertext = decode(&encrypted.ciphertext, "ciphertext is not base64url")?;
    let encrypted_key = match &recipient.encrypted_key {
        Some(encoded) => {
            let bytes = decode(encoded, "encrypted_key is not base64url")?;
            if bytes.len() > MAX_ENCRYPTED_KEY_BYTES {
                return Err(JweError::Malformed("encrypted_key is too long"));
            }
            bytes
        }
        None => Vec::new(),
    };

    // RFC 7516 §5.2 step 14: AAD = ASCII(protected) [ "." ASCII(aad) ].
    let mut aad = encrypted.protected.clone().unwrap_or_default().into_bytes();
    if let Some(extra) = &encrypted.aad {
        decode(extra, "aad is not base64url")?;
        aad.push(b'.');
        aad.extend_from_slice(extra.as_bytes());
    }

    let info = JweRecipientInfo {
        algorithm,
        encryption,
        key_id,
        uuid,
    };
    let key = resolver(&info).ok_or(JweError::KeyUnavailable)?;
    if key.algorithm != algorithm {
        return Err(JweError::KeyMismatch);
    }

    let cek = match (&key.material, algorithm) {
        (PrivateMaterial::Symmetric(shared), JweAlgorithm::Direct) => {
            if !encrypted_key.is_empty() {
                return Err(JweError::Malformed("dir must not carry encrypted_key"));
            }
            if shared.len() != encryption.key_len() {
                return Err(JweError::KeyMismatch);
            }
            Zeroizing::new(shared.to_vec())
        }
        (PrivateMaterial::Symmetric(kek), JweAlgorithm::A256Kw) => {
            unwrap_or_random(aes_kw_unwrap(kek, &encrypted_key), encryption)?
        }
        (PrivateMaterial::Rsa(rsa), algorithm) => {
            let mut out = Zeroizing::new(vec![0u8; rsa.min_output_size()]);
            let unwrapped = rsa
                .decrypt(oaep(algorithm)?, &encrypted_key, &mut out, None)
                .map(|plain| Zeroizing::new(plain.to_vec()))
                .map_err(|_| JweError::Decryption);
            unwrap_or_random(unwrapped, encryption)?
        }
        (PrivateMaterial::EcP256(private), JweAlgorithm::EcdhEsA256Kw) => {
            let epk = header
                .get("epk")
                .and_then(Value::as_object)
                .ok_or(JweError::Malformed("missing epk"))?;
            let peer = epk_point(epk)?;
            let apu = party_info(&header, "apu")?;
            let apv = party_info(&header, "apv")?;
            let kek = ecdh_es_kek(private, &peer, &apu, &apv)?;
            unwrap_or_random(aes_kw_unwrap(&kek, &encrypted_key), encryption)?
        }
        _ => return Err(JweError::KeyMismatch),
    };

    let plaintext = Zeroizing::new(content_decrypt(
        encryption,
        &cek,
        &aad,
        &iv,
        &ciphertext,
        &tag,
    )?);
    let signed: SignedVcon =
        serde_json::from_slice(&plaintext).map_err(|_| JweError::InvalidPlaintext)?;
    let inner_uuid = signed_vcon_uuid(&signed)?;
    if uuid.is_some_and(|uuid| uuid != inner_uuid) {
        return Err(JweError::Malformed("uuid does not match the enclosed vCon"));
    }
    Ok(signed)
}

fn signed_vcon_uuid(signed: &SignedVcon) -> Result<Uuid, JweError> {
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(&signed.payload)
        .map_err(|_| JweError::InvalidPlaintext)?;
    let vcon: Vcon = serde_json::from_slice(&payload).map_err(|_| JweError::InvalidPlaintext)?;
    vcon.validate().map_err(|_| JweError::InvalidPlaintext)?;
    if signed.signatures.is_empty() {
        return Err(JweError::InvalidPlaintext);
    }
    Ok(vcon.uuid)
}

fn decode(value: &str, what: &'static str) -> Result<Vec<u8>, JweError> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| JweError::Malformed(what))
}

fn random_bytes(len: usize) -> Result<Zeroizing<Vec<u8>>, JweError> {
    let mut bytes = Zeroizing::new(vec![0u8; len]);
    rand::fill(&mut bytes).map_err(|_| JweError::Encryption)?;
    Ok(bytes)
}

/// RFC 7516 §11.5: on a key-unwrap failure, continue with a random CEK so
/// the failure is indistinguishable from a content authentication failure.
fn unwrap_or_random(
    unwrapped: Result<Zeroizing<Vec<u8>>, JweError>,
    encryption: JweEncryption,
) -> Result<Zeroizing<Vec<u8>>, JweError> {
    match unwrapped {
        Ok(cek) if cek.len() == encryption.key_len() => Ok(cek),
        _ => random_bytes(encryption.key_len()).map_err(|_| JweError::Decryption),
    }
}

fn oaep(algorithm: JweAlgorithm) -> Result<&'static OaepAlgorithm, JweError> {
    match algorithm {
        JweAlgorithm::RsaOaep => Ok(&OAEP_SHA1_MGF1SHA1),
        JweAlgorithm::RsaOaep256 => Ok(&OAEP_SHA256_MGF1SHA256),
        _ => Err(JweError::KeyMismatch),
    }
}

fn aes_kw_wrap(kek: &[u8], cek: &[u8]) -> Result<Vec<u8>, JweError> {
    let kek = KeyEncryptionKey::new(&key_wrap::AES_256, kek).map_err(|_| JweError::InvalidKey)?;
    let mut out = vec![0u8; cek.len() + 8];
    let len = kek
        .wrap(cek, &mut out)
        .map_err(|_| JweError::Encryption)?
        .len();
    out.truncate(len);
    Ok(out)
}

fn aes_kw_unwrap(kek: &[u8], wrapped: &[u8]) -> Result<Zeroizing<Vec<u8>>, JweError> {
    if wrapped.len() < 16 || wrapped.len() % 8 != 0 {
        return Err(JweError::Decryption);
    }
    let kek = KeyEncryptionKey::new(&key_wrap::AES_256, kek).map_err(|_| JweError::InvalidKey)?;
    let mut out = Zeroizing::new(vec![0u8; wrapped.len()]);
    let len = kek
        .unwrap(wrapped, &mut out)
        .map_err(|_| JweError::Decryption)?
        .len();
    out.truncate(len);
    Ok(out)
}

fn p256_point(bytes: &[u8]) -> Result<Vec<u8>, JweError> {
    if bytes.len() != 1 + 2 * P256_COORDINATE_BYTES || bytes[0] != 0x04 {
        return Err(JweError::InvalidKey);
    }
    // Parsing validates that the point is on the curve.
    agreement::ParsedPublicKey::try_from(UnparsedPublicKey::new(&ECDH_P256, bytes))
        .map_err(|_| JweError::InvalidKey)?;
    Ok(bytes.to_vec())
}

fn epk_point(epk: &Map<String, Value>) -> Result<Vec<u8>, JweError> {
    if epk.get("kty").and_then(Value::as_str) != Some("EC")
        || epk.get("crv").and_then(Value::as_str) != Some("P-256")
    {
        return Err(JweError::Unsupported("epk curve"));
    }
    let coordinate = |name: &str| {
        epk.get(name)
            .and_then(Value::as_str)
            .ok_or(JweError::Malformed("epk coordinate missing"))
            .and_then(|value| decode(value, "epk coordinate is not base64url"))
            .and_then(|bytes| {
                if bytes.len() == P256_COORDINATE_BYTES {
                    Ok(bytes)
                } else {
                    Err(JweError::Malformed("epk coordinate has the wrong length"))
                }
            })
    };
    let mut point = Vec::with_capacity(1 + 2 * P256_COORDINATE_BYTES);
    point.push(0x04);
    point.extend_from_slice(&coordinate("x")?);
    point.extend_from_slice(&coordinate("y")?);
    p256_point(&point).map_err(|_| JweError::Malformed("epk is not a valid P-256 point"))
}

fn party_info(header: &Map<String, Value>, name: &str) -> Result<Vec<u8>, JweError> {
    match header.get(name) {
        None => Ok(Vec::new()),
        Some(Value::String(value)) => {
            let bytes = decode(value, "apu or apv is not base64url")?;
            if bytes.len() > MAX_PARTY_INFO_BYTES {
                return Err(JweError::Malformed("apu or apv is too long"));
            }
            Ok(bytes)
        }
        Some(_) => Err(JweError::Malformed("apu or apv is not a string")),
    }
}

/// ECDH-ES key agreement plus the Concat KDF of RFC 7518 §4.6.2 for a
/// 256-bit `ECDH-ES+A256KW` key encryption key.
fn ecdh_es_kek(
    private: &PrivateKey,
    peer_point: &[u8],
    apu: &[u8],
    apv: &[u8],
) -> Result<Zeroizing<Vec<u8>>, JweError> {
    let algorithm_id = JweAlgorithm::EcdhEsA256Kw.as_str().as_bytes();
    agreement::agree(
        private,
        UnparsedPublicKey::new(&ECDH_P256, peer_point),
        JweError::Decryption,
        |shared| {
            let mut hash = Sha256::new();
            hash.update(1u32.to_be_bytes());
            hash.update(shared);
            for field in [algorithm_id, apu, apv] {
                hash.update((field.len() as u32).to_be_bytes());
                hash.update(field);
            }
            hash.update(256u32.to_be_bytes());
            Ok(Zeroizing::new(hash.finalize().to_vec()))
        },
    )
}

type Sealed = (Vec<u8>, Vec<u8>, Vec<u8>);

fn content_encrypt(
    encryption: JweEncryption,
    cek: &[u8],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Sealed, JweError> {
    if cek.len() != encryption.key_len() {
        return Err(JweError::KeyMismatch);
    }
    match encryption {
        JweEncryption::A256Gcm => {
            let mut iv = [0u8; 12];
            rand::fill(&mut iv).map_err(|_| JweError::Encryption)?;
            let key = LessSafeKey::new(
                UnboundKey::new(&aead::AES_256_GCM, cek).map_err(|_| JweError::InvalidKey)?,
            );
            let mut in_out = plaintext.to_vec();
            let tag = key
                .seal_in_place_separate_tag(
                    Nonce::assume_unique_for_key(iv),
                    Aad::from(aad),
                    &mut in_out,
                )
                .map_err(|_| JweError::Encryption)?;
            Ok((iv.to_vec(), in_out, tag.as_ref().to_vec()))
        }
        JweEncryption::A256CbcHs512 => {
            let (mac_key, enc_key) = cek.split_at(32);
            let key = PaddedBlockEncryptingKey::cbc_pkcs7(
                UnboundCipherKey::new(&AES_256, enc_key).map_err(|_| JweError::InvalidKey)?,
            )
            .map_err(|_| JweError::Encryption)?;
            let mut in_out = plaintext.to_vec();
            let context = key.encrypt(&mut in_out).map_err(|_| JweError::Encryption)?;
            let iv: &[u8] = (&context).try_into().map_err(|_| JweError::Encryption)?;
            let iv = iv.to_vec();
            let tag = cbc_hs512_tag(mac_key, aad, &iv, &in_out);
            Ok((iv, in_out, tag))
        }
    }
}

fn content_decrypt(
    encryption: JweEncryption,
    cek: &[u8],
    aad: &[u8],
    iv: &[u8],
    ciphertext: &[u8],
    tag: &[u8],
) -> Result<Vec<u8>, JweError> {
    if cek.len() != encryption.key_len() {
        return Err(JweError::Decryption);
    }
    match encryption {
        JweEncryption::A256Gcm => {
            let nonce = Nonce::try_assume_unique_for_key(iv).map_err(|_| JweError::Decryption)?;
            let key = LessSafeKey::new(
                UnboundKey::new(&aead::AES_256_GCM, cek).map_err(|_| JweError::Decryption)?,
            );
            let mut in_out = Vec::with_capacity(ciphertext.len() + tag.len());
            in_out.extend_from_slice(ciphertext);
            in_out.extend_from_slice(tag);
            let len = key
                .open_in_place(nonce, Aad::from(aad), &mut in_out)
                .map_err(|_| JweError::Decryption)?
                .len();
            in_out.truncate(len);
            Ok(in_out)
        }
        JweEncryption::A256CbcHs512 => {
            let (mac_key, enc_key) = cek.split_at(32);
            let expected = cbc_hs512_tag(mac_key, aad, iv, ciphertext);
            constant_time::verify_slices_are_equal(&expected, tag)
                .map_err(|_| JweError::Decryption)?;
            let iv: [u8; 16] = iv.try_into().map_err(|_| JweError::Decryption)?;
            let key = PaddedBlockDecryptingKey::cbc_pkcs7(
                UnboundCipherKey::new(&AES_256, enc_key).map_err(|_| JweError::Decryption)?,
            )
            .map_err(|_| JweError::Decryption)?;
            let mut in_out = ciphertext.to_vec();
            let len = key
                .decrypt(&mut in_out, DecryptionContext::Iv128(FixedLength::from(iv)))
                .map_err(|_| JweError::Decryption)?
                .len();
            in_out.truncate(len);
            Ok(in_out)
        }
    }
}

/// RFC 7518 §5.2.2.1: first 32 bytes of HMAC-SHA-512(MAC_KEY, A || IV || E || AL).
fn cbc_hs512_tag(mac_key: &[u8], aad: &[u8], iv: &[u8], ciphertext: &[u8]) -> Vec<u8> {
    let key = hmac::Key::new(hmac::HMAC_SHA512, mac_key);
    let mut context = hmac::Context::with_key(&key);
    context.update(aad);
    context.update(iv);
    context.update(ciphertext);
    context.update(&((aad.len() as u64) * 8).to_be_bytes());
    context.sign().as_ref()[..32].to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 7518 Appendix B.3 (AES_256_CBC_HMAC_SHA_512) test vector.
    #[test]
    fn a256cbc_hs512_matches_rfc_7518_appendix_b3() {
        let hex = |s: &str| {
            let s: String = s.split_whitespace().collect();
            (0..s.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
                .collect::<Vec<u8>>()
        };
        let key = hex("00 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e 0f
             10 11 12 13 14 15 16 17 18 19 1a 1b 1c 1d 1e 1f
             20 21 22 23 24 25 26 27 28 29 2a 2b 2c 2d 2e 2f
             30 31 32 33 34 35 36 37 38 39 3a 3b 3c 3d 3e 3f");
        let plaintext = hex("41 20 63 69 70 68 65 72 20 73 79 73 74 65 6d 20
             6d 75 73 74 20 6e 6f 74 20 62 65 20 72 65 71 75
             69 72 65 64 20 74 6f 20 62 65 20 73 65 63 72 65
             74 2c 20 61 6e 64 20 69 74 20 6d 75 73 74 20 62
             65 20 61 62 6c 65 20 74 6f 20 66 61 6c 6c 20 69
             6e 74 6f 20 74 68 65 20 68 61 6e 64 73 20 6f 66
             20 74 68 65 20 65 6e 65 6d 79 20 77 69 74 68 6f
             75 74 20 69 6e 63 6f 6e 76 65 6e 69 65 6e 63 65");
        let iv = hex("1a f3 8c 2d c2 b9 6f fd d8 66 94 09 23 41 bc 04");
        let aad = hex("54 68 65 20 73 65 63 6f 6e 64 20 70 72 69 6e 63
             69 70 6c 65 20 6f 66 20 41 75 67 75 73 74 65 20
             4b 65 72 63 6b 68 6f 66 66 73");
        let ciphertext = hex("4a ff aa ad b7 8c 31 c5 da 4b 1b 59 0d 10 ff bd
             3d d8 d5 d3 02 42 35 26 91 2d a0 37 ec bc c7 bd
             82 2c 30 1d d6 7c 37 3b cc b5 84 ad 3e 92 79 c2
             e6 d1 2a 13 74 b7 7f 07 75 53 df 82 94 10 44 6b
             36 eb d9 70 66 29 6a e6 42 7e a7 5c 2e 08 46 a1
             1a 09 cc f5 37 0d c8 0b fe cb ad 28 c7 3f 09 b3
             a3 b7 5e 66 2a 25 94 41 0a e4 96 b2 e2 e6 60 9e
             31 e6 e0 2c c8 37 f0 53 d2 1f 37 ff 4f 51 95 0b
             be 26 38 d0 9d d7 a4 93 09 30 80 6d 07 03 b1 f6");
        let tag = hex("4d d3 b4 c0 88 a7 f4 5c 21 68 39 64 5b 20 12 bf
             2e 62 69 a8 c5 6a 81 6d bc 1b 26 77 61 95 5b c5");

        assert_eq!(cbc_hs512_tag(&key[..32], &aad, &iv, &ciphertext), tag);
        let decrypted = content_decrypt(
            JweEncryption::A256CbcHs512,
            &key,
            &aad,
            &iv,
            &ciphertext,
            &tag,
        )
        .unwrap();
        assert_eq!(decrypted, plaintext);
    }

    /// RFC 3394 §4.6: wrap 256 bits of key data with a 256-bit KEK.
    #[test]
    fn a256kw_matches_rfc_3394() {
        let kek: Vec<u8> = (0u8..32).collect();
        let data: Vec<u8> = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD,
            0xEE, 0xFF, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B,
            0x0C, 0x0D, 0x0E, 0x0F,
        ]
        .to_vec();
        let wrapped = aes_kw_wrap(&kek, &data).unwrap();
        assert_eq!(
            wrapped,
            [
                0x28, 0xC9, 0xF4, 0x04, 0xC4, 0xB8, 0x10, 0xF4, 0xCB, 0xCC, 0xB3, 0x5C, 0xFB, 0x87,
                0xF8, 0x26, 0x3F, 0x57, 0x86, 0xE2, 0xD8, 0x0E, 0xD3, 0x26, 0xCB, 0xC7, 0xF0, 0xE7,
                0x1A, 0x99, 0xF4, 0x3B, 0xFB, 0x98, 0x8B, 0x9B, 0x7A, 0x02, 0xDD, 0x21,
            ]
        );
        assert_eq!(aes_kw_unwrap(&kek, &wrapped).unwrap().as_slice(), data);
    }
}
