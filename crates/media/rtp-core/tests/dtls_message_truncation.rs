//! Truncated and malformed input guards for the in-house DTLS wire parsers.
//!
//! Every parser under `rvoip_rtp_core::dtls` must return `Err` on bad input,
//! never panic. For each message type these tests build a valid message, then
//! feed every prefix of it, and every single-byte overwrite of it, back
//! through the parser. Any read that happens before its length check shows up
//! here as a panic.

use std::panic::{catch_unwind, AssertUnwindSafe};

use bytes::Bytes;
use rvoip_rtp_core::dtls::alert::{Alert, AlertDescription, AlertLevel};
use rvoip_rtp_core::dtls::message::extension::{
    Extension, SrtpProtectionProfile, UseSrtpExtension,
};
use rvoip_rtp_core::dtls::message::handshake::{
    ClientHello, ClientKeyExchange, Finished, HandshakeHeader, HandshakeMessage, HandshakeType,
    HelloVerifyRequest, ServerHello, ServerKeyExchange,
};
use rvoip_rtp_core::dtls::record::{ContentType, Record, RecordHeader};
use rvoip_rtp_core::dtls::DtlsVersion;

/// The first byte is the handshake type, the rest is the message body: a
/// ClientHello that ends right after an empty cipher-suite list. It used to
/// panic with "advance out of bounds" when the compression-method length was
/// read past the end of the buffer.
const TRUNCATED_CLIENT_HELLO: &[u8] =
    include_bytes!("fixtures/dtls/clienthello_ends_after_cipher_suites.bin");

/// Run `parse` on `input`, failing the test with the input length and bytes
/// if it panics.
fn assert_no_panic<T, E>(what: &str, input: &[u8], parse: impl Fn(&[u8]) -> Result<T, E>) {
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        let _ = parse(input);
    }));
    assert!(
        outcome.is_ok(),
        "{what} panicked on {} bytes: {input:02x?}",
        input.len()
    );
}

/// Feed every strict prefix of `full` to `parse` and require no panic. The
/// full message must parse.
fn check_prefixes<T, E: std::fmt::Debug>(
    what: &str,
    full: &[u8],
    parse: impl Fn(&[u8]) -> Result<T, E>,
) {
    if let Err(error) = parse(full) {
        panic!("{what}: the complete message must parse, got {error:?}");
    }
    for len in 0..full.len() {
        assert_no_panic(what, &full[..len], &parse);
    }
}

/// Overwrite each byte of `full` with 0x00 and with 0xff in turn, so every
/// length field is both under- and over-claimed, and require no panic.
fn check_overwrites<T, E>(what: &str, full: &[u8], parse: impl Fn(&[u8]) -> Result<T, E>) {
    for index in 0..full.len() {
        for value in [0x00, 0xff] {
            let mut mutated = full.to_vec();
            mutated[index] = value;
            assert_no_panic(what, &mutated, &parse);
            for len in 0..mutated.len() {
                assert_no_panic(what, &mutated[..len], &parse);
            }
        }
    }
}

/// Run both checks through the message's own parser and through the
/// `HandshakeMessage::parse` dispatcher the connection uses.
fn check_handshake_body<T, E: std::fmt::Debug>(
    what: &str,
    msg_type: HandshakeType,
    full: &[u8],
    parse: impl Fn(&[u8]) -> Result<T, E>,
) {
    check_prefixes(what, full, &parse);
    check_overwrites(what, full, &parse);
    let dispatch = |data: &[u8]| HandshakeMessage::parse(msg_type, data);
    check_prefixes(what, full, dispatch);
    check_overwrites(what, full, dispatch);
}

fn use_srtp_with_mki() -> UseSrtpExtension {
    UseSrtpExtension::new(
        vec![
            SrtpProtectionProfile::Aes128CmSha1_80,
            SrtpProtectionProfile::Aes128CmSha1_32,
        ],
        Bytes::from_static(&[0xa1, 0xa2, 0xa3]),
    )
}

fn extensions() -> Vec<Extension> {
    vec![
        Extension::UseSrtp(use_srtp_with_mki()),
        Extension::Unknown {
            typ: 0xff01,
            data: Bytes::from_static(&[0x00]),
        },
    ]
}

fn client_hello_bytes() -> Bytes {
    ClientHello::new(
        DtlsVersion::Dtls12,
        Bytes::from_static(&[0x51; 4]),
        Bytes::from_static(&[0xc0; 8]),
        vec![0xc02b, 0xc02f, 0x002f],
        vec![0],
        extensions(),
    )
    .serialize()
    .unwrap()
}

