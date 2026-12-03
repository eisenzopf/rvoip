---
section: Fixed
breaking: false
---
`rvoip-ice-core` no longer writes a malformed STUN message when a USERNAME
or other attribute is too long for its 16-bit length field: the length used
to be cast and wrap. The new `StunMessage::try_encode` returns
`StunError::Malformed` for a USERNAME over 513 bytes (two maximum-length RFC
8445 ufrags and the colon), an attribute value over 65,535 bytes, a message
body over 65,535 bytes, or an ERROR-CODE outside 300-699; `encode` returns an
empty buffer in those cases. `IceAgent::try_set_remote_credentials` rejects a
remote ufrag or pwd longer than the RFC 8445 maximum of 256 characters, and
`set_remote_credentials` ignores such credentials with a warning instead of
building checks from them. `Credentials::validate` checks the full RFC 8445
bounds (ufrag 4-256 characters, pwd 22-256). Ordinary WebRTC and SIP ICE
peers are unaffected.
