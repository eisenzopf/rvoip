//! DTLS cryptography ciphers
//!
//! This module implements the cryptographic ciphers used in DTLS.

use std::fmt;

use crate::dtls::Result;
use bytes::{BufMut, Bytes, BytesMut};

// Add crypto imports
use aes::cipher::{BlockCipherDecrypt, BlockCipherEncrypt, Key, KeyInit};
use aes::{Aes128, Aes256};
use aes_gcm::{
    aead::{Aead, Nonce, Payload},
    Aes128Gcm, Aes256Gcm,
};
use hmac::{Hmac, Mac};
use sha1::Sha1;
use sha2::{Sha256, Sha384};

// Type aliases for HMAC implementations
type HmacSha1 = Hmac<Sha1>;
type HmacSha256 = Hmac<Sha256>;
type HmacSha384 = Hmac<Sha384>;

/// AES block size, which is also the CBC IV size.
const AES_BLOCK_SIZE: usize = 16;

fn key_length_error() -> crate::error::Error {
    crate::error::Error::CryptoError("key length does not match the cipher".to_string())
}

fn iv_length_error() -> crate::error::Error {
    crate::error::Error::CryptoError("IV length does not match the cipher".to_string())
}

/// DTLS cipher suite identifiers
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(non_camel_case_types)]
pub enum CipherSuiteId {
    /// TLS_RSA_WITH_AES_128_CBC_SHA (0x002F)
    TLS_RSA_WITH_AES_128_CBC_SHA = 0x002F,

    /// TLS_RSA_WITH_AES_256_CBC_SHA (0x0035)
    TLS_RSA_WITH_AES_256_CBC_SHA = 0x0035,

    /// TLS_ECDHE_ECDSA_WITH_AES_128_CBC_SHA (0xC009)
    TLS_ECDHE_ECDSA_WITH_AES_128_CBC_SHA = 0xC009,

    /// TLS_ECDHE_ECDSA_WITH_AES_256_CBC_SHA (0xC00A)
    TLS_ECDHE_ECDSA_WITH_AES_256_CBC_SHA = 0xC00A,

    /// TLS_ECDHE_RSA_WITH_AES_128_CBC_SHA (0xC013)
    TLS_ECDHE_RSA_WITH_AES_128_CBC_SHA = 0xC013,

    /// TLS_ECDHE_RSA_WITH_AES_256_CBC_SHA (0xC014)
    TLS_ECDHE_RSA_WITH_AES_256_CBC_SHA = 0xC014,

    /// TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256 (0xC02B)
    TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256 = 0xC02B,

    /// TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384 (0xC02C)
    TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384 = 0xC02C,

    /// TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256 (0xC02F)
    TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256 = 0xC02F,

    /// TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384 (0xC030)
    TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384 = 0xC030,
}

impl CipherSuiteId {
    /// Check if this cipher suite uses GCM
    pub fn is_gcm(&self) -> bool {
        matches!(
            self,
            CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256
                | CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384
                | CipherSuiteId::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256
                | CipherSuiteId::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384
        )
    }

    /// Check if this cipher suite uses ECDSA
    pub fn is_ecdsa(&self) -> bool {
        matches!(
            self,
            CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_128_CBC_SHA
                | CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_256_CBC_SHA
                | CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256
                | CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384
        )
    }

    /// Check if this cipher suite uses RSA
    pub fn is_rsa(&self) -> bool {
        matches!(
            self,
            CipherSuiteId::TLS_RSA_WITH_AES_128_CBC_SHA
                | CipherSuiteId::TLS_RSA_WITH_AES_256_CBC_SHA
                | CipherSuiteId::TLS_ECDHE_RSA_WITH_AES_128_CBC_SHA
                | CipherSuiteId::TLS_ECDHE_RSA_WITH_AES_256_CBC_SHA
                | CipherSuiteId::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256
                | CipherSuiteId::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384
        )
    }

