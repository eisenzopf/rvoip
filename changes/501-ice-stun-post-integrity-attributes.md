---
section: Security
breaking: false
---
rvoip-ice-core's STUN parser now ignores every attribute that follows
MESSAGE-INTEGRITY, apart from MESSAGE-INTEGRITY-SHA256 and FINGERPRINT, and
every attribute that follows MESSAGE-INTEGRITY-SHA256, apart from FINGERPRINT
(RFC 8489 §14.5/§14.6). Before, such attributes (USE-CANDIDATE, PRIORITY,
ICE-CONTROLLING/CONTROLLED, USERNAME, XOR-MAPPED-ADDRESS) were treated as
authenticated even though the HMAC does not cover them. ERROR-CODE values
outside class 3-6 / number 0-99 are now dropped instead of being folded into
another code. The ICE agent also caps the peer-reflexive candidates it learns
from inbound checks at 64 by default
(`DEFAULT_MAX_PEER_REFLEXIVE_CANDIDATES`); past the cap, checks from further
unknown sources are still answered but learn nothing, and `0` disables
learning. Set it with `IceAgent::set_max_peer_reflexive_candidates`, or in
rvoip-sip with the new `Config::ice_max_peer_reflexive_candidates` field; to
keep the previous unbounded behaviour, set it to `usize::MAX`.
