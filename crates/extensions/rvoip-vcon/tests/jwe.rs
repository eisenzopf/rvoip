#![cfg(feature = "jwe")]

use std::collections::HashMap;

use aws_lc_rs::agreement::{PrivateKey, ECDH_P256};
use base64::Engine as _;
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey};
use rvoip_vcon::{
    decrypt_jwe_slice, decrypt_jwe_with, encrypt_jwe, sign_jws, verify_jws, CertificateReference,
    EncryptedVcon, JweAlgorithm, JweDecryptionKey, JweEncryption, JweEncryptionKey, JweError,
    JweLimits, Party, SignedVcon, VconBuilder,
};
use serde_json::Value;

const RSA_PRIVATE_KEY: &[u8] = include_bytes!("fixtures/jws-rs256-private-key.txt");
const RSA_PUBLIC_KEY: &[u8] = include_bytes!("fixtures/jws-rs256-public-key.txt");
const SECRET_NAME: &str = "Alice Plaintext-Canary";
const A256KW_KEY: [u8; 32] = [0x42; 32];
const P256_SCALAR: [u8; 32] = [0x17; 32];

fn pem_to_der(pem: &[u8]) -> Vec<u8> {
    let body: String = std::str::from_utf8(pem)
        .unwrap()
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    base64::engine::general_purpose::STANDARD
        .decode(body)
        .unwrap()
}

fn signed_vcon() -> SignedVcon {
    let vcon = VconBuilder::new()
        .with_party(Party {
            name: Some(SECRET_NAME.into()),
            ..Party::default()
        })
        .build_validated()
        .unwrap();
    sign_jws(
        &vcon,
        &EncodingKey::from_rsa_pem(RSA_PRIVATE_KEY).unwrap(),
        Algorithm::RS256,
        CertificateReference::X5u("https://keys.example/signer.pem".into()),
    )
    .unwrap()
}

fn p256_public() -> Vec<u8> {
    PrivateKey::from_private_key(&ECDH_P256, &P256_SCALAR)
        .unwrap()
        .compute_public_key()
        .unwrap()
        .as_ref()
        .to_vec()
}

fn encryption_key(algorithm: JweAlgorithm, encryption: JweEncryption) -> JweEncryptionKey {
    match algorithm {
        JweAlgorithm::RsaOaep | JweAlgorithm::RsaOaep256 => {
            JweEncryptionKey::rsa_oaep(algorithm, &pem_to_der(RSA_PUBLIC_KEY)).unwrap()
        }
        JweAlgorithm::A256Kw => JweEncryptionKey::a256kw(A256KW_KEY),
        JweAlgorithm::EcdhEsA256Kw => {
            JweEncryptionKey::ecdh_es_a256kw_p256(&p256_public()).unwrap()
        }
        JweAlgorithm::Direct => JweEncryptionKey::direct(vec![0x24; encryption.key_len()]),
        _ => unreachable!(),
    }
}

fn decryption_key(algorithm: JweAlgorithm, encryption: JweEncryption) -> JweDecryptionKey {
    match algorithm {
        JweAlgorithm::RsaOaep | JweAlgorithm::RsaOaep256 => {
            JweDecryptionKey::rsa_oaep(algorithm, &pem_to_der(RSA_PRIVATE_KEY)).unwrap()
        }
        JweAlgorithm::A256Kw => JweDecryptionKey::a256kw(A256KW_KEY),
        JweAlgorithm::EcdhEsA256Kw => JweDecryptionKey::ecdh_es_a256kw_p256(&P256_SCALAR).unwrap(),
        JweAlgorithm::Direct => JweDecryptionKey::direct(vec![0x24; encryption.key_len()]),
        _ => unreachable!(),
    }
}

const ALGORITHMS: [JweAlgorithm; 5] = [
    JweAlgorithm::RsaOaep,
    JweAlgorithm::RsaOaep256,
    JweAlgorithm::A256Kw,
    JweAlgorithm::EcdhEsA256Kw,
    JweAlgorithm::Direct,
];
const ENCRYPTIONS: [JweEncryption; 2] = [JweEncryption::A256CbcHs512, JweEncryption::A256Gcm];

