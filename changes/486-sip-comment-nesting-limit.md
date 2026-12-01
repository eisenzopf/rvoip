---
section: Fixed
breaking: false
---
The SIP header parser now limits how deeply comments may nest in headers
such as `Server`, `User-Agent` and `Retry-After`. A comment nested deeper
than `MAX_COMMENT_DEPTH` (32 levels, in `rvoip_sip_core::parser::quoted`) is
rejected instead of being parsed recursively without limit. The rest of the
message still parses; the affected header is kept as received
(`TypedHeader::Other`) rather than as a typed value. Real comments nest one
or two levels, so valid headers are unaffected.
