---
section: Fixed
breaking: false
---
An SDP offer with the connection address 0.0.0.0 now puts the call on hold, as
older phones mean it (RFC 3264 section 8.4). Before, it was answered with
`sendrecv`.