    /// Get the key exchange algorithm
    pub fn key_exchange(&self) -> KeyExchangeAlgorithm {
        match self {
            CipherSuiteId::TLS_RSA_WITH_AES_128_CBC_SHA
            | CipherSuiteId::TLS_RSA_WITH_AES_256_CBC_SHA => KeyExchangeAlgorithm::Rsa,

            CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_128_CBC_SHA
            | CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_256_CBC_SHA
            | CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256
            | CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384
            | CipherSuiteId::TLS_ECDHE_RSA_WITH_AES_128_CBC_SHA
            | CipherSuiteId::TLS_ECDHE_RSA_WITH_AES_256_CBC_SHA
            | CipherSuiteId::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256
            | CipherSuiteId::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384 => KeyExchangeAlgorithm::EcDhe,
        }
    }

    /// Get the cipher type
    pub fn cipher(&self) -> CipherType {
        match self {
            CipherSuiteId::TLS_RSA_WITH_AES_128_CBC_SHA
            | CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_128_CBC_SHA
            | CipherSuiteId::TLS_ECDHE_RSA_WITH_AES_128_CBC_SHA => CipherType::Aes128Cbc,

            CipherSuiteId::TLS_RSA_WITH_AES_256_CBC_SHA
            | CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_256_CBC_SHA
            | CipherSuiteId::TLS_ECDHE_RSA_WITH_AES_256_CBC_SHA => CipherType::Aes256Cbc,

            CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256
            | CipherSuiteId::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256 => CipherType::Aes128Gcm,

            CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384
            | CipherSuiteId::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384 => CipherType::Aes256Gcm,
        }
    }

    /// Get the MAC algorithm
    pub fn mac(&self) -> MacAlgorithm {
        match self {
            CipherSuiteId::TLS_RSA_WITH_AES_128_CBC_SHA
            | CipherSuiteId::TLS_RSA_WITH_AES_256_CBC_SHA
            | CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_128_CBC_SHA
            | CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_256_CBC_SHA
            | CipherSuiteId::TLS_ECDHE_RSA_WITH_AES_128_CBC_SHA
            | CipherSuiteId::TLS_ECDHE_RSA_WITH_AES_256_CBC_SHA => MacAlgorithm::HmacSha1,

            CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256
            | CipherSuiteId::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256 => MacAlgorithm::HmacSha256,

            CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384
            | CipherSuiteId::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384 => MacAlgorithm::HmacSha384,
        }
    }

    /// Get the hash function
    pub fn hash(&self) -> HashAlgorithm {
        match self {
            CipherSuiteId::TLS_RSA_WITH_AES_128_CBC_SHA
            | CipherSuiteId::TLS_RSA_WITH_AES_256_CBC_SHA
            | CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_128_CBC_SHA
            | CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_256_CBC_SHA
            | CipherSuiteId::TLS_ECDHE_RSA_WITH_AES_128_CBC_SHA
            | CipherSuiteId::TLS_ECDHE_RSA_WITH_AES_256_CBC_SHA => HashAlgorithm::Sha1,

            CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256
            | CipherSuiteId::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256 => HashAlgorithm::Sha256,

            CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384
            | CipherSuiteId::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384 => HashAlgorithm::Sha384,
        }
    }
}

impl From<u16> for CipherSuiteId {
    fn from(value: u16) -> Self {
        match value {
            0x002F => CipherSuiteId::TLS_RSA_WITH_AES_128_CBC_SHA,
            0x0035 => CipherSuiteId::TLS_RSA_WITH_AES_256_CBC_SHA,
            0xC009 => CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_128_CBC_SHA,
            0xC00A => CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_256_CBC_SHA,
            0xC013 => CipherSuiteId::TLS_ECDHE_RSA_WITH_AES_128_CBC_SHA,
            0xC014 => CipherSuiteId::TLS_ECDHE_RSA_WITH_AES_256_CBC_SHA,
            0xC02B => CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
            0xC02C => CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
            0xC02F => CipherSuiteId::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
            0xC030 => CipherSuiteId::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
            _ => panic!("Unsupported cipher suite: {}", value),
        }
    }
}

