---
section: Security
breaking: true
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
the peer-reflexive candidates it learns from inbound checks with the new
`AgentConfig::max_peer_reflexive_candidates` field (default
`DEFAULT_MAX_PEER_REFLEXIVE_CANDIDATES`, 64; `0` disables learning), so
checks replayed from many spoofed sources can no longer grow memory without
bound. Migration: `AgentConfig` gains a public field; add
`max_peer_reflexive_candidates: rvoip_ice_core::DEFAULT_MAX_PEER_REFLEXIVE_CANDIDATES`
to struct literals, or build the config with `AgentConfig::full` or
`AgentConfig::lite` and override fields.
