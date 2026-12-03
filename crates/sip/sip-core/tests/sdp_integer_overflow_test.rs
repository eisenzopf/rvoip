//! Regression tests: SDP integers that do not fit their target type must
//! never panic and never be stored wrapped. The workspace release profile
//! uses `panic = "abort"`, so a panic in the SDP parser would end the process.
//!
//! For `r=` lines, strict parsing rejects the body and lenient parsing (the
//! default, used by `SdpSession::from_str`) drops the line and keeps the rest.
//!
//! `fixtures/sdp-r-overflow.bin` is the input that used to panic, kept byte
//! for byte: an `r=` line whose repeat interval does not fit in u64.

#![cfg(feature = "sdp")]

use std::str::FromStr;

use bytes::Bytes;
use rvoip_sip_core::sdp::attributes::parse_scalability_mode;
use rvoip_sip_core::sdp::parser::time_parser::parse_time_with_unit;
use rvoip_sip_core::sdp::{parse_sdp, parse_sdp_strict, parse_sdp_with_mode, SdpParseMode};
use rvoip_sip_core::types::sdp::SdpSession;

const OVERFLOWING: &str = "99999999999999999999999";

const OVERFLOW_FIXTURE: &[u8] = include_bytes!("fixtures/sdp-r-overflow.bin");

const SESSION_HEAD: &str = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n";

fn sdp_with_repeat(repeat_line: &str) -> Bytes {
    Bytes::from(format!(
        "v=0\r\n\
         o=- 1 1 IN IP4 192.0.2.1\r\n\
         s=-\r\n\
         c=IN IP4 192.0.2.1\r\n\
         t=0 0\r\n\
         {repeat_line}\r\n\
         m=audio 49170 RTP/AVP 0\r\n\
         a=rtpmap:0 PCMU/8000\r\n"
    ))
}

/// A complete audio offer with `extra` inserted right after the `t=` line,
/// where `r=` lines belong.
fn offer_with(extra: &str) -> String {
    format!(
        "{SESSION_HEAD}{extra}\r\n\
         c=IN IP4 127.0.0.1\r\n\
         m=audio 18000 RTP/AVP 0\r\n\
         a=rtpmap:0 PCMU/8000\r\n"
    )
}

fn fixture_text() -> &'static str {
    std::str::from_utf8(OVERFLOW_FIXTURE).unwrap()
}

#[test]
fn overflow_fixture_is_intact() {
    assert_eq!(OVERFLOW_FIXTURE.len(), 95);
    assert!(OVERFLOW_FIXTURE.starts_with(b"r="));
    assert!(OVERFLOW_FIXTURE[2..].iter().all(u8::is_ascii_digit));
    assert!(parse_time_with_unit(&fixture_text()[2..]).is_err());
}

#[test]
fn overflow_fixture_alone_is_rejected_by_both_parsers() {
    let bytes = Bytes::from_static(OVERFLOW_FIXTURE);
    assert!(parse_sdp(&bytes).is_err());
    assert!(parse_sdp_strict(&bytes).is_err());
}

/// Asserts lenient parsing accepted `session` with no repeat time stored.
fn assert_repeat_dropped(session: &SdpSession) {
    assert_eq!(session.time_descriptions.len(), 1);
    assert!(session.time_descriptions[0].repeat_times.is_empty());
}

#[test]
fn overflow_fixture_after_session_header_is_dropped_lenient_rejected_strict() {
    // The mandatory session lines followed by the fixture's lines.
    let mut mixed = String::from(SESSION_HEAD);
    for line in fixture_text().lines() {
        mixed.push_str(line);
        mixed.push_str("\r\n");
    }
    let bytes = Bytes::from(mixed);
    assert_repeat_dropped(&parse_sdp(&bytes).unwrap());
    assert!(parse_sdp_strict(&bytes).is_err());
}

