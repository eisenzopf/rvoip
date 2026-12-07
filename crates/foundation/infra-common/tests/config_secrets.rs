//! Secret handling in infra-common configuration: `SecretString`,
//! `SecretRef` (literal, `env:NAME`, bounded `NAME_FILE`), the redacted
//! effective-config view and strict unknown-field loading.
//!
//! Every test plants a canary and checks that it never shows up in `Debug`,
//! `Display`, serialization, errors or the redacted view.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rvoip_infra_common::config::{
    read_secret_file, redacted_view, ConfigLoader, ConfigProvider, SecretError, SecretFilePolicy,
    SecretRef, SecretString, REDACTED,
};
use rvoip_infra_common::errors::types::Error;
use serde::{Deserialize, Serialize};

static ENV_LOCK: Mutex<()> = Mutex::new(());

const CANARY: &str = "canary-7f3e9b-do-not-leak";

fn lock() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Fail without echoing `text`: it is the output under test and, on
/// failure, holds the canary.
fn assert_clean(text: &str) {
    assert!(
        !text.contains(CANARY),
        "canary leaked into diagnostic output"
    );
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(test: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "rvoip-infra-common-secrets-{}-{}",
            test,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        TempDir(dir)
    }

    fn write(&self, name: &str, contents: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, contents).expect("write file");
        path
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct EnvVars(Vec<String>);

impl EnvVars {
    fn new() -> Self {
        EnvVars(Vec::new())
    }

    fn set(&mut self, key: &str, value: impl AsRef<std::ffi::OsStr>) {
        std::env::set_var(key, value);
        self.0.push(key.to_string());
    }

    fn unset(&mut self, key: &str) {
        std::env::remove_var(key);
        self.0.push(key.to_string());
    }
}

impl Drop for EnvVars {
    fn drop(&mut self) {
        for key in &self.0 {
            std::env::remove_var(key);
        }
    }
}

#[test]
fn secret_string_never_renders_material() {
    let secret = SecretString::new(CANARY);
    assert_clean(&format!("{secret:?}"));
    assert_clean(&format!("{secret:#?}"));
    assert_clean(&format!("{secret}"));
    let json = serde_json::to_string(&secret).unwrap();
    assert_clean(&json);
    assert_eq!(json, format!("\"{REDACTED}\""));
    assert_eq!(secret.expose_secret(), CANARY);
}

#[test]
fn secret_string_refuses_the_redaction_marker() {
    let error = serde_json::from_str::<SecretString>(&format!("\"{REDACTED}\"")).unwrap_err();
    assert!(error.to_string().contains("redaction marker"));
    let error = serde_json::from_str::<SecretString>("12345").unwrap_err();
    assert!(!error.to_string().contains("12345"));
}

#[test]
fn literal_reference_is_redacted_everywhere() {
    let reference = SecretRef::parse(CANARY).unwrap();
    assert!(!reference.is_env());
    assert_clean(&format!("{reference:?}"));
    assert_clean(&serde_json::to_string(&reference).unwrap());
    assert_eq!(reference.resolve().unwrap().expose_secret(), CANARY);
}

#[test]
fn invalid_references_fail_without_echoing_input() {
    for bad in ["env:", "env:1ABC", "env:BAD-NAME", "env:SPACE NAME"] {
        let error = SecretRef::parse(bad).unwrap_err();
        assert_eq!(error, SecretError::InvalidReference);
    }
    let long = format!("env:{}", "A".repeat(257));
    assert_eq!(
        SecretRef::parse(&long).unwrap_err(),
        SecretError::InvalidReference
    );
    assert_eq!(SecretRef::parse("").unwrap_err(), SecretError::Empty);
    assert_eq!(
        SecretRef::literal(format!("{CANARY}\0")).unwrap_err(),
        SecretError::ContainsNul
    );
    assert_eq!(
        SecretRef::parse(REDACTED).unwrap_err(),
        SecretError::RedactionMarker
    );
    // `literal` keeps an `env:`-looking value as a literal.
    let literal = SecretRef::literal("env:NOT_A_REFERENCE").unwrap();
    assert!(!literal.is_env());
}

#[test]
fn env_reference_direct_value_wins_over_file() {
    let _guard = lock();
    let dir = TempDir::new("direct-wins");
    let file = dir.write("secret", b"from-file\n");
    let mut env = EnvVars::new();
    let name = "RVOIP_SECRET_TEST_DIRECT_WINS";
    env.set(name, CANARY);
    env.set(&format!("{name}_FILE"), &file);

    let reference = SecretRef::parse(&format!("env:{name}")).unwrap();
    assert!(reference.is_env());
    assert_eq!(reference.env_name(), Some(name));
    assert_clean(&format!("{reference:?}"));
    assert!(!format!("{reference:?}").contains(name));
    assert_eq!(reference.resolve().unwrap().expose_secret(), CANARY);

    env.unset(name);
    assert_eq!(reference.resolve().unwrap().expose_secret(), "from-file");
}

#[test]
fn env_reference_missing_empty_and_errors_are_fixed() {
    let _guard = lock();
    let mut env = EnvVars::new();
    let name = "RVOIP_SECRET_TEST_MISSING_CANARY";
    env.unset(name);
    env.unset(&format!("{name}_FILE"));
    let reference = SecretRef::parse(&format!("env:{name}")).unwrap();
    let error = reference.resolve().unwrap_err();
    assert_eq!(error, SecretError::Missing);
    assert!(!error.to_string().contains("CANARY"));
    let infra: Error = error.into();
    assert!(!infra.to_string().contains("CANARY"));

    env.set(name, "");
    assert_eq!(reference.resolve().unwrap_err(), SecretError::Empty);
}

#[cfg(unix)]
#[test]
fn env_reference_rejects_non_utf8_direct_value() {
    use std::os::unix::ffi::OsStrExt;
    let _guard = lock();
    let mut env = EnvVars::new();
    let name = "RVOIP_SECRET_TEST_NON_UTF8";
    env.set(name, std::ffi::OsStr::from_bytes(b"\xff\xfe"));
    let reference = SecretRef::env(name).unwrap();
    assert_eq!(reference.resolve().unwrap_err(), SecretError::InvalidUtf8);
}

#[test]
fn secret_file_bounds() {
    let dir = TempDir::new("file-bounds");
    let policy = SecretFilePolicy::default();

    let ok = dir.write("ok", format!("{CANARY}\r\n").as_bytes());
    assert_eq!(
        read_secret_file(&ok, &policy).unwrap().expose_secret(),
        CANARY
    );
    let bare = dir.write("bare", CANARY.as_bytes());
    assert_eq!(
        read_secret_file(&bare, &policy).unwrap().expose_secret(),
        CANARY
    );

    let cases: &[(&str, Vec<u8>, SecretError)] = &[
        (
            "big",
            vec![b'x'; policy.max_bytes as usize + 1],
            SecretError::FileTooLarge,
        ),
        (
            "nul",
            format!("{CANARY}\0").into_bytes(),
            SecretError::ContainsNul,
        ),
        ("utf8", vec![b'a', 0xff, 0xfe], SecretError::InvalidUtf8),
        (
            "interior",
            format!("{CANARY}\nsecond").into_bytes(),
            SecretError::AmbiguousLineBreak,
        ),
        (
            "two-trailing",
            format!("{CANARY}\n\n").into_bytes(),
            SecretError::AmbiguousLineBreak,
        ),
        (
            "lone-cr",
            format!("{CANARY}\r").into_bytes(),
            SecretError::AmbiguousLineBreak,
        ),
        ("empty", Vec::new(), SecretError::Empty),
        ("newline-only", b"\n".to_vec(), SecretError::Empty),
    ];
    for (name, contents, expected) in cases {
        let path = dir.write(name, contents);
        let error = read_secret_file(&path, &policy).unwrap_err();
        assert_eq!(error, *expected, "case {name}");
        assert_clean(&error.to_string());
        assert!(!error.to_string().contains(&*dir.path().to_string_lossy()));
    }

    let tight = SecretFilePolicy::with_max_bytes(4);
    assert_eq!(
        read_secret_file(&ok, &tight).unwrap_err(),
        SecretError::FileTooLarge
    );
    assert_eq!(
        read_secret_file(dir.path(), &policy).unwrap_err(),
        SecretError::NotAFile
    );
    assert_eq!(
        read_secret_file(&dir.path().join("absent"), &policy).unwrap_err(),
        SecretError::FileUnreadable
    );
}

#[derive(Debug, Serialize, Deserialize)]
struct Upstream {
    url: String,
    api_key: SecretRef,
    password: String,
    #[serde(default)]
    token_ref: Option<SecretRef>,
}

#[derive(Debug, Serialize, Deserialize)]
struct AppConfig {
    name: String,
    upstream: Upstream,
    #[serde(default)]
    signing: Option<SecretString>,
}

#[test]
fn loaded_config_debug_and_redacted_view_hide_every_source() {
    let _guard = lock();
    let dir = TempDir::new("loaded-config");
    let secret_file = dir.write("token", format!("{CANARY}-file\n").as_bytes());
    let mut env = EnvVars::new();
    env.unset("RVOIP_SECRET_TEST_TOKEN");
    env.set("RVOIP_SECRET_TEST_TOKEN_FILE", &secret_file);
    env.set("SECRETAPP__SIGNING", format!("{CANARY}-env-overlay"));
    dir.write(
        "secretapp.toml",
        format!(
            r#"
name = "svc"
[upstream]
url = "https://upstream.invalid"
api_key = "{CANARY}-literal"
password = "{CANARY}-plain"
token_ref = "env:RVOIP_SECRET_TEST_TOKEN"
"#
        )
        .as_bytes(),
    );

    let provider = ConfigLoader::new(dir.path(), "test")
        .load_with_env::<AppConfig>("secretapp")
        .expect("load config");
    let config = provider.config();

    // Debug of the whole loaded config.
    let debug = format!("{config:?}");
    assert!(debug.contains("SecretRef::Literal"));
    assert!(!debug.contains(&format!("{CANARY}-literal")));
    assert!(!debug.contains(&format!("{CANARY}-env-overlay")));
    // The plain `password: String` field is the caller's own Debug; only the
    // redacted view covers it.

    let view = provider.redacted_view().unwrap();
    let rendered = view.to_string();
    assert_clean(&rendered);
    assert_eq!(view["upstream"]["api_key"], REDACTED);
    assert_eq!(view["upstream"]["password"], REDACTED);
    assert_eq!(view["upstream"]["token_ref"], "env:RVOIP_SECRET_TEST_TOKEN");
    assert_eq!(view["upstream"]["url"], "https://upstream.invalid");
    assert_eq!(view["signing"], REDACTED);
    assert_eq!(view["name"], "svc");
    assert_clean(&redacted_view(&*config).unwrap().to_string());

    // The generic provider path cannot read secrets back out.
    let via_get = ConfigProvider::get::<serde_json::Value>(&provider, "");
    let via_get = via_get.unwrap().to_string();
    assert!(!via_get.contains(&format!("{CANARY}-literal")));
    assert!(!via_get.contains(&format!("{CANARY}-env-overlay")));
    assert!(ConfigProvider::get::<AppConfig>(&provider, "").is_err());

    // Late resolution still reaches every source.
    assert_eq!(
        config.upstream.api_key.resolve().unwrap().expose_secret(),
        format!("{CANARY}-literal")
    );
    assert_eq!(
        config
            .upstream
            .token_ref
            .as_ref()
            .unwrap()
            .resolve()
            .unwrap()
            .expose_secret(),
        format!("{CANARY}-file")
    );
    assert_eq!(
        config.signing.as_ref().unwrap().expose_secret(),
        format!("{CANARY}-env-overlay")
    );
}

#[test]
fn config_deserialize_errors_do_not_echo_secret_values() {
    let _guard = lock();
    let dir = TempDir::new("bad-secret-type");
    dir.write(
        "bad.toml",
        br#"
name = "svc"
signing = 987654321
[upstream]
url = "u"
api_key = "env:BAD-NAME"
password = "p"
"#,
    );
    let error = ConfigLoader::new(dir.path(), "test")
        .load_from_file::<AppConfig, _>("bad.toml")
        .unwrap_err()
        .to_string();
    assert!(!error.contains("987654321"), "error echoed a secret value");
    assert!(!error.contains("BAD-NAME"), "error echoed a reference name");
}

#[derive(Debug, Deserialize)]
struct Strict {
    host: String,
    #[serde(default)]
    nested: Nested,
}

#[derive(Debug, Default, Deserialize)]
struct Nested {
    #[serde(default)]
    port: u16,
}

#[test]
fn strict_mode_rejects_unknown_fields_only_when_requested() {
    let _guard = lock();
    let dir = TempDir::new("strict");
    dir.write(
        "strict.toml",
        format!("host = \"h\"\nhots = \"{CANARY}\"\n[nested]\nport = 1\nprot = 2\n").as_bytes(),
    );

    let lenient = ConfigLoader::new(dir.path(), "test");
    assert!(!lenient.strict_unknown_fields());
    let loaded = lenient
        .load_from_file::<Strict, _>("strict.toml")
        .expect("lenient load ignores unknown keys");
    assert_eq!(loaded.config().host, "h");
    assert_eq!(loaded.config().nested.port, 1);

    let strict = ConfigLoader::new(dir.path(), "test").with_strict_unknown_fields(true);
    let error = strict
        .load_from_file::<Strict, _>("strict.toml")
        .unwrap_err();
    let Error::Config(message) = error else {
        panic!("expected a config error");
    };
    assert!(
        message.contains("hots"),
        "unknown top-level key not reported"
    );
    assert!(
        message.contains("nested.prot"),
        "unknown nested key not reported"
    );
    assert_clean(&message);

    // Environment overlays are checked as well.
    dir.write("strictenv.toml", b"host = \"h\"\n");
    let mut env = EnvVars::new();
    env.set("STRICTENV__TYPO", CANARY);
    let error = ConfigLoader::new(dir.path(), "test")
        .with_strict_unknown_fields(true)
        .load_with_env::<Strict>("strictenv")
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("typo"),
        "unknown environment key not reported"
    );
    assert_clean(&error);
}