fn decrypt(
    encrypted: &EncryptedVcon,
    algorithm: JweAlgorithm,
    encryption: JweEncryption,
) -> Result<SignedVcon, JweError> {
    decrypt_jwe_with(encrypted, &JweLimits::default(), |_| {
        Some(decryption_key(algorithm, encryption))
    })
}

fn to_value(encrypted: &EncryptedVcon) -> Value {
    serde_json::to_value(encrypted).unwrap()
}

fn from_value(value: Value) -> EncryptedVcon {
    serde_json::from_value(value).unwrap()
}

#[test]
fn every_algorithm_pair_round_trips_and_the_signature_still_verifies() {
    let signed = signed_vcon();
    for algorithm in ALGORITHMS {
        for encryption in ENCRYPTIONS {
            let encrypted =
                encrypt_jwe(&signed, &encryption_key(algorithm, encryption), encryption).unwrap();
            let serialized = serde_json::to_vec(&encrypted).unwrap();
            assert!(
                !String::from_utf8_lossy(&serialized).contains("Alice"),
                "{algorithm:?}/{encryption:?} leaked plaintext"
            );
            let decrypted = decrypt_jwe_slice(&serialized, &JweLimits::default(), |info| {
                assert_eq!(info.algorithm, algorithm);
                assert_eq!(info.encryption, encryption);
                Some(decryption_key(algorithm, encryption))
            })
            .unwrap_or_else(|error| panic!("{algorithm:?}/{encryption:?}: {error}"));
            assert_eq!(decrypted, signed);
            let vcon = verify_jws(
                &decrypted,
                &DecodingKey::from_rsa_pem(RSA_PUBLIC_KEY).unwrap(),
                Algorithm::RS256,
            )
            .unwrap();
            assert_eq!(vcon.parties[0].name.as_deref(), Some(SECRET_NAME));
        }
    }
}

#[test]
fn output_uses_the_draft_general_json_shape() {
    let signed = signed_vcon();
    let encrypted = encrypt_jwe(
        &signed,
        &encryption_key(JweAlgorithm::RsaOaep, JweEncryption::A256CbcHs512).with_key_id("k1"),
        JweEncryption::A256CbcHs512,
    )
    .unwrap();
    let json = to_value(&encrypted);
    assert!(json.get("protected").is_none());
    assert_eq!(json["unprotected"]["cty"], "application/vcon");
    assert_eq!(json["unprotected"]["enc"], "A256CBC-HS512");
    let vcon = verify_jws(
        &signed,
        &DecodingKey::from_rsa_pem(RSA_PUBLIC_KEY).unwrap(),
        Algorithm::RS256,
    )
    .unwrap();
    assert_eq!(json["unprotected"]["uuid"], vcon.uuid.to_string());
    let recipients = json["recipients"].as_array().unwrap();
    assert_eq!(recipients.len(), 1);
    assert_eq!(recipients[0]["header"]["alg"], "RSA-OAEP");
    assert_eq!(recipients[0]["header"]["kid"], "k1");
    for member in ["iv", "ciphertext", "tag"] {
        assert!(json[member].is_string(), "{member}");
    }
}

#[test]
fn resolver_selects_keys_by_kid_for_rotation() {
    let signed = signed_vcon();
    let keys: HashMap<&str, [u8; 32]> = [("2026-11", [1u8; 32]), ("2026-12", [2u8; 32])].into();
    let encrypted = encrypt_jwe(
        &signed,
        &JweEncryptionKey::a256kw(keys["2026-12"]).with_key_id("2026-12"),
        JweEncryption::A256Gcm,
    )
    .unwrap();
    let decrypted = decrypt_jwe_with(&encrypted, &JweLimits::default(), |info| {
        info.key_id
            .and_then(|kid| keys.get(kid))
            .map(|key| JweDecryptionKey::a256kw(*key))
    })
    .unwrap();
    assert_eq!(decrypted, signed);

    let refused = decrypt_jwe_with(&encrypted, &JweLimits::default(), |_| None);
    assert!(matches!(refused, Err(JweError::KeyUnavailable)));
}

