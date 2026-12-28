---
section: Fixed
breaking: false
---
An SDP offer with the connection address 0.0.0.0 now puts the call on hold, as
older phones mean it (RFC 3264 section 8.4). Before, it was answered with
`sendrecv`. An offer with ICE is not a hold: there, 0.0.0.0 with port 9 means
that the address is not known yet, and ICE now goes on even when the offer also
lists candidates (RFC 8839 section 4.2.5).