impl From<CipherSuiteId> for u16 {
    fn from(id: CipherSuiteId) -> Self {
        id as u16
    }
}

/// Key exchange algorithm
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyExchangeAlgorithm {
    /// RSA key exchange
    Rsa,

    /// Ephemeral ECDH key exchange
    EcDhe,
}

/// Cipher type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CipherType {
    /// AES-128 in CBC mode
    Aes128Cbc,

    /// AES-256 in CBC mode
    Aes256Cbc,

    /// AES-128 in GCM mode
    Aes128Gcm,

    /// AES-256 in GCM mode
    Aes256Gcm,
}

impl CipherType {
    /// Get the key size in bytes
    pub fn key_size(&self) -> usize {
        match self {
            CipherType::Aes128Cbc | CipherType::Aes128Gcm => 16,
            CipherType::Aes256Cbc | CipherType::Aes256Gcm => 32,
        }
    }

    /// Get the IV size in bytes
    pub fn iv_size(&self) -> usize {
        match self {
            CipherType::Aes128Cbc | CipherType::Aes256Cbc => 16,
            CipherType::Aes128Gcm | CipherType::Aes256Gcm => 12,
        }
    }

    /// Check if this cipher uses GCM mode
    pub fn is_gcm(&self) -> bool {
        matches!(self, CipherType::Aes128Gcm | CipherType::Aes256Gcm)
    }
}

impl fmt::Display for CipherType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CipherType::Aes128Cbc => write!(f, "AES-128-CBC"),
            CipherType::Aes256Cbc => write!(f, "AES-256-CBC"),
            CipherType::Aes128Gcm => write!(f, "AES-128-GCM"),
            CipherType::Aes256Gcm => write!(f, "AES-256-GCM"),
        }
    }
}

/// MAC algorithm
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacAlgorithm {
    /// HMAC-SHA1
    HmacSha1,

    /// HMAC-SHA256
    HmacSha256,

    /// HMAC-SHA384
    HmacSha384,
}

impl MacAlgorithm {
    /// Get the hash size in bytes
    pub fn hash_size(&self) -> usize {
        match self {
            MacAlgorithm::HmacSha1 => 20,
            MacAlgorithm::HmacSha256 => 32,
            MacAlgorithm::HmacSha384 => 48,
        }
    }
}

impl fmt::Display for MacAlgorithm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MacAlgorithm::HmacSha1 => write!(f, "HMAC-SHA1"),
            MacAlgorithm::HmacSha256 => write!(f, "HMAC-SHA256"),
            MacAlgorithm::HmacSha384 => write!(f, "HMAC-SHA384"),
        }
    }
}

/// Hash algorithm
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashAlgorithm {
    /// SHA-1
    Sha1,

    /// SHA-256
    Sha256,

    /// SHA-384
    Sha384,
}

impl HashAlgorithm {
    /// Get the hash size in bytes
    pub fn hash_size(&self) -> usize {
        match self {
            HashAlgorithm::Sha1 => 20,
            HashAlgorithm::Sha256 => 32,
            HashAlgorithm::Sha384 => 48,
        }
    }
}

impl fmt::Display for HashAlgorithm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HashAlgorithm::Sha1 => write!(f, "SHA-1"),
            HashAlgorithm::Sha256 => write!(f, "SHA-256"),
            HashAlgorithm::Sha384 => write!(f, "SHA-384"),
        }
    }
}

/// Encryptor for protecting DTLS packets
pub trait Encryptor {
    /// Encrypt plaintext data
    fn encrypt(&self, plaintext: &[u8], additional_data: &[u8]) -> Result<Bytes>;
}

