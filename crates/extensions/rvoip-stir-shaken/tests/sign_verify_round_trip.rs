//! End-to-end sign → verify round-trip for STIR/SHAKEN.
//!
//! Generates a fresh P-256 keypair + self-signed cert at test time,
//! signs a PASSporT with the matching `ShakenSigner`, then runs the
//! `ShakenVerifier` against a `CertResolver` stub that returns the
//! generated cert. This proves the JWS signature path is correct
//! end-to-end (header.payload computation, ES256 signing, SPKI
//! extraction, JWS verification) without any external dependencies.
//!
//! Chain-validation is out of scope for these tests: the cert is
//! self-signed, so they opt into
//! `ShakenVerifierConfig::danger_accept_any_certificate`. The default
//! configuration rejects it, which
//! `self_signed_cert_is_rejected_by_default` pins. The tests at the end
//! of the file check that the default verifier refuses before touching
//! the network.

use async_trait::async_trait;
use bytes::Bytes;
use rcgen::{CertificateParams, KeyPair, PKCS_ECDSA_P256_SHA256};
use rvoip_sip_core::types::address::Address;
use rvoip_sip_core::types::from::From as FromHeader;
use rvoip_sip_core::types::identity::Identity;
use rvoip_sip_core::types::to::To as ToHeader;
use rvoip_sip_core::types::TypedHeader;
use rvoip_sip_core::{Method, Request};
use rvoip_sip_dialog::manager::{
    PASSporTSigner, PASSporTVerifier, PassportClaimSummary, VerificationOutcome,
};
use rvoip_stir_shaken::{
    CertResolver, ShakenSigner, ShakenSignerConfig, ShakenVerifier, ShakenVerifierConfig,
    VerifierError,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use url::Url;

const CERT_URL: &str = "https://cert.test.example/p.cer";

/// Holds the freshly generated cert pair so signer + resolver can
/// share key material in a single test invocation.
struct TestCertPair {
    /// PEM-encoded EC private key — fed to ShakenSigner::from_pem.
    private_key_pem: String,
    /// DER-encoded X.509 cert — returned by the resolver stub.
    cert_der: Vec<u8>,
}

impl TestCertPair {
    fn generate() -> Self {
        let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).expect("keypair");
        let private_key_pem = key_pair.serialize_pem();

        let mut params = CertificateParams::new(vec!["test.example".into()]).expect("params");
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "STIR-SHAKEN test cert");

        let cert = params.self_signed(&key_pair).expect("self-sign");
        let cert_der = cert.der().to_vec();

        Self {
            private_key_pem,
            cert_der,
        }
    }
}

/// CertResolver stub that always returns the test cert, counts how
/// often it was asked, and records the URLs it was asked for.
struct StubResolver {
    cert_der: Vec<u8>,
    fetches: Arc<AtomicUsize>,
    urls: Arc<Mutex<Vec<String>>>,
}

