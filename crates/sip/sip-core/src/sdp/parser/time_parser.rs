//! Time Description SDP Parser
//!
//! Handles parsing of time-related components in SDP messages according to RFC 8866.
//! This includes:
//!
//! - `t=` timing lines: Specify start and stop times for a session
//! - `r=` repeat lines: Specify repeat intervals for a recurring session
//!
//! ## Time Description Format
//!
//! According to RFC 8866, time is represented using Network Time Protocol (NTP) timestamps,
//! which are 32-bit unsigned values in seconds since 1900-01-01 00:00:00 UTC.
//!
//! A time value of "0" is a special case indicating an unbounded time.
//!
//! ## Typed Time
//!
//! The values on an `r=` line may carry a unit suffix (RFC 8866 §5.10):
//! `d` (days, 86400 s), `h` (hours, 3600 s), `m` (minutes, 60 s) or
//! `s` (seconds). The parser scales them, so every value it returns is in
//! seconds. A value that does not fit in u64 once scaled is a parse error.
//!
//! ## Example
//!
//! ```
//! use bytes::Bytes;
//! use rvoip_sip_core::sdp::parser::parse_sdp;
//! use rvoip_sip_core::sdp::parser::time_parser::parse_time_with_unit;
//!
//! // Parse a time value with and without a unit
//! assert_eq!(parse_time_with_unit("2").unwrap(), 2); // 2 seconds
//! assert_eq!(parse_time_with_unit("5m").unwrap(), 300); // 5 minutes
//!
//! // Example of parsing an SDP with timing information
//! let sdp_str = "\
//! v=0
//! o=alice 123456 789 IN IP4 192.168.1.1
//! s=Session
//! t=0 0
//! ";
//!
//! let session = parse_sdp(&Bytes::from(sdp_str)).unwrap();
//! assert_eq!(session.time_descriptions.len(), 1);
//! assert_eq!(session.time_descriptions[0].start_time, "0");
//! assert_eq!(session.time_descriptions[0].stop_time, "0");
//! ```

use crate::error::{Error, Result};
use crate::types::sdp::{RepeatTime, TimeDescription};
use nom::Parser;
use nom::{
    bytes::complete::tag,
    character::complete::{digit1, one_of, space0, space1},
    combinator::{eof, map_res, opt},
    multi::separated_list1,
    IResult,
};

/// Parse a numeric time value using nom
///
/// This is an internal function that parses a string of digits into a u64 value.
///
/// # Parameters
///
/// * `input` - The input string to parse
///
/// # Returns
///
/// A nom IResult containing the remaining input and the parsed u64 value
fn parse_numeric_time(input: &str) -> IResult<&str, u64> {
    map_res(digit1, |s: &str| s.parse::<u64>()).parse(input)
}

/// Validate that a time field is a valid NTP timestamp or 0
///
/// # Parameters
///
/// * `time_field` - The time field string to validate
/// * `field_name` - Name of the field for error reporting
///
/// # Returns
///
/// * `Ok(u64)` - The parsed time value
/// * `Err` - If the time field is not a valid number
pub fn validate_time_field(time_field: &str, field_name: &str) -> Result<u64> {
    match time_field.parse::<u64>() {
        Ok(time) => Ok(time),
        Err(_) => Err(Error::SdpParsingError(format!(
            "Invalid {} time value: {}",
            field_name, time_field
        ))),
    }
}