#[test]
fn overflow_fixture_in_a_full_offer_is_dropped_by_from_str() {
    // `SdpSession::from_str` is the first step of rvoip-sip's
    // `validate_inbound_sdp_offer` and `negotiate_sdp_as_uas`.
    let session = SdpSession::from_str(&offer_with(fixture_text())).unwrap();
    assert_repeat_dropped(&session);
    assert_eq!(session.media_descriptions.len(), 1);
}

#[test]
fn repeat_interval_overflowing_u64_is_dropped_or_rejected_not_panicking() {
    let sdp = sdp_with_repeat(&format!("r={OVERFLOWING} 1 0"));
    assert_repeat_dropped(&parse_sdp(&sdp).unwrap());
    assert!(parse_sdp_strict(&sdp).is_err());

    let offer = offer_with(&format!("r={OVERFLOWING} 1 0"));
    assert_repeat_dropped(&SdpSession::from_str(&offer).unwrap());
    assert_repeat_dropped(&parse_sdp(&Bytes::from(offer.clone())).unwrap());
    assert!(parse_sdp_strict(&Bytes::from(offer)).is_err());
}

#[test]
fn repeat_fields_overflowing_u64_never_panic() {
    for line in [
        format!("r={OVERFLOWING} 1 0"),
        format!("r=7d {OVERFLOWING} 0"),
        format!("r=7d 1h {OVERFLOWING}"),
        format!("r={OVERFLOWING}d 1 0"),
        // Fits in u64 but overflows once multiplied by the unit.
        format!("r={}d 1 0", u64::MAX / 2),
    ] {
        let sdp = sdp_with_repeat(&line);
        for mode in [SdpParseMode::Strict, SdpParseMode::Lenient] {
            let _ = parse_sdp_with_mode(&sdp, mode);
        }
    }
}

#[test]
fn overflow_in_any_repeat_field_or_unit_is_never_stored() {
    for line in [
        format!("r={OVERFLOWING}d 1h 0"),
        format!("r=7d {OVERFLOWING} 0"),
        format!("r=7d {OVERFLOWING}h 0"),
        format!("r=7d 1h 0 {OVERFLOWING}"),
        format!("r=7d 1h 0 {OVERFLOWING}m"),
        format!("r={}d 1 0", u64::MAX / 2),
    ] {
        assert!(
            parse_sdp_strict(&sdp_with_repeat(&line)).is_err(),
            "{line} was accepted in strict mode"
        );
        assert_repeat_dropped(&parse_sdp(&sdp_with_repeat(&line)).unwrap());
        assert_repeat_dropped(&SdpSession::from_str(&offer_with(&line)).unwrap());
    }
}

#[test]
fn ordinary_repeat_lines_still_parse() {
    let session = SdpSession::from_str(&offer_with("r=604800 3600 0 90000")).unwrap();
    let repeat = &session.time_descriptions[0].repeat_times[0];
    assert_eq!(repeat.repeat_interval, 604_800);
    assert_eq!(repeat.active_duration, 3_600);
    assert_eq!(repeat.offsets, vec![0, 90_000]);

    // u64::MAX is the largest value that fits.
    let session = SdpSession::from_str(&offer_with("r=18446744073709551615 1 0")).unwrap();
    assert_eq!(
        session.time_descriptions[0].repeat_times[0].repeat_interval,
        u64::MAX
    );
}

#[test]
fn time_with_unit_overflow_is_an_error() {
    assert!(parse_time_with_unit(OVERFLOWING).is_err());
    assert!(parse_time_with_unit(&format!("{OVERFLOWING}d")).is_err());
    assert_eq!(parse_time_with_unit("30").unwrap(), 30);
}

#[test]
fn scalability_mode_overflowing_layer_counts_are_errors() {
    assert!(parse_scalability_mode(&format!("L{OVERFLOWING}")).is_err());
    assert!(parse_scalability_mode(&format!("L{OVERFLOWING}T1")).is_err());
    assert!(parse_scalability_mode(&format!("L1T{OVERFLOWING}")).is_err());
    let (_, spatial, temporal, _) = parse_scalability_mode("L2T3").unwrap();
    assert_eq!((spatial, temporal), (Some(2), Some(3)));
}
