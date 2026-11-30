---
section: Fixed
breaking: false
---
SDP parsing now returns an error, instead of panicking, when a number does
not fit its type. This covers `r=` repeat times and other typed-time values
(including the `d`/`h`/`m`/`s` unit conversion, which is now checked) and the
layer counts in a video `scalability-mode` value. An inbound offer with such a
value is rejected like any other malformed SDP. Values that fit, up to
`u64::MAX` seconds and `u32::MAX` layers, parse as before.
