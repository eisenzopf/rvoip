//! Redacted secret values and late-bound secret references.
//!
//! [`SecretString`] holds secret material. Its `Debug`, `Display` and
//! `Serialize` output is always [`REDACTED`], and its memory is zeroized when
//! it is dropped. The material is only reachable through
//! [`SecretString::expose_secret`].
//!
//! [`SecretRef`] is what a configuration file holds: either a literal secret
//! or an `env:NAME` reference that is resolved later, at the startup or
//! operation boundary that needs it.
//!
//! # Resolving `env:NAME`
//!
//! 1. If the environment variable `NAME` is set, its value is the secret. A
//!    direct value always takes precedence over `NAME_FILE`.
//! 2. Otherwise, if `NAME_FILE` is set, it names a file whose contents are the
//!    secret. The file is read with [`SecretFilePolicy`] bounds.
//! 3. Otherwise the reference is [`SecretError::Missing`].
//!
//! A set but empty value (direct or file) is [`SecretError::Empty`], never a
//! silent empty secret. A value that is not UTF-8 is
//! [`SecretError::InvalidUtf8`].
//!
//! # Secret files
//!
//! A secret file must be a regular file of at most
//! [`SecretFilePolicy::max_bytes`] bytes (16 KiB by default), valid UTF-8,
//! without NUL bytes. One trailing line ending (`\n` or `\r\n`) is removed,
//! since most tools that write secret files add one. Any other line break
//! (an interior one, or a second trailing one) is rejected as ambiguous
//! rather than guessed at.
//!
//! # Errors
//!
//! Every [`SecretError`] has a fixed message. Errors never contain the secret,
//! the environment variable name, or the file path, so they are safe to log.

use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use serde::de::{self, Deserializer, Visitor};
use serde::{Deserialize, Serialize, Serializer};
use thiserror::Error;
use zeroize::Zeroizing;

use crate::errors::types::Error as InfraError;

/// The text every redacted value is rendered as.
pub const REDACTED: &str = "[REDACTED]";

/// Prefix that marks a [`SecretRef`] as an environment reference.
pub const ENV_REFERENCE_PREFIX: &str = "env:";

/// Suffix appended to an environment variable name to find its secret file.
pub const SECRET_FILE_SUFFIX: &str = "_FILE";

/// Default upper bound for a secret file, in bytes.
pub const DEFAULT_MAX_SECRET_FILE_BYTES: u64 = 16 * 1024;

/// Longest environment variable name an `env:` reference may use.
pub const MAX_ENV_NAME_LEN: usize = 256;

/// Why a secret could not be resolved or accepted.
///
/// Messages are fixed and contain no secret material, environment variable
/// names or file paths.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum SecretError {
    /// The reference is malformed: an empty literal, a literal with a NUL
    /// byte, or an `env:` reference whose name is not `[A-Za-z_][A-Za-z0-9_]*`.
    #[error("secret reference is invalid")]
    InvalidReference,
    /// Neither the environment variable nor its `_FILE` companion is set.
    #[error("referenced secret is not set")]
    Missing,
    /// The secret is set but empty.
    #[error("referenced secret is empty")]
    Empty,
    /// The secret is not valid UTF-8.
    #[error("referenced secret is not valid UTF-8")]
    InvalidUtf8,
    /// The secret contains a NUL byte.
    #[error("referenced secret contains a NUL byte")]
    ContainsNul,
    /// The secret contains line breaks other than one trailing line ending.
    #[error("referenced secret contains an ambiguous line break")]
    AmbiguousLineBreak,
    /// The secret file is larger than the configured bound.
    #[error("referenced secret file is too large")]
    FileTooLarge,
    /// The secret file path does not name a regular file.
    #[error("referenced secret file is not a regular file")]
    NotAFile,
    /// The secret file could not be opened or read.
    #[error("referenced secret file could not be read")]
    FileUnreadable,
    /// A value equal to the redaction marker was offered as a secret. This
    /// is what a redacted view looks like, so it is refused instead of being
    /// used as a credential.
    #[error("redaction marker is not a valid secret")]
    RedactionMarker,
}

