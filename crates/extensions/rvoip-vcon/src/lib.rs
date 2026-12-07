//! vCon core document model, builder, signing, and persistence.
//!
//! The model is pinned to `draft-ietf-vcon-vcon-core` working-group
//! commit `2342aba64bdb71d9e80ab6e274a3921e2b1c769e`.
//! Unsigned vCons are represented by [`Vcon`]. Signed vCons use JWS
//! General JSON Serialization through [`SignedVcon`]; signing is always
//! explicit. With the opt-in `jwe` feature, a signed vCon can be encrypted
//! with JWE General JSON Serialization through [`encrypt_jwe`].

pub mod builder;
mod hash;
#[cfg(feature = "jwe")]
mod jwe;
mod jws;
pub mod store;
pub mod types;

pub use builder::VconBuilder;
pub use hash::{content_hash, encode_base64url};
#[cfg(feature = "jwe")]
pub use jwe::{
    decrypt_jwe_slice, decrypt_jwe_with, encrypt_jwe, EncryptedVcon, JweAlgorithm,
    JweDecryptionKey, JweEncryption, JweEncryptionKey, JweError, JweLimits, JweRecipient,
    JweRecipientInfo, DEFAULT_MAX_JWE_BYTES, JWE_CONTENT_TYPE,
};
pub use jws::{
    append_signature, sign_jws, verify_jws, verify_jws_with, CertificateReference, JwsHeader,
    JwsProtectedHeader, JwsSignature, SignedVcon, TrustedKey,
};
pub use store::{MemoryVconStore, VconStore, VconStoreError};
pub use types::{
    Amended, Analysis, Attachment, CivicAddress, ContentEncoding, ContentHashes, Dialog,
    DialogKind, Disposition, ExtraFields, IndexReferences, Party, PartyChannel, PartyHistory,
    PartyHistoryEvent, PartyIndices, Redacted, SessionId, SessionIdChannel, SessionIds, Vcon,
    VconError,
};