#[test]
fn wrong_or_mismatched_keys_are_rejected() {
    let signed = signed_vcon();
    let encrypted = encrypt_jwe(
        &signed,
        &JweEncryptionKey::a256kw(A256KW_KEY),
        JweEncryption::A256CbcHs512,
    )
    .unwrap();
    let wrong = decrypt_jwe_with(&encrypted, &JweLimits::default(), |_| {
        Some(JweDecryptionKey::a256kw([0x43; 32]))
    });
    assert!(matches!(wrong, Err(JweError::Decryption)));
    let mismatched = decrypt_jwe_with(&encrypted, &JweLimits::default(), |_| {
        Some(JweDecryptionKey::direct(vec![0; 64]))
    });
    assert!(matches!(mismatched, Err(JweError::KeyMismatch)));
    assert!(matches!(
        JweEncryptionKey::rsa_oaep(JweAlgorithm::A256Kw, &pem_to_der(RSA_PUBLIC_KEY)),
        Err(JweError::KeyMismatch)
    ));
    assert!(matches!(
        JweEncryptionKey::ecdh_es_a256kw_p256(&[4u8; 65]),
        Err(JweError::InvalidKey)
    ));
    assert!(matches!(
        encrypt_jwe(
            &signed,
            &JweEncryptionKey::direct(vec![0; 16]),
            JweEncryption::A256Gcm
        ),
        Err(JweError::KeyMismatch)
    ));
}

fn flip(value: &mut Value) {
    let text = value.as_str().unwrap();
    let mut bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(text)
        .unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0x01;
    *value = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(bytes)
        .into();
}

#[test]
fn tampering_is_rejected_for_every_algorithm_pair() {
    let signed = signed_vcon();
    for algorithm in ALGORITHMS {
        for encryption in ENCRYPTIONS {
            let encrypted =
                encrypt_jwe(&signed, &encryption_key(algorithm, encryption), encryption).unwrap();
            let original = to_value(&encrypted);
            let mut tampered: Vec<(&str, Value)> = Vec::new();
            for member in ["iv", "ciphertext", "tag"] {
                let mut json = original.clone();
                flip(&mut json[member]);
                tampered.push((member, json));
            }
            if algorithm != JweAlgorithm::Direct {
                let mut json = original.clone();
                flip(&mut json["recipients"][0]["encrypted_key"]);
                tampered.push(("encrypted_key", json));
            }
            if algorithm == JweAlgorithm::EcdhEsA256Kw {
                let mut json = original.clone();
                flip(&mut json["recipients"][0]["header"]["epk"]["x"]);
                tampered.push(("epk", json));
            }
            let mut json = original.clone();
            json["unprotected"]["uuid"] = uuid::Uuid::new_v4().to_string().into();
            tampered.push(("uuid", json));
            let mut json = original.clone();
            json["aad"] = "AQID".into();
            tampered.push(("aad", json));

            for (what, json) in tampered {
                let result = decrypt(&from_value(json), algorithm, encryption);
                assert!(
                    result.is_err(),
                    "{algorithm:?}/{encryption:?}: tampered {what} accepted"
                );
            }
            assert_eq!(
                decrypt(&from_value(original), algorithm, encryption).unwrap(),
                signed
            );
        }
    }
}

#[test]
fn oversized_input_is_rejected_before_decryption() {
    let signed = signed_vcon();
    let encrypted = encrypt_jwe(
        &signed,
        &JweEncryptionKey::a256kw(A256KW_KEY),
        JweEncryption::A256Gcm,
    )
    .unwrap();
    let serialized = serde_json::to_vec(&encrypted).unwrap();
    let limits = JweLimits::default().with_max_document_bytes(serialized.len() - 1);
    let mut called = false;
    let result = decrypt_jwe_slice(&serialized, &limits, |_| {
        called = true;
        None
    });
    assert!(matches!(result, Err(JweError::TooLarge)));
    let result = decrypt_jwe_with(&encrypted, &limits.with_max_document_bytes(64), |_| {
        called = true;
        None
    });
    assert!(matches!(result, Err(JweError::TooLarge)));
    assert!(!called);
}