/// Decryptor for unprotecting DTLS packets
pub trait Decryptor {
    /// Decrypt ciphertext data
    fn decrypt(&self, ciphertext: &[u8], additional_data: &[u8]) -> Result<Bytes>;
}

/// AEAD implementation for GCM ciphers
pub struct AeadImpl {
    /// Cipher key
    key: Bytes,

    /// Initialization vector
    iv: Bytes,

    /// Cipher type
    cipher_type: CipherType,
}

impl AeadImpl {
    /// Create a new AEAD implementation
    pub fn new(key: Bytes, iv: Bytes, cipher_type: CipherType) -> Self {
        Self {
            key,
            iv,
            cipher_type,
        }
    }
}

impl Encryptor for AeadImpl {
    fn encrypt(&self, plaintext: &[u8], additional_data: &[u8]) -> Result<Bytes> {
        // Create a nonce from the IV
        let nonce = <&Nonce<Aes128Gcm>>::try_from(&self.iv[..]).map_err(|_| iv_length_error())?;

        // Encrypt the data based on cipher type
        match self.cipher_type {
            CipherType::Aes128Gcm => {
                let cipher = Aes128Gcm::new_from_slice(&self.key).map_err(|e| {
                    crate::error::Error::CryptoError(format!(
                        "Failed to initialize AES-128-GCM: {}",
                        e
                    ))
                })?;

                // Create the payload
                let payload = Payload {
                    msg: plaintext,
                    aad: additional_data,
                };

                // Encrypt
                let ciphertext = cipher.encrypt(nonce, payload).map_err(|e| {
                    crate::error::Error::CryptoError(format!("AEAD encryption failed: {}", e))
                })?;

                Ok(Bytes::from(ciphertext))
            }
            CipherType::Aes256Gcm => {
                let cipher = Aes256Gcm::new_from_slice(&self.key).map_err(|e| {
                    crate::error::Error::CryptoError(format!(
                        "Failed to initialize AES-256-GCM: {}",
                        e
                    ))
                })?;

                // Create the payload
                let payload = Payload {
                    msg: plaintext,
                    aad: additional_data,
                };

                // Encrypt
                let ciphertext = cipher
                    .encrypt(
                        <&Nonce<Aes256Gcm>>::try_from(&self.iv[..])
                            .map_err(|_| iv_length_error())?,
                        payload,
                    )
                    .map_err(|e| {
                        crate::error::Error::CryptoError(format!("AEAD encryption failed: {}", e))
                    })?;

                Ok(Bytes::from(ciphertext))
            }
            _ => Err(crate::error::Error::UnsupportedFeature(format!(
                "Cipher type {} is not supported for AEAD",
                self.cipher_type
            ))),
        }
    }
}

impl Decryptor for AeadImpl {
    fn decrypt(&self, ciphertext: &[u8], additional_data: &[u8]) -> Result<Bytes> {
        // Decrypt the data based on cipher type
        match self.cipher_type {
            CipherType::Aes128Gcm => {
                let cipher = Aes128Gcm::new_from_slice(&self.key).map_err(|e| {
                    crate::error::Error::CryptoError(format!(
                        "Failed to initialize AES-128-GCM: {}",
                        e
                    ))
                })?;

                // Create the payload
                let payload = Payload {
                    msg: ciphertext,
                    aad: additional_data,
                };

                // Decrypt
                let plaintext = cipher
                    .decrypt(
                        <&Nonce<Aes128Gcm>>::try_from(&self.iv[..])
                            .map_err(|_| iv_length_error())?,
                        payload,
                    )
                    .map_err(|e| {
                        crate::error::Error::CryptoError(format!("AEAD decryption failed: {}", e))
                    })?;

                Ok(Bytes::from(plaintext))
            }
            CipherType::Aes256Gcm => {
                let cipher = Aes256Gcm::new_from_slice(&self.key).map_err(|e| {
                    crate::error::Error::CryptoError(format!(
                        "Failed to initialize AES-256-GCM: {}",
                        e
                    ))
                })?;

                // Create the payload
                let payload = Payload {
                    msg: ciphertext,
                    aad: additional_data,
                };

                // Decrypt
                let plaintext = cipher
                    .decrypt(
                        <&Nonce<Aes256Gcm>>::try_from(&self.iv[..])
                            .map_err(|_| iv_length_error())?,
                        payload,
                    )
                    .map_err(|e| {
                        crate::error::Error::CryptoError(format!("AEAD decryption failed: {}", e))
                    })?;

                Ok(Bytes::from(plaintext))
            }
            _ => Err(crate::error::Error::UnsupportedFeature(format!(
                "Cipher type {} is not supported for AEAD",
                self.cipher_type
            ))),
        }
    }
}

