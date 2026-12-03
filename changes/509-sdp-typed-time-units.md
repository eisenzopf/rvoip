---
section: Fixed
breaking: false
---
The SDP parser now applies RFC 8866 typed-time units on `r=` lines: `d`, `h`
and `m` scale the value to seconds (86400, 3600 and 60), so `r=7d 1h 0 25h`
parses to the same `RepeatTime` as `r=604800 3600 0 90000`. Before, the unit
was dropped and `7d` read as 7. `parse_time_with_unit` and
`parse_repeat_time_line` return seconds as documented, and reject an unknown
unit, trailing characters (`25x`) or a value that overflows u64 once scaled.

A malformed `r=` line no longer fails a whole SDP body by default. Lenient
parsing (`parse_sdp`, `SdpSession::from_str`, and so inbound offers) drops the
line, logs its line number and length at debug level without its value, and
parses the rest. `parse_sdp_strict` and `SdpParseMode::Strict` still reject it.