#[test]
fn unsupported_or_malformed_structures_are_rejected() {
    let signed = signed_vcon();
    let encrypted = encrypt_jwe(
        &signed,
        &JweEncryptionKey::a256kw(A256KW_KEY),
        JweEncryption::A256Gcm,
    )
    .unwrap();
    let original = to_value(&encrypted);
    let check = |mutate: &dyn Fn(&mut Value), expected: fn(&JweError) -> bool| {
        let mut json = original.clone();
        mutate(&mut json);
        let bytes = serde_json::to_vec(&json).unwrap();
        let result = decrypt_jwe_slice(&bytes, &JweLimits::default(), |_| {
            Some(JweDecryptionKey::a256kw(A256KW_KEY))
        });
        match result {
            Err(error) => assert!(expected(&error), "unexpected error {error:?} for {json}"),
            Ok(_) => panic!("accepted {json}"),
        }
    };
    check(
        &|json| {
            let first = json["recipients"][0].clone();
            json["recipients"].as_array_mut().unwrap().push(first);
        },
        |e| matches!(e, JweError::Unsupported(_)),
    );
    check(&|json| json["recipients"] = Value::Array(Vec::new()), |e| {
        matches!(e, JweError::Malformed(_))
    });
    check(
        &|json| json["unprotected"]["crit"] = serde_json::json!(["exp"]),
        |e| matches!(e, JweError::Unsupported(_)),
    );
    check(&|json| json["unprotected"]["zip"] = "DEF".into(), |e| {
        matches!(e, JweError::Unsupported(_))
    });
    check(
        &|json| json["recipients"][0]["header"]["enc"] = "A256GCM".into(),
        |e| matches!(e, JweError::Malformed(_)),
    );
    check(
        &|json| json["unprotected"]["enc"] = "A128CBC-HS256".into(),
        |e| matches!(e, JweError::Unsupported(_)),
    );
    check(
        &|json| json["recipients"][0]["header"]["alg"] = "RSA1_5".into(),
        |e| matches!(e, JweError::Unsupported(_)),
    );
    check(
        &|json| json["unprotected"]["enc"] = "A256CBC-HS512".into(),
        |e| matches!(e, JweError::Malformed(_)),
    );
    check(&|json| json["unexpected"] = true.into(), |e| {
        matches!(e, JweError::Malformed(_))
    });
    check(
        &|json| json["unprotected"]["cty"] = "application/vcon+gzip".into(),
        |e| matches!(e, JweError::Unsupported(_)),
    );

    assert!(matches!(
        decrypt_jwe_slice(b"{not json", &JweLimits::default(), |_| None),
        Err(JweError::Malformed(_))
    ));
}

#[test]
fn unsigned_plaintext_is_refused() {
    let mut signed = signed_vcon();
    signed.signatures.clear();
    assert!(matches!(
        encrypt_jwe(
            &signed,
            &JweEncryptionKey::a256kw(A256KW_KEY),
            JweEncryption::A256Gcm
        ),
        Err(JweError::InvalidPlaintext)
    ));
}

#[test]
fn diagnostics_are_redacted() {
    let key = JweDecryptionKey::a256kw(A256KW_KEY);
    let debug = format!(
        "{key:?} {:?}",
        JweEncryptionKey::a256kw(A256KW_KEY).with_key_id("kid-canary")
    );
    assert!(!debug.contains("66"), "{debug}");
    assert!(!debug.contains("kid-canary"), "{debug}");

    let signed = signed_vcon();
    let encrypted = encrypt_jwe(
        &signed,
        &JweEncryptionKey::a256kw(A256KW_KEY),
        JweEncryption::A256CbcHs512,
    )
    .unwrap();
    let error = decrypt_jwe_with(&encrypted, &JweLimits::default(), |_| {
        Some(JweDecryptionKey::a256kw([7; 32]))
    })
    .unwrap_err();
    let text = format!("{error} {error:?}");
    assert!(!text.contains("Alice"));
    assert_eq!(error.to_string(), "vcon JWE decryption failed");
}