/// BlockCipher implementation for CBC ciphers
pub struct BlockCipherImpl {
    /// Cipher key
    key: Bytes,

    /// Initialization vector
    iv: Bytes,

    /// Cipher type
    cipher_type: CipherType,

    /// MAC key
    mac_key: Bytes,

    /// MAC algorithm
    mac_algorithm: MacAlgorithm,
}

impl BlockCipherImpl {
    /// Create a new block cipher implementation
    pub fn new(
        key: Bytes,
        iv: Bytes,
        cipher_type: CipherType,
        mac_key: Bytes,
        mac_algorithm: MacAlgorithm,
    ) -> Self {
        Self {
            key,
            iv,
            cipher_type,
            mac_key,
            mac_algorithm,
        }
    }

    /// Compute the MAC for the given data
    fn compute_mac(&self, data: &[u8]) -> Result<Bytes> {
        match self.mac_algorithm {
            MacAlgorithm::HmacSha1 => {
                let mut mac =
                    <HmacSha1 as hmac::KeyInit>::new_from_slice(&self.mac_key).map_err(|e| {
                        crate::error::Error::CryptoError(format!(
                            "Failed to initialize HMAC-SHA1: {}",
                            e
                        ))
                    })?;
                mac.update(data);
                let result = mac.finalize().into_bytes();
                Ok(Bytes::copy_from_slice(&result))
            }
            MacAlgorithm::HmacSha256 => {
                let mut mac = <HmacSha256 as hmac::KeyInit>::new_from_slice(&self.mac_key)
                    .map_err(|e| {
                        crate::error::Error::CryptoError(format!(
                            "Failed to initialize HMAC-SHA256: {}",
                            e
                        ))
                    })?;
                mac.update(data);
                let result = mac.finalize().into_bytes();
                Ok(Bytes::copy_from_slice(&result))
            }
            MacAlgorithm::HmacSha384 => {
                let mut mac = <HmacSha384 as hmac::KeyInit>::new_from_slice(&self.mac_key)
                    .map_err(|e| {
                        crate::error::Error::CryptoError(format!(
                            "Failed to initialize HMAC-SHA384: {}",
                            e
                        ))
                    })?;
                mac.update(data);
                let result = mac.finalize().into_bytes();
                Ok(Bytes::copy_from_slice(&result))
            }
        }
    }

    /// Verify the MAC for the given data
    fn verify_mac(&self, data: &[u8], expected_mac: &[u8]) -> Result<bool> {
        let computed_mac = self.compute_mac(data)?;

        // Constant-time comparison to prevent timing attacks
        if computed_mac.len() != expected_mac.len() {
            return Ok(false);
        }

        let mut result = 0;
        for (a, b) in computed_mac.iter().zip(expected_mac.iter()) {
            result |= a ^ b;
        }

        Ok(result == 0)
    }
}