fn server_hello_bytes() -> Bytes {
    ServerHello::new(
        DtlsVersion::Dtls12,
        Bytes::from_static(&[0x52; 4]),
        0xc02b,
        0,
        vec![Extension::UseSrtp(UseSrtpExtension::with_profiles(vec![
            SrtpProtectionProfile::Aes128CmSha1_80,
        ]))],
    )
    .serialize()
    .unwrap()
}

#[test]
fn crash_fixture_is_rejected_by_the_client_hello_parser() {
    let (msg_type, body) = TRUNCATED_CLIENT_HELLO.split_first().unwrap();
    assert_eq!(HandshakeType::from(*msg_type), HandshakeType::ClientHello);
    assert!(ClientHello::parse(body).is_err());
}

#[test]
fn crash_fixture_is_rejected_by_the_handshake_dispatcher() {
    // The same parse calls, in the same order, that first exposed the panic.
    let data = TRUNCATED_CLIENT_HELLO;
    let _ = HandshakeHeader::parse(data);
    assert!(HandshakeMessage::parse(HandshakeType::from(data[0]), &data[1..]).is_err());
    let _ = Extension::parse(data);
    let _ = UseSrtpExtension::parse(data);
    let _ = Alert::parse(data);
}

#[test]
fn client_hello_with_one_byte_after_compression_methods_is_err() {
    // Version, random, empty session id, empty cookie, one suite, one
    // compression method, then a single byte where a two-byte extensions
    // length belongs.
    let mut body = vec![0xfe, 0xfd];
    body.extend_from_slice(&[0u8; 32]);
    body.extend_from_slice(&[0, 0, 0, 2, 0xc0, 0x2b, 1, 0]);
    assert!(ClientHello::parse(&body).is_ok());
    body.push(0x00);
    assert!(ClientHello::parse(&body).is_err());
}

#[test]
fn server_hello_with_one_byte_after_compression_method_is_err() {
    let mut body = vec![0xfe, 0xfd];
    body.extend_from_slice(&[0u8; 32]);
    body.extend_from_slice(&[0, 0xc0, 0x2b, 0]);
    assert!(ServerHello::parse(&body).is_ok());
    body.push(0x00);
    assert!(ServerHello::parse(&body).is_err());
}

#[test]
fn extension_that_overruns_its_block_is_err() {
    // The extensions block claims 4 bytes, but the extension inside claims
    // 2 bytes of data on top of its 4-byte header.
    let mut body = vec![0xfe, 0xfd];
    body.extend_from_slice(&[0u8; 32]);
    body.extend_from_slice(&[0, 0xc0, 0x2b, 0]);
    body.extend_from_slice(&[0, 4, 0xbe, 0xef, 0, 2]);
    assert!(ServerHello::parse(&body).is_err());
    // The extension's data must not be taken from bytes past the block.
    body.extend_from_slice(&[0xaa, 0xbb]);
    assert!(ServerHello::parse(&body).is_err());
}

#[test]
fn server_key_exchange_with_truncated_signature_is_err() {
    let full = ServerKeyExchange::new_ecdhe_with_signature(
        Bytes::from_static(&[0x04; 65]),
        0x0403,
        Bytes::from_static(&[0x30; 70]),
    )
    .serialize()
    .unwrap();
    let parsed = ServerKeyExchange::parse(&full).unwrap();
    assert_eq!(parsed.signature.as_deref(), Some(&[0x30; 70][..]));
    // Without the signature at all is still accepted.
    assert!(ServerKeyExchange::parse(&full[..4 + 65]).is_ok());
    // Anything between "no signature" and "the whole signature" is not.
    for len in 4 + 65 + 1..full.len() {
        assert!(
            ServerKeyExchange::parse(&full[..len]).is_err(),
            "{len}-byte ServerKeyExchange must be rejected"
        );
    }
}

#[test]
fn client_hello_prefixes_and_overwrites() {
    check_handshake_body(
        "ClientHello",
        HandshakeType::ClientHello,
        &client_hello_bytes(),
        ClientHello::parse,
    );
}

#[test]
fn server_hello_prefixes_and_overwrites() {
    check_handshake_body(
        "ServerHello",
        HandshakeType::ServerHello,
        &server_hello_bytes(),
        ServerHello::parse,
    );
}

