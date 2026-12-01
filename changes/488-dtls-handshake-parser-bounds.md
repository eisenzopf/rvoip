---
section: Fixed
breaking: false
---
Malformed DTLS handshake and record input to the retained in-house DTLS
parsers in `rvoip-rtp-core` (`rvoip_rtp_core::dtls`) now returns an error
instead of panicking. Every handshake, handshake-header and extension parser
checks each length field before reading it. ClientHello and ServerHello parse
extensions only inside the declared extensions block. Handshake bodies with
trailing bytes, and a ServerKeyExchange with a truncated signature, are
rejected. The CBC record decryptor returns an error for an empty record, a
record shorter than its MAC, or a key or IV of the wrong length. The
`dtls-webrtc` DTLS-SRTP path is unchanged.