impl Encryptor for BlockCipherImpl {
    fn encrypt(&self, plaintext: &[u8], additional_data: &[u8]) -> Result<Bytes> {
        if self.iv.len() != AES_BLOCK_SIZE {
            return Err(iv_length_error());
        }

        // First compute the MAC over the additional data and plaintext
        let mut mac_input = BytesMut::with_capacity(additional_data.len() + plaintext.len());
        mac_input.extend_from_slice(additional_data);
        mac_input.extend_from_slice(plaintext);

        let mac = self.compute_mac(&mac_input)?;

        // Pad the plaintext to a multiple of the block size (16 bytes for AES)
        let block_size = 16;
        let padding_len = block_size - ((plaintext.len() + mac.len()) % block_size);
        let padding_value = (padding_len - 1) as u8;

        let mut padded_data = BytesMut::with_capacity(plaintext.len() + mac.len() + padding_len);
        padded_data.extend_from_slice(plaintext);
        padded_data.extend_from_slice(&mac);
        for _ in 0..padding_len {
            padded_data.put_u8(padding_value);
        }

        // Encrypt the data
        let encrypted = match self.cipher_type {
            CipherType::Aes128Cbc => {
                let key =
                    <&Key<Aes128>>::try_from(&self.key[..]).map_err(|_| key_length_error())?;
                let cipher = Aes128::new(key);

                // Implement CBC mode encryption
                let mut ciphertext = BytesMut::with_capacity(padded_data.len());
                let mut iv = self.iv.clone();

                for chunk in padded_data.chunks(16) {
                    let mut block = [0u8; 16];
                    block.copy_from_slice(chunk);

                    // XOR with IV
                    for i in 0..16 {
                        block[i] ^= iv[i];
                    }

                    // Encrypt the block
                    cipher.encrypt_block((&mut block).into());

                    // Add to ciphertext
                    ciphertext.extend_from_slice(&block);

                    // Update IV for next block
                    iv = Bytes::copy_from_slice(&block);
                }

                ciphertext.freeze()
            }
            CipherType::Aes256Cbc => {
                let key =
                    <&Key<Aes256>>::try_from(&self.key[..]).map_err(|_| key_length_error())?;
                let cipher = Aes256::new(key);

                // Implement CBC mode encryption (same as above)
                let mut ciphertext = BytesMut::with_capacity(padded_data.len());
                let mut iv = self.iv.clone();

                for chunk in padded_data.chunks(16) {
                    let mut block = [0u8; 16];
                    block.copy_from_slice(chunk);

                    // XOR with IV
                    for i in 0..16 {
                        block[i] ^= iv[i];
                    }

                    // Encrypt the block
                    cipher.encrypt_block((&mut block).into());

                    // Add to ciphertext
                    ciphertext.extend_from_slice(&block);

                    // Update IV for next block
                    iv = Bytes::copy_from_slice(&block);
                }

                ciphertext.freeze()
            }
            _ => {
                return Err(crate::error::Error::UnsupportedFeature(format!(
                    "Cipher type {} is not supported for block cipher",
                    self.cipher_type
                )))
            }
        };

        Ok(encrypted)
    }
}