impl StubResolver {
    fn new(cert_der: Vec<u8>) -> Self {
        Self {
            cert_der,
            fetches: Arc::new(AtomicUsize::new(0)),
            urls: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

#[async_trait]
impl CertResolver for StubResolver {
    async fn fetch(&self, url: &Url) -> Result<Vec<u8>, VerifierError> {
        self.fetches.fetch_add(1, Ordering::SeqCst);
        self.urls.lock().unwrap().push(url.to_string());
        Ok(self.cert_der.clone())
    }
}

/// Verifier config for these self-signed-cert tests: chain validation
/// is explicitly switched off.
fn self_signed_test_config() -> ShakenVerifierConfig {
    ShakenVerifierConfig::default().danger_accept_any_certificate()
}

fn build_invite(from_tn: &str, to_tn: &str) -> Request {
    let from_uri: rvoip_sip_core::types::uri::Uri = format!("tel:{}", from_tn).parse().unwrap();
    let to_uri: rvoip_sip_core::types::uri::Uri = format!("tel:{}", to_tn).parse().unwrap();
    Request::new(Method::Invite, to_uri.clone())
        .with_header(TypedHeader::From(FromHeader::new(Address::new(from_uri))))
        .with_header(TypedHeader::To(ToHeader::new(Address::new(to_uri))))
}

fn matching_claims(from_tn: &str, to_tn: &str) -> PassportClaimSummary {
    PassportClaimSummary {
        orig_tn: Some(from_tn.to_string()),
        orig_uri: Some(format!("tel:{}", from_tn)),
        dest_tn: Some(to_tn.to_string()),
        dest_uri: Some(format!("tel:{}", to_tn)),
        iat: 0,
        origid: Some(uuid::Uuid::new_v4()),
        attest: Some("A".into()),
        ppt: Some("shaken".into()),
    }
}

#[tokio::test]
async fn full_sign_then_verify_round_trip_yields_valid() {
    let pair = TestCertPair::generate();
    let cert_url = Url::parse(CERT_URL).unwrap();

    let signer = ShakenSigner::from_pem(
        pair.private_key_pem.as_bytes(),
        ShakenSignerConfig::new(cert_url.clone()),
    )
    .expect("load signer");

    let claims = matching_claims("+15551234567", "+15559876543");
    let identity_value = signer.sign(claims).await.expect("sign");

    let identity = Identity::with_params(
        identity_value.jwt,
        Some(identity_value.info),
        Some(identity_value.alg),
        identity_value.ppt,
    );

    let resolver: Arc<dyn CertResolver> = Arc::new(StubResolver::new(pair.cert_der));
    let verifier = ShakenVerifier::new(resolver, self_signed_test_config());

    let request = build_invite("+15551234567", "+15559876543");
    let raw_bytes = Bytes::from_static(b"INVITE\r\n\r\n");

    let outcome = verifier.verify(&raw_bytes, &identity, &request).await;
    assert!(
        matches!(outcome, VerificationOutcome::Valid { ref attest, .. } if attest.as_deref() == Some("A")),
        "expected Valid attest=A, got {:?}",
        outcome
    );
}

#[tokio::test]
async fn tampered_signature_yields_bad_signature() {
    let pair = TestCertPair::generate();
    let cert_url = Url::parse(CERT_URL).unwrap();

    let signer = ShakenSigner::from_pem(
        pair.private_key_pem.as_bytes(),
        ShakenSignerConfig::new(cert_url),
    )
    .expect("load signer");

    let identity_value = signer
        .sign(matching_claims("+15551234567", "+15559876543"))
        .await
        .expect("sign");

    // Flip a bit in the signature segment.
    let mut jwt = identity_value.jwt.clone();
    {
        // Get the signature index — text after the last `.`.
        let dot = jwt.rfind('.').unwrap();
        let sig_start = dot + 1;
        // SAFETY: ASCII string; flipping a base64url char to a
        // different valid one (A↔B) changes the signature without
        // breaking the JWT format.
        unsafe {
            let bytes = jwt.as_bytes_mut();
            let c = bytes[sig_start];
            bytes[sig_start] = if c == b'A' { b'B' } else { b'A' };
        }
    }

    let identity = Identity::with_params(
        jwt,
        Some(identity_value.info),
        Some(identity_value.alg),
        identity_value.ppt,
    );

    let resolver: Arc<dyn CertResolver> = Arc::new(StubResolver::new(pair.cert_der));
    let verifier = ShakenVerifier::new(resolver, self_signed_test_config());
    let request = build_invite("+15551234567", "+15559876543");
    let raw_bytes = Bytes::from_static(b"INVITE\r\n\r\n");

    let outcome = verifier.verify(&raw_bytes, &identity, &request).await;
    assert!(
        matches!(outcome, VerificationOutcome::BadSignature),
        "expected BadSignature, got {:?}",
        outcome
    );
}

#[tokio::test]
async fn claim_mismatch_on_from_uri_rejects() {
    let pair = TestCertPair::generate();
    let cert_url = Url::parse(CERT_URL).unwrap();

    let signer = ShakenSigner::from_pem(
        pair.private_key_pem.as_bytes(),
        ShakenSignerConfig::new(cert_url),
    )
    .expect("load signer");

    // Sign claims for +1...4567, but submit a SIP request with a different From.
    let identity_value = signer
        .sign(matching_claims("+15551234567", "+15559876543"))
        .await
        .expect("sign");

    let identity = Identity::with_params(
        identity_value.jwt,
        Some(identity_value.info),
        Some(identity_value.alg),
        identity_value.ppt,
    );

    let resolver: Arc<dyn CertResolver> = Arc::new(StubResolver::new(pair.cert_der));
    let verifier = ShakenVerifier::new(resolver, self_signed_test_config());

    // SIP From uses a DIFFERENT TN than the signed PASSporT claims.
    let request = build_invite("+15559999999", "+15559876543");
    let raw_bytes = Bytes::from_static(b"INVITE\r\n\r\n");

    let outcome = verifier.verify(&raw_bytes, &identity, &request).await;
    assert!(
        matches!(
            outcome,
            VerificationOutcome::ClaimMismatch { field: "orig" }
        ),
        "expected ClaimMismatch on orig, got {:?}",
        outcome
    );
}

#[tokio::test]
async fn stale_iat_outside_window_rejects() {
    let pair = TestCertPair::generate();
    let cert_url = Url::parse(CERT_URL).unwrap();

    let mut signer_config = ShakenSignerConfig::new(cert_url);
    // Sign with iat way in the past (5 minutes ago).
    signer_config.iat_skew_secs = -300;
    let signer = ShakenSigner::from_pem(pair.private_key_pem.as_bytes(), signer_config)
        .expect("load signer");

    let identity_value = signer
        .sign(matching_claims("+15551234567", "+15559876543"))
        .await
        .expect("sign");

    let identity = Identity::with_params(
        identity_value.jwt,
        Some(identity_value.info),
        Some(identity_value.alg),
        identity_value.ppt,
    );

    let resolver: Arc<dyn CertResolver> = Arc::new(StubResolver::new(pair.cert_der));
    // 60-s freshness window (the default). The signed
    // PASSporT is 5 minutes stale → should be rejected.
    let verifier = ShakenVerifier::new(resolver, self_signed_test_config());
    let request = build_invite("+15551234567", "+15559876543");
    let raw_bytes = Bytes::from_static(b"INVITE\r\n\r\n");

    let outcome = verifier.verify(&raw_bytes, &identity, &request).await;
    assert!(
        matches!(outcome, VerificationOutcome::Stale { skew_secs } if skew_secs > 60),
        "expected Stale with skew > 60, got {:?}",
        outcome
    );
}

/// Sign a PASSporT for the standard test TNs with `pair`'s key.
async fn signed_identity(pair: &TestCertPair, iat_skew_secs: i64) -> Identity {
    let mut signer_config = ShakenSignerConfig::new(Url::parse(CERT_URL).unwrap());
    signer_config.iat_skew_secs = iat_skew_secs;
    let signer = ShakenSigner::from_pem(pair.private_key_pem.as_bytes(), signer_config)
        .expect("load signer");
    let identity_value = signer
        .sign(matching_claims("+15551234567", "+15559876543"))
        .await
        .expect("sign");
    Identity::with_params(
        identity_value.jwt,
        Some(identity_value.info),
        Some(identity_value.alg),
        identity_value.ppt,
    )
}

#[tokio::test]
async fn self_signed_cert_is_rejected_by_default() {
    // A correctly signed PASSporT whose cert is self-signed (trusted by
    // nobody): the default configuration must not report it valid, and
    // must not fetch the attacker-chosen cert URL either.
    let pair = TestCertPair::generate();
    let identity = signed_identity(&pair, 0).await;
    let stub = StubResolver::new(pair.cert_der.clone());
    let fetches = stub.fetches.clone();
    let verifier = ShakenVerifier::new(Arc::new(stub), ShakenVerifierConfig::default());
    let request = build_invite("+15551234567", "+15559876543");
    let outcome = verifier
        .verify(&Bytes::from_static(b"INVITE\r\n\r\n"), &identity, &request)
        .await;
    assert!(
        matches!(outcome, VerificationOutcome::BadChain { .. }),
        "expected BadChain by default, got {:?}",
        outcome
    );
    assert!(!outcome.is_valid());
    assert_eq!(
        fetches.load(Ordering::SeqCst),
        0,
        "no fetch without anchors"
    );

    // The same PASSporT verifies only with the explicit opt-in.
    let stub = StubResolver::new(pair.cert_der);
    let fetches = stub.fetches.clone();
    let verifier = ShakenVerifier::new(Arc::new(stub), self_signed_test_config());
    let outcome = verifier
        .verify(&Bytes::from_static(b"INVITE\r\n\r\n"), &identity, &request)
        .await;
    assert!(
        outcome.is_valid(),
        "expected Valid with opt-in, got {:?}",
        outcome
    );
    assert_eq!(fetches.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn stale_passport_is_rejected_before_any_fetch() {
    let pair = TestCertPair::generate();
    let identity = signed_identity(&pair, -300).await;
    let stub = StubResolver::new(pair.cert_der);
    let fetches = stub.fetches.clone();
    let verifier = ShakenVerifier::new(Arc::new(stub), self_signed_test_config());
    let request = build_invite("+15551234567", "+15559876543");
    let outcome = verifier
        .verify(&Bytes::from_static(b"INVITE\r\n\r\n"), &identity, &request)
        .await;
    assert!(
        matches!(outcome, VerificationOutcome::Stale { .. }),
        "expected Stale, got {:?}",
        outcome
    );
    assert_eq!(
        fetches.load(Ordering::SeqCst),
        0,
        "stale PASSporT must not fetch"
    );
}

#[tokio::test]
async fn claim_mismatch_is_rejected_before_any_fetch() {
    let pair = TestCertPair::generate();
    let identity = signed_identity(&pair, 0).await;
    let stub = StubResolver::new(pair.cert_der);
    let fetches = stub.fetches.clone();
    let verifier = ShakenVerifier::new(Arc::new(stub), self_signed_test_config());
    let request = build_invite("+15559999999", "+15559876543");
    let outcome = verifier
        .verify(&Bytes::from_static(b"INVITE\r\n\r\n"), &identity, &request)
        .await;
    assert!(
        matches!(
            outcome,
            VerificationOutcome::ClaimMismatch { field: "orig" }
        ),
        "expected ClaimMismatch, got {:?}",
        outcome
    );
    assert_eq!(
        fetches.load(Ordering::SeqCst),
        0,
        "mismatched PASSporT must not fetch"
    );
}

#[tokio::test]
async fn extreme_iat_does_not_panic() {
    // iat = i64::MIN used to overflow `now - iat` in debug builds.
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    let header = URL_SAFE_NO_PAD
        .encode(br#"{"alg":"ES256","typ":"passport","ppt":"shaken","x5u":"https://cert.test.example/p.cer"}"#);
    let payload = URL_SAFE_NO_PAD.encode(
        format!(
            r#"{{"iat":{},"orig":{{"tn":"+15551234567"}},"dest":{{"tn":["+15559876543"]}},"attest":"A"}}"#,
            i64::MIN
        )
        .as_bytes(),
    );
    let identity = Identity::with_params(
        format!("{}.{}.AAAA", header, payload),
        Some(CERT_URL.to_string()),
        Some("ES256".to_string()),
        Some("shaken".to_string()),
    );
    let stub = StubResolver::new(Vec::new());
    let fetches = stub.fetches.clone();
    let verifier = ShakenVerifier::new(Arc::new(stub), self_signed_test_config());
    let request = build_invite("+15551234567", "+15559876543");
    let outcome = verifier
        .verify(&Bytes::from_static(b"INVITE\r\n\r\n"), &identity, &request)
        .await;
    assert!(
        matches!(outcome, VerificationOutcome::Stale { .. }),
        "expected Stale, got {:?}",
        outcome
    );
    assert_eq!(fetches.load(Ordering::SeqCst), 0);
}

/// A different certificate URL from `CERT_URL`, for the `info=` / `x5u`
/// agreement tests.
const OTHER_CERT_URL: &str = "https://other.test.example/p.cer";

/// Sign a fresh PASSporT for the standard test TNs by hand, with the
/// given JWS protected header, so a test can control `x5u` directly.
/// The key is the one generated for `pair` at run time.
fn hand_signed_jwt(pair: &TestCertPair, header_json: &str) -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    let iat = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let payload = format!(
        r#"{{"iat":{},"orig":{{"tn":"+15551234567"}},"dest":{{"tn":["+15559876543"]}},"attest":"A","origid":"{}"}}"#,
        iat,
        uuid::Uuid::new_v4()
    );
    let signing_input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header_json.as_bytes()),
        URL_SAFE_NO_PAD.encode(payload.as_bytes())
    );
    let key =
        jsonwebtoken::EncodingKey::from_ec_pem(pair.private_key_pem.as_bytes()).expect("test key");
    let signature = jsonwebtoken::crypto::sign(
        signing_input.as_bytes(),
        &key,
        jsonwebtoken::Algorithm::ES256,
    )
    .expect("sign");
    format!("{}.{}", signing_input, signature)
}

fn identity_with_info(jwt: String, info: &str) -> Identity {
    Identity::with_params(
        jwt,
        Some(info.to_string()),
        Some("ES256".to_string()),
        Some("shaken".to_string()),
    )
}

async fn verify_with(verifier: &ShakenVerifier, identity: &Identity) -> VerificationOutcome {
    let request = build_invite("+15551234567", "+15559876543");
    verifier
        .verify(&Bytes::from_static(b"INVITE\r\n\r\n"), identity, &request)
        .await
}

#[tokio::test]
async fn x5u_matching_info_verifies() {
    let pair = TestCertPair::generate();
    let header = format!(
        r#"{{"alg":"ES256","typ":"passport","ppt":"shaken","x5u":"{}"}}"#,
        CERT_URL
    );
    let identity = identity_with_info(hand_signed_jwt(&pair, &header), CERT_URL);
    let stub = StubResolver::new(pair.cert_der);
    let urls = stub.urls.clone();
    let verifier = ShakenVerifier::new(Arc::new(stub), self_signed_test_config());

    let outcome = verify_with(&verifier, &identity).await;
    assert!(outcome.is_valid(), "expected Valid, got {:?}", outcome);
    assert_eq!(*urls.lock().unwrap(), vec![CERT_URL.to_string()]);
}

#[tokio::test]
async fn x5u_differing_from_info_is_bad_info_before_any_fetch() {
    // Correctly signed PASSporT (x5u = CERT_URL), but the Identity
    // header's info= names a different certificate URL.
    let pair = TestCertPair::generate();
    let mut identity = signed_identity(&pair, 0).await;
    identity.info = Some(OTHER_CERT_URL.to_string());
    let stub = StubResolver::new(pair.cert_der);
    let fetches = stub.fetches.clone();
    let verifier = ShakenVerifier::new(Arc::new(stub), self_signed_test_config());

    let outcome = verify_with(&verifier, &identity).await;
    assert!(
        matches!(outcome, VerificationOutcome::BadInfo { ref reason } if reason.contains("x5u")),
        "expected BadInfo naming x5u, got {:?}",
        outcome
    );
    assert_eq!(outcome.reject_status(), Some(436));
    assert_eq!(
        fetches.load(Ordering::SeqCst),
        0,
        "x5u/info= mismatch must not fetch"
    );
}

#[tokio::test]
async fn x5u_differing_only_in_case_is_bad_info() {
    // RFC 8224 §4.1 uses simple string comparison (RFC 3986 §6.2.1).
    let pair = TestCertPair::generate();
    let header = r#"{"alg":"ES256","typ":"passport","ppt":"shaken","x5u":"https://CERT.test.example/p.cer"}"#;
    let identity = identity_with_info(hand_signed_jwt(&pair, header), CERT_URL);
    let verifier = ShakenVerifier::new(
        Arc::new(StubResolver::new(pair.cert_der)),
        self_signed_test_config(),
    );

    let outcome = verify_with(&verifier, &identity).await;
    assert!(
        matches!(outcome, VerificationOutcome::BadInfo { .. }),
        "expected BadInfo, got {:?}",
        outcome
    );
}

#[tokio::test]
async fn missing_x5u_is_bad_info_before_any_fetch() {
    let pair = TestCertPair::generate();
    let header = r#"{"alg":"ES256","typ":"passport","ppt":"shaken"}"#;
    let identity = identity_with_info(hand_signed_jwt(&pair, header), CERT_URL);
    let stub = StubResolver::new(pair.cert_der);
    let fetches = stub.fetches.clone();
    let verifier = ShakenVerifier::new(Arc::new(stub), self_signed_test_config());

    let outcome = verify_with(&verifier, &identity).await;
    assert!(
        matches!(outcome, VerificationOutcome::BadInfo { ref reason } if reason.contains("x5u")),
        "expected BadInfo naming x5u, got {:?}",
        outcome
    );
    assert_eq!(
        fetches.load(Ordering::SeqCst),
        0,
        "missing x5u must not fetch"
    );
}

#[tokio::test]
async fn x5u_info_mismatch_opt_out_restores_previous_behaviour() {
    let pair = TestCertPair::generate();

    // x5u differs from info=: verifies, and the certificate is fetched
    // from info=, as before the check existed.
    let mut mismatched = signed_identity(&pair, 0).await;
    mismatched.info = Some(OTHER_CERT_URL.to_string());
    // x5u absent: verifies too.
    let header = r#"{"alg":"ES256","typ":"passport","ppt":"shaken"}"#;
    let no_x5u = identity_with_info(hand_signed_jwt(&pair, header), CERT_URL);

    let stub = StubResolver::new(pair.cert_der);
    let urls = stub.urls.clone();
    let verifier = ShakenVerifier::new(Arc::new(stub), self_signed_test_config())
        .danger_allow_x5u_info_mismatch(true);

    let outcome = verify_with(&verifier, &mismatched).await;
    assert!(outcome.is_valid(), "expected Valid, got {:?}", outcome);
    let outcome = verify_with(&verifier, &no_x5u).await;
    assert!(outcome.is_valid(), "expected Valid, got {:?}", outcome);
    assert_eq!(
        *urls.lock().unwrap(),
        vec![OTHER_CERT_URL.to_string(), CERT_URL.to_string()],
        "the certificate is fetched from info="
    );

    // Passing false keeps the check on.
    let verifier = ShakenVerifier::new(
        Arc::new(StubResolver::new(Vec::new())),
        self_signed_test_config(),
    )
    .danger_allow_x5u_info_mismatch(false);
    let outcome = verify_with(&verifier, &mismatched).await;
    assert!(
        matches!(outcome, VerificationOutcome::BadInfo { .. }),
        "expected BadInfo, got {:?}",
        outcome
    );
}