/// Parse a time value with unit using nom (internal implementation)
///
/// # Format
///
/// The format is a number followed by an optional single-character unit
/// (RFC 8866 §5.10 typed time):
/// - No unit: seconds (default)
/// - 's': seconds
/// - 'm': minutes (x 60)
/// - 'h': hours (x 3600)
/// - 'd': days (x 86400)
///
/// # Parameters
///
/// * `input` - The input string to parse
///
/// # Returns
///
/// A nom IResult containing the remaining input and the parsed time in
/// seconds. A value that does not fit in u64, before or after scaling, is an
/// error.
fn parse_time_with_unit_nom(input: &str) -> IResult<&str, u64> {
    let too_large = || {
        nom::Err::Error(nom::error::Error::new(
            input,
            nom::error::ErrorKind::TooLarge,
        ))
    };

    // `parse_numeric_time` fails on a digit run only when it does not fit in
    // u64, so that must be an error, never an unwrap: the digits come
    // straight from the wire.
    let (rest, value) = match parse_numeric_time(input) {
        Ok(parsed) => parsed,
        Err(_) if input.starts_with(|c: char| c.is_ascii_digit()) => return Err(too_large()),
        Err(error) => return Err(error),
    };

    // Optional single-character unit. Without one the value is in seconds.
    let (rest, unit) = opt(one_of("dhms")).parse(rest)?;
    let seconds = match unit {
        Some(unit) => {
            let mut buf = [0u8; 4];
            scale_by_unit(value, unit.encode_utf8(&mut buf)).ok_or_else(too_large)?
        }
        None => value,
    };

    Ok((rest, seconds))
}

/// Seconds per SDP typed-time unit (RFC 8866 §5.10), or `None` for anything
/// other than `d`, `h`, `m` or `s`.
fn unit_multiplier(unit: &str) -> Option<u64> {
    match unit {
        "s" => Some(1),
        "m" => Some(60),
        "h" => Some(60 * 60),
        "d" => Some(60 * 60 * 24),
        _ => None,
    }
}

/// Converts `value` in `unit` to seconds. `None` for an unknown unit or a
/// result that does not fit in u64.
fn scale_by_unit(value: u64, unit: &str) -> Option<u64> {
    value.checked_mul(unit_multiplier(unit)?)
}

/// Parse a time value with a unit (e.g., "1d" for 1 day)
///
/// This function parses time expressions with optional units.
///
/// # Format
///
/// The format is a number followed by an optional unit (RFC 8866 §5.10
/// typed time). The result is always in seconds:
/// - No unit: seconds (default)
/// - 's': seconds
/// - 'm': minutes (x 60)
/// - 'h': hours (x 3600)
/// - 'd': days (x 86400)
///
/// # Examples
///
/// ```
/// use rvoip_sip_core::sdp::parser::time_parser::parse_time_with_unit;
///
/// // Parse time values with different units
/// assert_eq!(parse_time_with_unit("30").unwrap(), 30);      // 30 seconds
/// assert_eq!(parse_time_with_unit("30s").unwrap(), 30);     // 30 seconds
/// assert_eq!(parse_time_with_unit("5m").unwrap(), 300);     // 5 minutes
/// assert_eq!(parse_time_with_unit("2h").unwrap(), 7_200);   // 2 hours
/// assert_eq!(parse_time_with_unit("1d").unwrap(), 86_400);  // 1 day
///
/// // Unknown units and values that overflow u64 once scaled are errors.
/// assert!(parse_time_with_unit("1w").is_err());
/// assert!(parse_time_with_unit("18446744073709551615m").is_err());
/// ```
///
/// # Returns
///
/// * `Ok(u64)` - The parsed time value in seconds
/// * `Err` - If the input is invalid or the scaled value does not fit in u64
pub fn parse_time_with_unit(value: &str) -> Result<u64> {
    // Try using the nom parser first; it must consume the whole value.
    if let Ok(("", seconds)) = parse_time_with_unit_nom(value) {
        return Ok(seconds);
    }

    // Manual parsing as fallback
    if value.is_empty() {
        return Err(Error::SdpParsingError("Empty time value".to_string()));
    }

    // Find the position where the numeric part ends
    let mut unit_pos = value.len();
    for (i, c) in value.char_indices() {
        if !c.is_ascii_digit() {
            unit_pos = i;
            break;
        }
    }

    // If we have no unit or if the whole string is numeric, assume seconds
    if unit_pos == value.len() {
        return match value.parse::<u64>() {
            Ok(val) => Ok(val),
            Err(_) => Err(Error::SdpParsingError(format!(
                "Invalid time value: {}",
                value
            ))),
        };
    }

    // Extract the numeric part and unit
    let time_value = match value[..unit_pos].parse::<u64>() {
        Ok(val) => val,
        Err(_) => {
            return Err(Error::SdpParsingError(format!(
                "Invalid time value: {}",
                value
            )))
        }
    };

    let unit = &value[unit_pos..];
    if unit_multiplier(unit).is_none() {
        return Err(Error::SdpParsingError(format!(
            "Invalid time unit: {}",
            unit
        )));
    }

    // Convert to seconds based on unit
    scale_by_unit(time_value, unit)
        .ok_or_else(|| Error::SdpParsingError(format!("Time value out of range: {}", value)))
}