impl Decryptor for BlockCipherImpl {
    fn decrypt(&self, ciphertext: &[u8], additional_data: &[u8]) -> Result<Bytes> {
        if self.iv.len() != AES_BLOCK_SIZE {
            return Err(iv_length_error());
        }

        // Make sure ciphertext is a non-empty multiple of the block size
        if ciphertext.is_empty() || ciphertext.len() % AES_BLOCK_SIZE != 0 {
            return Err(crate::error::Error::InvalidPacket(
                "Ciphertext length is not a non-zero multiple of block size".to_string(),
            ));
        }

        // Decrypt the data
        let decrypted = match self.cipher_type {
            CipherType::Aes128Cbc => {
                let key =
                    <&Key<Aes128>>::try_from(&self.key[..]).map_err(|_| key_length_error())?;
                let cipher = Aes128::new(key);

                // Implement CBC mode decryption
                let mut plaintext = BytesMut::with_capacity(ciphertext.len());
                let mut iv = self.iv.clone();

                for chunk in ciphertext.chunks(16) {
                    let mut block = [0u8; 16];
                    block.copy_from_slice(chunk);

                    // Save current ciphertext block for next IV
                    let current_block = Bytes::copy_from_slice(&block);

                    // Decrypt the block
                    cipher.decrypt_block((&mut block).into());

                    // XOR with IV
                    for i in 0..16 {
                        block[i] ^= iv[i];
                    }

                    // Add to plaintext
                    plaintext.extend_from_slice(&block);

                    // Update IV for next block
                    iv = current_block;
                }

                plaintext.freeze()
            }
            CipherType::Aes256Cbc => {
                let key =
                    <&Key<Aes256>>::try_from(&self.key[..]).map_err(|_| key_length_error())?;
                let cipher = Aes256::new(key);

                // Implement CBC mode decryption (same as above)
                let mut plaintext = BytesMut::with_capacity(ciphertext.len());
                let mut iv = self.iv.clone();

                for chunk in ciphertext.chunks(16) {
                    let mut block = [0u8; 16];
                    block.copy_from_slice(chunk);

                    // Save current ciphertext block for next IV
                    let current_block = Bytes::copy_from_slice(&block);

                    // Decrypt the block
                    cipher.decrypt_block((&mut block).into());

                    // XOR with IV
                    for i in 0..16 {
                        block[i] ^= iv[i];
                    }

                    // Add to plaintext
                    plaintext.extend_from_slice(&block);

                    // Update IV for next block
                    iv = current_block;
                }

                plaintext.freeze()
            }
            _ => {
                return Err(crate::error::Error::UnsupportedFeature(format!(
                    "Cipher type {} is not supported for block cipher",
                    self.cipher_type
                )))
            }
        };

        // Remove padding
        let Some(&padding_value) = decrypted.last() else {
            return Err(crate::error::Error::InvalidPacket(
                "Empty ciphertext".to_string(),
            ));
        };
        let padding_len = padding_value as usize + 1;

        if padding_len > decrypted.len() {
            return Err(crate::error::Error::InvalidPacket(
                "Invalid padding length".to_string(),
            ));
        }

        // Verify padding
        for i in 1..=padding_len {
            if decrypted[decrypted.len() - i] != padding_value {
                return Err(crate::error::Error::InvalidPacket(
                    "Invalid padding".to_string(),
                ));
            }
        }

        // Extract plaintext and MAC
        let mac_size = self.mac_algorithm.hash_size();
        let plaintext_len = decrypted
            .len()
            .checked_sub(padding_len + mac_size)
            .ok_or_else(|| {
                crate::error::Error::InvalidPacket("Record too short for its MAC".to_string())
            })?;

        let plaintext = &decrypted[..plaintext_len];
        let received_mac = &decrypted[plaintext_len..plaintext_len + mac_size];

        // Verify MAC
        let mut mac_input = BytesMut::with_capacity(additional_data.len() + plaintext.len());
        mac_input.extend_from_slice(additional_data);
        mac_input.extend_from_slice(plaintext);

        if !self.verify_mac(&mac_input, received_mac)? {
            return Err(crate::error::Error::InvalidPacket(
                "MAC verification failed".to_string(),
            ));
        }

        Ok(Bytes::copy_from_slice(plaintext))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cipher_suite_properties() {
        let suite = CipherSuiteId::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256;
        assert!(suite.is_gcm());
        assert!(suite.is_ecdsa());
        assert!(!suite.is_rsa());
        assert_eq!(suite.key_exchange(), KeyExchangeAlgorithm::EcDhe);
        assert_eq!(suite.cipher(), CipherType::Aes128Gcm);
        assert_eq!(suite.mac(), MacAlgorithm::HmacSha256);
        assert_eq!(suite.hash(), HashAlgorithm::Sha256);

        let suite = CipherSuiteId::TLS_RSA_WITH_AES_256_CBC_SHA;
        assert!(!suite.is_gcm());
        assert!(!suite.is_ecdsa());
        assert!(suite.is_rsa());
        assert_eq!(suite.key_exchange(), KeyExchangeAlgorithm::Rsa);
        assert_eq!(suite.cipher(), CipherType::Aes256Cbc);
        assert_eq!(suite.mac(), MacAlgorithm::HmacSha1);
        assert_eq!(suite.hash(), HashAlgorithm::Sha1);
    }

    #[test]
    fn test_cipher_type_properties() {
        let cipher = CipherType::Aes128Gcm;
        assert_eq!(cipher.key_size(), 16);
        assert_eq!(cipher.iv_size(), 12);
        assert!(cipher.is_gcm());

        let cipher = CipherType::Aes256Cbc;
        assert_eq!(cipher.key_size(), 32);
        assert_eq!(cipher.iv_size(), 16);
        assert!(!cipher.is_gcm());
    }

    fn cbc_sha1(iv_len: usize) -> BlockCipherImpl {
        BlockCipherImpl::new(
            Bytes::from_static(&[0x11; 16]),
            Bytes::from(vec![0x22; iv_len]),
            CipherType::Aes128Cbc,
            Bytes::from_static(&[0x33; 20]),
            MacAlgorithm::HmacSha1,
        )
    }

    #[test]
    fn cbc_decrypt_rejects_empty_ciphertext() {
        assert!(cbc_sha1(16).decrypt(&[], &[]).is_err());
    }

    #[test]
    fn cbc_decrypt_rejects_a_record_shorter_than_its_mac() {
        // One block that decrypts to all zeros: valid one-byte padding, but
        // only 15 bytes are left for a 20-byte HMAC-SHA1.
        let cipher = cbc_sha1(16);
        let key = <&Key<Aes128>>::try_from(&cipher.key[..]).unwrap();
        let mut block = [0u8; 16];
        block.copy_from_slice(&cipher.iv);
        Aes128::new(key).encrypt_block((&mut block).into());

        assert!(cipher.decrypt(&block, &[]).is_err());
    }

    #[test]
    fn cbc_round_trip_still_works() {
        let cipher = cbc_sha1(16);
        let sealed = cipher.encrypt(b"hello", b"aad").unwrap();
        assert_eq!(&cipher.decrypt(&sealed, b"aad").unwrap()[..], b"hello");
    }

    #[test]
    fn wrong_key_or_iv_lengths_are_errors_not_panics() {
        let short_iv = cbc_sha1(8);
        assert!(short_iv.encrypt(b"x", &[]).is_err());
        assert!(short_iv.decrypt(&[0u8; 32], &[]).is_err());

        let short_key = BlockCipherImpl::new(
            Bytes::from_static(&[0x11; 7]),
            Bytes::from_static(&[0x22; 16]),
            CipherType::Aes128Cbc,
            Bytes::from_static(&[0x33; 20]),
            MacAlgorithm::HmacSha1,
        );
        assert!(short_key.encrypt(b"x", &[]).is_err());
        assert!(short_key.decrypt(&[0u8; 32], &[]).is_err());

        for cipher_type in [CipherType::Aes128Gcm, CipherType::Aes256Gcm] {
            let aead = AeadImpl::new(
                Bytes::from(vec![0x44; cipher_type.key_size()]),
                Bytes::from_static(&[0x55; 5]),
                cipher_type,
            );
            assert!(aead.encrypt(b"x", &[]).is_err());
            assert!(aead.decrypt(&[0u8; 32], &[]).is_err());
        }
    }

    #[test]
    fn test_mac_algorithm_properties() {
        let mac = MacAlgorithm::HmacSha1;
        assert_eq!(mac.hash_size(), 20);

        let mac = MacAlgorithm::HmacSha256;
        assert_eq!(mac.hash_size(), 32);

        let mac = MacAlgorithm::HmacSha384;
        assert_eq!(mac.hash_size(), 48);
    }
}
