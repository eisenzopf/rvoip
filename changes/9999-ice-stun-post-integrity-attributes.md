---
section: Security
breaking: false
---
rvoip-ice-core's STUN parser now ignores every attribute that follows
MESSAGE-INTEGRITY, apart from MESSAGE-INTEGRITY-SHA256 and FINGERPRINT, and
every attribute that follows MESSAGE-INTEGRITY-SHA256, apart from FINGERPRINT
(RFC 8489 §14.5/§14.6). Before, an on-path attacker could append
USE-CANDIDATE (or PRIORITY, ICE-CONTROLLING/CONTROLLED, USERNAME,
XOR-MAPPED-ADDRESS) after the HMAC of a genuine connectivity check and have
it treated as authenticated; an ICE-lite agent would then select the
attacker's address. ERROR-CODE values outside class 3-6 / number 0-99 are now
dropped instead of being folded into another code. The ICE agent also caps
the peer-reflexive candidates it learns from inbound checks (default 64,
`DEFAULT_MAX_PEER_REFLEXIVE_CANDIDATES`; `0` disables learning), so checks
replayed from many spoofed sources can no longer grow memory without bound.
Set it with `IceAgent::set_max_peer_reflexive_candidates`, or in rvoip-sip
with the new `Config::ice_max_peer_reflexive_candidates` field.