impl From<SecretError> for InfraError {
    fn from(error: SecretError) -> Self {
        InfraError::Config(error.to_string())
    }
}

/// Secret text that never appears in diagnostics.
///
/// * `Debug`, `Display` and `Serialize` all render [`REDACTED`].
/// * The buffer is zeroized on drop.
/// * `Deserialize` accepts a plain string, but refuses the redaction marker,
///   so a redacted configuration that is read back (for example through
///   [`ConfigProvider::get`](crate::config::ConfigProvider::get)) fails
///   instead of producing a credential equal to `[REDACTED]`.
///
/// Read the material with [`expose_secret`](Self::expose_secret) at the point
/// that needs it, and do not copy it into an unprotected `String`.
#[derive(Clone)]
pub struct SecretString {
    inner: Zeroizing<String>,
}

impl SecretString {
    /// Wrap secret material.
    pub fn new(value: impl Into<String>) -> Self {
        Self {
            inner: Zeroizing::new(value.into()),
        }
    }

    /// Return the secret material. This is the only way to read it.
    pub fn expose_secret(&self) -> &str {
        self.inner.as_str()
    }

    /// Length of the secret in bytes.
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Whether the secret is empty.
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }
}

impl From<String> for SecretString {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<&str> for SecretString {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SecretString({REDACTED})")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

impl Serialize for SecretString {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(REDACTED)
    }
}

impl<'de> Deserialize<'de> for SecretString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(SecretVisitor).and_then(|v| {
            if v.expose_secret() == REDACTED {
                Err(de::Error::custom(SecretError::RedactionMarker))
            } else {
                Ok(v)
            }
        })
    }
}

struct SecretVisitor;

impl<'de> Visitor<'de> for SecretVisitor {
    type Value = SecretString;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a secret string")
    }

    // `deserialize_any` routes every shape here. The default `invalid_type`
    // messages echo the rejected value, so the rejected shapes get a fixed
    // message instead.
    fn visit_str<E: de::Error>(self, v: &str) -> Result<SecretString, E> {
        Ok(SecretString::new(v))
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<SecretString, E> {
        Ok(SecretString::new(v))
    }

    fn visit_i64<E: de::Error>(self, _: i64) -> Result<SecretString, E> {
        Err(E::custom("expected a secret string"))
    }

    fn visit_u64<E: de::Error>(self, _: u64) -> Result<SecretString, E> {
        Err(E::custom("expected a secret string"))
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<SecretString, E> {
        Err(E::custom("expected a secret string"))
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<SecretString, E> {
        Err(E::custom("expected a secret string"))
    }

    fn visit_bytes<E: de::Error>(self, _: &[u8]) -> Result<SecretString, E> {
        Err(E::custom("expected a secret string"))
    }

    fn visit_unit<E: de::Error>(self) -> Result<SecretString, E> {
        Err(E::custom("expected a secret string"))
    }

    fn visit_seq<A: de::SeqAccess<'de>>(self, _: A) -> Result<SecretString, A::Error> {
        Err(de::Error::custom("expected a secret string"))
    }

    fn visit_map<A: de::MapAccess<'de>>(self, _: A) -> Result<SecretString, A::Error> {
        Err(de::Error::custom("expected a secret string"))
    }
}

/// Bounds applied when a secret is read from a `NAME_FILE` file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SecretFilePolicy {
    /// Largest accepted file, in bytes.
    pub max_bytes: u64,
}

impl SecretFilePolicy {
    /// A policy with a custom size bound.
    pub fn with_max_bytes(max_bytes: u64) -> Self {
        Self { max_bytes }
    }
}

impl Default for SecretFilePolicy {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_SECRET_FILE_BYTES,
        }
    }
}

#[derive(Clone)]
enum SecretRefKind {
    Literal(SecretString),
    Env(String),
}