/// Parse a time description using nom (internal implementation)
///
/// # Format
///
/// ```text
/// t=<start-time> <stop-time>
/// ```
///
/// # Parameters
///
/// * `input` - The input string to parse
///
/// # Returns
///
/// A nom IResult containing the remaining input and the parsed TimeDescription
fn parse_time_description_nom(input: &str) -> IResult<&str, TimeDescription> {
    // Format: t=<start-time> <stop-time>
    let (input, _) = opt(tag("t=")).parse(input)?;
    let (input, (start_str, _, stop_str)) = (digit1, space1, digit1).parse(input)?;

    // Validate that the times can be parsed as u64, but keep the original strings
    if start_str.parse::<u64>().is_err() || stop_str.parse::<u64>().is_err() {
        return Err(nom::Err::Error(nom::error::Error::new(
            input,
            nom::error::ErrorKind::Digit,
        )));
    }

    Ok((
        input,
        TimeDescription {
            start_time: start_str.to_string(),
            stop_time: stop_str.to_string(),
            repeat_times: Vec::new(),
        },
    ))
}

/// Parse a time description line (t=)
///
/// Time description lines in SDP specify when a session starts and stops.
///
/// # Format
///
/// ```text
/// t=<start-time> <stop-time>
/// ```
///
/// Where:
/// - `<start-time>` - The start time as NTP timestamp (or 0 for unbounded)
/// - `<stop-time>` - The stop time as NTP timestamp (or 0 for unbounded)
///
/// # Examples
///
/// ```
/// use rvoip_sip_core::sdp::parser::time_parser::parse_time_description_line;
///
/// // Parse a time description with specific start and stop times
/// let time_desc = parse_time_description_line("3034423619 3042462419").unwrap();
/// assert_eq!(time_desc.start_time, "3034423619");
/// assert_eq!(time_desc.stop_time, "3042462419");
/// assert!(time_desc.repeat_times.is_empty());
///
/// // Parse a time description with the "t=" prefix
/// let time_desc = parse_time_description_line("t=0 0").unwrap();
/// assert_eq!(time_desc.start_time, "0");
/// assert_eq!(time_desc.stop_time, "0");
/// ```
///
/// # Returns
///
/// * `Ok(TimeDescription)` - The parsed time description
/// * `Err` - If the input format is invalid
pub fn parse_time_description_line(value: &str) -> Result<TimeDescription> {
    // Try the nom parser first
    if let Ok((_, time_desc)) = parse_time_description_nom(value) {
        return Ok(time_desc);
    }

    // Fallback to manual parsing
    // Extract value part if input has t= prefix
    let value_to_parse = if let Some(stripped) = value.strip_prefix("t=") {
        stripped
    } else {
        value
    };

    let parts: Vec<&str> = value_to_parse.split_whitespace().collect();
    if parts.len() < 2 {
        return Err(Error::SdpParsingError(format!(
            "Invalid t= line format: {}",
            value
        )));
    }

    // Parse and validate start time (but keep original string)
    let start_str = parts[0];
    match start_str.parse::<u64>() {
        Ok(_) => {} // Valid u64, but we'll use the original string
        Err(_) => {
            return Err(Error::SdpParsingError(format!(
                "Invalid start time (not numeric): {}",
                start_str
            )))
        }
    };

    // Parse and validate stop time (but keep original string)
    let stop_str = parts[1];
    match stop_str.parse::<u64>() {
        Ok(_) => {} // Valid u64, but we'll use the original string
        Err(_) => {
            return Err(Error::SdpParsingError(format!(
                "Invalid stop time (not numeric): {}",
                stop_str
            )))
        }
    };

    Ok(TimeDescription {
        start_time: start_str.to_string(),
        stop_time: stop_str.to_string(),
        repeat_times: Vec::new(),
    })
}

