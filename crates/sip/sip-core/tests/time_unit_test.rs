use rvoip_sip_core::sdp::parser::time_parser::{parse_repeat_time_line, parse_time_with_unit};

/// RFC 8866 §5.10 typed time: d = 86400 s, h = 3600 s, m = 60 s, s = 1 s.
#[test]
fn test_time_unit_conversion() {
    assert_eq!(parse_time_with_unit("30").unwrap(), 30);
    assert_eq!(parse_time_with_unit("30s").unwrap(), 30);
    assert_eq!(parse_time_with_unit("5m").unwrap(), 300);
    assert_eq!(parse_time_with_unit("2h").unwrap(), 7_200);
    assert_eq!(parse_time_with_unit("1d").unwrap(), 86_400);
}

#[test]
fn test_repeat_time_units_are_seconds() {
    let repeat = parse_repeat_time_line("r=7d 1h 0 25h").unwrap();
    assert_eq!(repeat.repeat_interval, 604_800);
    assert_eq!(repeat.active_duration, 3_600);
    assert_eq!(repeat.offsets, vec![0, 90_000]);
}

#[test]
fn test_time_unit_overflow_is_rejected() {
    assert!(parse_time_with_unit(&format!("{}d", u64::MAX / 86_400 + 1)).is_err());
    assert!(parse_time_with_unit(&format!("{}m", u64::MAX)).is_err());
}