/// A configured secret: a literal value or an `env:NAME` reference.
///
/// In a configuration file a `SecretRef` is a string. `env:NAME` is an
/// environment reference resolved by [`resolve`](Self::resolve) (see the
/// [module documentation](self) for the `NAME` / `NAME_FILE` precedence);
/// any other string is a literal secret. Use [`SecretRef::literal`] to build
/// a literal that itself starts with `env:`.
///
/// * `Debug` never shows a literal. For an environment reference it shows
///   only that it is one, not the variable name.
/// * `Serialize` renders a literal as [`REDACTED`] and an environment
///   reference as `env:NAME`. The variable name is configuration, not secret
///   material, and keeping it lets the reference survive a round trip.
#[derive(Clone)]
pub struct SecretRef {
    kind: SecretRefKind,
}

impl SecretRef {
    /// Parse a configuration string: `env:NAME` or a literal secret.
    pub fn parse(value: &str) -> Result<Self, SecretError> {
        match value.strip_prefix(ENV_REFERENCE_PREFIX) {
            Some(name) => Self::env(name),
            None => Self::literal(value),
        }
    }

    /// A literal secret, taken as is.
    pub fn literal(value: impl Into<String>) -> Result<Self, SecretError> {
        let secret = SecretString::new(value);
        validate_material(secret.expose_secret())?;
        if secret.expose_secret() == REDACTED {
            return Err(SecretError::RedactionMarker);
        }
        Ok(Self {
            kind: SecretRefKind::Literal(secret),
        })
    }

    /// A reference to the environment variable `name` (and `name_FILE`).
    pub fn env(name: impl Into<String>) -> Result<Self, SecretError> {
        let name = name.into();
        if !valid_env_name(&name) {
            return Err(SecretError::InvalidReference);
        }
        Ok(Self {
            kind: SecretRefKind::Env(name),
        })
    }

    /// Whether this is an `env:` reference.
    pub fn is_env(&self) -> bool {
        matches!(self.kind, SecretRefKind::Env(_))
    }

    /// The referenced environment variable name, for `env:` references.
    pub fn env_name(&self) -> Option<&str> {
        match &self.kind {
            SecretRefKind::Env(name) => Some(name),
            SecretRefKind::Literal(_) => None,
        }
    }

    /// Resolve the secret with the default [`SecretFilePolicy`].
    pub fn resolve(&self) -> Result<SecretString, SecretError> {
        self.resolve_with(&SecretFilePolicy::default())
    }

    /// Resolve the secret, reading any `NAME_FILE` under `policy`.
    pub fn resolve_with(&self, policy: &SecretFilePolicy) -> Result<SecretString, SecretError> {
        match &self.kind {
            SecretRefKind::Literal(secret) => Ok(secret.clone()),
            SecretRefKind::Env(name) => resolve_env(name, policy),
        }
    }

    /// Whether two references name the same source, without resolving them.
    pub fn same_reference(&self, other: &Self) -> bool {
        match (&self.kind, &other.kind) {
            (SecretRefKind::Env(a), SecretRefKind::Env(b)) => a == b,
            (SecretRefKind::Literal(a), SecretRefKind::Literal(b)) => {
                a.expose_secret() == b.expose_secret()
            }
            _ => false,
        }
    }
}

impl fmt::Debug for SecretRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            SecretRefKind::Literal(_) => write!(f, "SecretRef::Literal({REDACTED})"),
            SecretRefKind::Env(_) => write!(f, "SecretRef::Env({REDACTED})"),
        }
    }
}

impl Serialize for SecretRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.kind {
            SecretRefKind::Literal(_) => serializer.serialize_str(REDACTED),
            SecretRefKind::Env(name) => {
                serializer.serialize_str(&format!("{ENV_REFERENCE_PREFIX}{name}"))
            }
        }
    }
}

impl<'de> Deserialize<'de> for SecretRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = SecretString::deserialize(deserializer)?;
        SecretRef::parse(raw.expose_secret()).map_err(de::Error::custom)
    }
}

