---
section: Fixed
breaking: false
---
The SDP parser now applies RFC 8866 typed-time units on `r=` lines: `d`, `h`
and `m` scale the value to seconds (86400, 3600 and 60), so `r=7d 1h 0 25h`
parses to the same `RepeatTime` as `r=604800 3600 0 90000`. Before, the unit
was dropped and `7d` read as 7. `parse_time_with_unit` and
`parse_repeat_time_line` return seconds as documented, a value that overflows
u64 once scaled is a parse error, and an `r=` value with an unknown unit or
trailing characters (`25x`) is now rejected instead of truncated.