#[test]
fn hello_verify_request_prefixes_and_overwrites() {
    let full = HelloVerifyRequest::new(DtlsVersion::Dtls12, Bytes::from_static(&[0xc0; 20]))
        .serialize()
        .unwrap();
    check_handshake_body(
        "HelloVerifyRequest",
        HandshakeType::HelloVerifyRequest,
        &full,
        HelloVerifyRequest::parse,
    );
}

#[test]
fn server_key_exchange_prefixes_and_overwrites() {
    for full in [
        ServerKeyExchange::new_ecdhe(Bytes::from_static(&[0x04; 65]))
            .serialize()
            .unwrap(),
        ServerKeyExchange::new_ecdhe_with_signature(
            Bytes::from_static(&[0x04; 65]),
            0x0403,
            Bytes::from_static(&[0x30; 70]),
        )
        .serialize()
        .unwrap(),
    ] {
        check_handshake_body(
            "ServerKeyExchange",
            HandshakeType::ServerKeyExchange,
            &full,
            ServerKeyExchange::parse,
        );
    }
}

#[test]
fn client_key_exchange_prefixes_and_overwrites() {
    let full = ClientKeyExchange::new_ecdhe(Bytes::from_static(&[0x04; 65]))
        .serialize()
        .unwrap();
    check_handshake_body(
        "ClientKeyExchange",
        HandshakeType::ClientKeyExchange,
        &full,
        ClientKeyExchange::parse,
    );
}

#[test]
fn finished_prefixes_and_overwrites() {
    let full = Finished::new(Bytes::from_static(&[0xf1; 12]))
        .serialize()
        .unwrap();
    check_handshake_body("Finished", HandshakeType::Finished, &full, Finished::parse);
}

#[test]
fn unimplemented_handshake_types_are_errors() {
    for msg_type in [
        HandshakeType::HelloRequest,
        HandshakeType::Certificate,
        HandshakeType::CertificateRequest,
        HandshakeType::ServerHelloDone,
        HandshakeType::CertificateVerify,
        HandshakeType::Invalid,
    ] {
        let full = client_hello_bytes();
        for len in 0..=full.len() {
            assert_no_panic("HandshakeMessage::parse", &full[..len], |data| {
                HandshakeMessage::parse(msg_type, data)
            });
        }
    }
}

#[test]
fn handshake_header_prefixes_and_overwrites() {
    let full = HandshakeHeader::new(HandshakeType::ClientHello, 0x012345, 7, 0x000010, 0x000020)
        .serialize()
        .unwrap();
    check_prefixes("HandshakeHeader", &full, HandshakeHeader::parse);
    check_overwrites("HandshakeHeader", &full, HandshakeHeader::parse);
    for len in 0..full.len() {
        assert!(HandshakeHeader::parse(&full[..len]).is_err());
    }
}

#[test]
fn extension_prefixes_and_overwrites() {
    for extension in extensions() {
        let full = extension.serialize().unwrap();
        check_prefixes("Extension", &full, Extension::parse);
        check_overwrites("Extension", &full, Extension::parse);
    }
}

#[test]
fn use_srtp_prefixes_and_overwrites() {
    let full = use_srtp_with_mki().serialize().unwrap();
    check_prefixes("UseSrtpExtension", &full, UseSrtpExtension::parse);
    check_overwrites("UseSrtpExtension", &full, UseSrtpExtension::parse);
    for len in 0..full.len() {
        assert!(UseSrtpExtension::parse(&full[..len]).is_err());
    }
}

#[test]
fn alert_prefixes_and_overwrites() {
    let full = Alert::new(AlertLevel::Fatal, AlertDescription::DecodeError)
        .serialize()
        .unwrap();
    check_prefixes("Alert", &full, Alert::parse);
    check_overwrites("Alert", &full, Alert::parse);
}

#[test]
fn record_prefixes_and_overwrites() {
    let full = Record::new(
        ContentType::Handshake,
        DtlsVersion::Dtls12,
        1,
        0x0000_0102_0304,
        client_hello_bytes(),
    )
    .serialize()
    .unwrap();
    check_prefixes("RecordHeader", &full, RecordHeader::parse);
    check_prefixes("Record", &full, Record::parse);
    check_prefixes("Record::parse_multiple", &full, Record::parse_multiple);
    check_overwrites("Record", &full[..13 + 8], Record::parse);
    check_overwrites(
        "Record::parse_multiple",
        &full[..13 + 8],
        Record::parse_multiple,
    );
    for len in 0..full.len() {
        assert!(Record::parse(&full[..len]).is_err());
    }
}