fn valid_env_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_ENV_NAME_LEN
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

fn validate_material(value: &str) -> Result<(), SecretError> {
    if value.is_empty() {
        return Err(SecretError::Empty);
    }
    if value.contains('\0') {
        return Err(SecretError::ContainsNul);
    }
    Ok(())
}

fn resolve_env(name: &str, policy: &SecretFilePolicy) -> Result<SecretString, SecretError> {
    match std::env::var_os(name) {
        Some(value) => {
            let value = Zeroizing::new(value.into_string().map_err(|_| SecretError::InvalidUtf8)?);
            validate_material(&value)?;
            Ok(SecretString::new(value.as_str()))
        }
        None => {
            let file_var = format!("{name}{SECRET_FILE_SUFFIX}");
            match std::env::var_os(file_var) {
                Some(path) if path.is_empty() => Err(SecretError::Missing),
                Some(path) => read_secret_file(Path::new(&path), policy),
                None => Err(SecretError::Missing),
            }
        }
    }
}

/// Read a secret file under `policy`.
///
/// See the [module documentation](self) for the accepted format.
pub fn read_secret_file(
    path: &Path,
    policy: &SecretFilePolicy,
) -> Result<SecretString, SecretError> {
    let file = File::open(path).map_err(|_| SecretError::FileUnreadable)?;
    let metadata = file.metadata().map_err(|_| SecretError::FileUnreadable)?;
    if !metadata.is_file() {
        return Err(SecretError::NotAFile);
    }
    if metadata.len() > policy.max_bytes {
        return Err(SecretError::FileTooLarge);
    }
    let mut bytes = Zeroizing::new(Vec::new());
    file.take(policy.max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| SecretError::FileUnreadable)?;
    if bytes.len() as u64 > policy.max_bytes {
        return Err(SecretError::FileTooLarge);
    }
    if bytes.contains(&0) {
        return Err(SecretError::ContainsNul);
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| SecretError::InvalidUtf8)?;
    let text = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(text);
    if text.contains(['\n', '\r']) {
        return Err(SecretError::AmbiguousLineBreak);
    }
    if text.is_empty() {
        return Err(SecretError::Empty);
    }
    Ok(SecretString::new(text))
}

/// Key fragments whose plain-string values [`redacted_view`] also hides.
const SENSITIVE_KEY_FRAGMENTS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "api_key",
    "apikey",
    "private_key",
    "credential",
    "authorization",
];

/// Serialize `config` into a view that is safe to log or show in
/// diagnostics.
///
/// [`SecretString`] and [`SecretRef`] values already serialize redacted.
/// As a second line of defence for configuration types that still hold a
/// credential in a plain `String`, any string value under a key that looks
/// sensitive (`password`, `secret`, `token`, `api_key`, `credential`,
/// `authorization`, ...) is replaced with [`REDACTED`] as well, except for `env:`
/// references.
pub fn redacted_view<T: Serialize + ?Sized>(
    config: &T,
) -> crate::errors::types::Result<serde_json::Value> {
    let mut value = serde_json::to_value(config)
        .map_err(|_| InfraError::Config("failed to serialize configuration view".to_string()))?;
    redact_sensitive_keys(&mut value, false);
    Ok(value)
}

fn key_is_sensitive(key: &str) -> bool {
    let key = key.to_ascii_lowercase().replace('-', "_");
    SENSITIVE_KEY_FRAGMENTS
        .iter()
        .any(|fragment| key.contains(fragment))
}

fn redact_sensitive_keys(value: &mut serde_json::Value, sensitive: bool) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                redact_sensitive_keys(child, sensitive || key_is_sensitive(key));
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                redact_sensitive_keys(item, sensitive);
            }
        }
        serde_json::Value::String(text)
            if sensitive && !text.starts_with(ENV_REFERENCE_PREFIX) && text != REDACTED =>
        {
            *text = REDACTED.to_string();
        }
        _ => {}
    }
}