/// Use nom to parse a repeat time line (internal implementation)
///
/// # Format
///
/// ```text
/// r=<repeat-interval> <active-duration> <list-of-offsets-from-start-time>
/// ```
///
/// # Parameters
///
/// * `input` - The input string to parse
///
/// # Returns
///
/// A nom IResult containing the remaining input and the parsed RepeatTime
fn parse_repeat_time_nom(input: &str) -> IResult<&str, RepeatTime> {
    // Format: r=<repeat-interval> <active-duration> <list-of-offsets-from-start-time>
    let (input, _) = opt(tag("r=")).parse(input)?;
    let (input, repeat_interval) = parse_time_with_unit_nom(input)?;
    let (input, _) = space1(input)?;
    let (input, active_duration) = parse_time_with_unit_nom(input)?;
    let (input, _) = space1(input)?;
    let (input, offsets) = separated_list1(space1, parse_time_with_unit_nom).parse(input)?;
    // Every value must be a whole typed-time token: "25x" is not 25.
    let (input, _) = space0(input)?;
    let (input, _) = eof(input)?;

    Ok((
        input,
        RepeatTime {
            repeat_interval,
            active_duration,
            offsets,
        },
    ))
}

/// Parses a repeat time line (r=) into a RepeatTime struct.
///
/// Repeat times specify when a session repeats. They are associated with a
/// corresponding time description (t=) line.
///
/// # Format
///
/// ```text
/// r=<repeat-interval> <active-duration> <list-of-offsets-from-start-time>
/// ```
///
/// Where:
/// - `<repeat-interval>` - How often the session repeats
/// - `<active-duration>` - How long each repetition lasts
/// - `<list-of-offsets>` - When repetitions start relative to start time
///
/// Each value may carry an RFC 8866 §5.10 unit suffix (`d`, `h`, `m` or
/// `s`); it is scaled, so every field of the returned [`RepeatTime`] is in
/// seconds.
///
/// # Examples
///
/// ```
/// use rvoip_sip_core::sdp::parser::time_parser::parse_repeat_time_line;
///
/// // Parse a repeat time with units
/// let repeat = parse_repeat_time_line("1d 1h 0 25h").unwrap();
/// assert_eq!(repeat.repeat_interval, 86_400);    // 1 day
/// assert_eq!(repeat.active_duration, 3_600);     // 1 hour
/// assert_eq!(repeat.offsets, vec![0, 90_000]);   // 0 and 25 hours
///
/// // Parse with r= prefix
/// let repeat = parse_repeat_time_line("r=7d 1h 0").unwrap();
/// assert_eq!(repeat.repeat_interval, 604_800);   // 7 days
/// assert_eq!(repeat.active_duration, 3_600);     // 1 hour
/// assert_eq!(repeat.offsets, vec![0]);           // Just one offset
///
/// // The same line written in plain seconds parses to the same values.
/// assert_eq!(
///     parse_repeat_time_line("r=604800 3600 0").unwrap(),
///     repeat
/// );
/// ```
///
/// # Returns
///
/// * `Ok(RepeatTime)` - The parsed repeat time, in seconds
/// * `Err` - If the input format is invalid, a unit is unknown, or a scaled
///   value does not fit in u64
pub fn parse_repeat_time_line(value: &str) -> Result<RepeatTime> {
    // Try using the nom parser first
    if let Ok((_, repeat_time)) = parse_repeat_time_nom(value) {
        return Ok(repeat_time);
    }

    // Manual parsing as fallback
    // Extract value part if input has r= prefix
    let value_to_parse = if let Some(stripped) = value.strip_prefix("r=") {
        stripped
    } else {
        value
    };

    let parts: Vec<&str> = value_to_parse.split_whitespace().collect();
    if parts.len() < 3 {
        return Err(Error::SdpParsingError(format!(
            "Repeat time must have at least 3 parts: {}",
            value
        )));
    }

    // Parse repeat interval
    let repeat_interval = parse_time_with_unit(parts[0])?;

    // Parse active duration
    let active_duration = parse_time_with_unit(parts[1])?;

    // Parse offsets from start time
    let mut offsets = Vec::new();
    for part in parts.iter().skip(2) {
        let offset = parse_time_with_unit(part)?;
        offsets.push(offset);
    }

    Ok(RepeatTime {
        repeat_interval,
        active_duration,
        offsets,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOO_BIG: &str = "99999999999999999999999";

    #[test]
    fn repeat_time_with_overflowing_interval_is_an_error() {
        assert!(parse_repeat_time_line(&format!("r={TOO_BIG} 1 0")).is_err());
        assert!(parse_repeat_time_line(&format!("{TOO_BIG} 1 0")).is_err());
        assert!(parse_repeat_time_line(&format!("7d {TOO_BIG} 0")).is_err());
        assert!(parse_repeat_time_line(&format!("7d 1h 0 {TOO_BIG}")).is_err());
    }

    #[test]
    fn overflowing_time_value_is_an_error() {
        assert!(parse_time_with_unit(TOO_BIG).is_err());
        for unit in ["s", "m", "h", "d"] {
            assert!(parse_time_with_unit(&format!("{TOO_BIG}{unit}")).is_err());
        }
        // u64::MAX itself still fits.
        assert_eq!(
            parse_time_with_unit("18446744073709551615").unwrap(),
            u64::MAX
        );
        assert!(parse_time_with_unit("18446744073709551616").is_err());
    }

    #[test]
    fn unit_scaling_is_checked() {
        assert_eq!(scale_by_unit(2, "s"), Some(2));
        assert_eq!(scale_by_unit(2, "m"), Some(120));
        assert_eq!(scale_by_unit(2, "h"), Some(7_200));
        assert_eq!(scale_by_unit(2, "d"), Some(172_800));
        assert_eq!(scale_by_unit(u64::MAX, "s"), Some(u64::MAX));
        assert_eq!(scale_by_unit(u64::MAX, "m"), None);
        assert_eq!(scale_by_unit(u64::MAX / 60, "h"), None);
        assert_eq!(scale_by_unit(u64::MAX / 86_400 + 1, "d"), None);
        assert_eq!(scale_by_unit(1, "w"), None);
    }

    #[test]
    fn each_typed_time_unit_scales_to_seconds() {
        // RFC 8866 §5.10: d = 86400 s, h = 3600 s, m = 60 s, s = 1 s.
        assert_eq!(parse_time_with_unit("7").unwrap(), 7);
        assert_eq!(parse_time_with_unit("7s").unwrap(), 7);
        assert_eq!(parse_time_with_unit("5m").unwrap(), 300);
        assert_eq!(parse_time_with_unit("2h").unwrap(), 7_200);
        assert_eq!(parse_time_with_unit("25h").unwrap(), 90_000);
        assert_eq!(parse_time_with_unit("1d").unwrap(), 86_400);
        assert_eq!(parse_time_with_unit("7d").unwrap(), 604_800);
        assert_eq!(parse_time_with_unit("0d").unwrap(), 0);
    }

    #[test]
    fn nom_path_scales_units_and_stops_after_one_unit() {
        assert_eq!(parse_time_with_unit_nom("5m"), Ok(("", 300)));
        assert_eq!(parse_time_with_unit_nom("1d 1h"), Ok((" 1h", 86_400)));
        assert_eq!(parse_time_with_unit_nom("30"), Ok(("", 30)));
        assert_eq!(parse_time_with_unit_nom("5mm"), Ok(("m", 300)));
    }

    #[test]
    fn malformed_typed_time_is_an_error() {
        for value in ["", "m", "5mm", "5x", "5w", "5M", "5H", "5 ", "-1h", "1.5h"] {
            assert!(
                parse_time_with_unit(value).is_err(),
                "{value:?} was accepted"
            );
        }
    }

    #[test]
    fn unit_overflow_is_an_error_not_a_wrap() {
        // Largest value that fits per unit, then one more.
        let max_d = u64::MAX / 86_400;
        assert_eq!(
            parse_time_with_unit(&format!("{max_d}d")).unwrap(),
            max_d * 86_400
        );
        assert!(parse_time_with_unit(&format!("{}d", max_d + 1)).is_err());
        let max_h = u64::MAX / 3_600;
        assert!(parse_time_with_unit(&format!("{max_h}h")).is_ok());
        assert!(parse_time_with_unit(&format!("{}h", max_h + 1)).is_err());
        let max_m = u64::MAX / 60;
        assert!(parse_time_with_unit(&format!("{max_m}m")).is_ok());
        assert!(parse_time_with_unit(&format!("{}m", max_m + 1)).is_err());
        assert_eq!(
            parse_time_with_unit(&format!("{}s", u64::MAX)).unwrap(),
            u64::MAX
        );
        assert!(parse_repeat_time_line(&format!("r={}d 1h 0", max_d + 1)).is_err());
        assert!(parse_repeat_time_line(&format!("r=7d 1h 0 {}m", max_m + 1)).is_err());
    }

    #[test]
    fn repeat_line_with_units_is_in_seconds() {
        let repeat = parse_repeat_time_line("r=7d 1h 0 25h").unwrap();
        assert_eq!(repeat.repeat_interval, 604_800);
        assert_eq!(repeat.active_duration, 3_600);
        assert_eq!(repeat.offsets, vec![0, 90_000]);
        assert_eq!(
            repeat,
            parse_repeat_time_line("r=604800 3600 0 90000").unwrap()
        );
        // Mixed units, and a trailing space.
        let repeat = parse_repeat_time_line("1d 30m 0s 90m ").unwrap();
        assert_eq!(repeat.repeat_interval, 86_400);
        assert_eq!(repeat.active_duration, 1_800);
        assert_eq!(repeat.offsets, vec![0, 5_400]);
    }

    #[test]
    fn repeat_line_round_trips_through_display_in_seconds() {
        let repeat = parse_repeat_time_line("r=7d 1h 0 25h").unwrap();
        assert_eq!(repeat.to_string(), "604800 3600 0 90000");
        assert_eq!(parse_repeat_time_line(&repeat.to_string()).unwrap(), repeat);
    }

    #[test]
    fn repeat_line_with_malformed_value_is_an_error() {
        for line in [
            "r=7d 1h 0 25x",
            "r=7d 1h 0 25hh",
            "r=7w 1h 0",
            "r=7d 1hour 0",
            "r=7d 1h",
        ] {
            assert!(parse_repeat_time_line(line).is_err(), "{line} was accepted");
        }
    }

    #[test]
    fn overflowing_unit_value_in_nom_path_is_an_error() {
        assert!(parse_time_with_unit_nom(&format!("{TOO_BIG}d")).is_err());
        assert!(parse_time_with_unit_nom(TOO_BIG).is_err());
    }
}
